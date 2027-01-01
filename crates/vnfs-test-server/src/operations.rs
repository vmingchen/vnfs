pub(crate) mod inter_copy;
pub(crate) mod try_group;
use std::ffi::{CStr, CString};
use std::fs::{File, Metadata};
use std::io;
use std::io::Result as IoResult;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::{Arc, RwLock, RwLockWriteGuard};

use nfsv41_sys::*;

use crate::callback::Route;
use crate::locking::{OpenOwner, Range, StateKey, check_state_sequence};
use crate::offload::{self, CopyRange, Pending};
use crate::recall::{Callback, Getattr, Recall};
use crate::referral;
use crate::{pnfs, posix_acl};

use crate::export::{
    Conflict, CreationAttrs, DelegatedAttrs, DirectoryHandles, DirectoryStream, Dirent,
    EXCLUSIVE_VERIFIER, Export, Handle, OpenFile, ROOT, Share, WIRE_HANDLE_SIZE, WireHandle,
    XATTR_MAX_SIZE, XATTR_PREFIX, allows_access, filesystem_info, has_named_xattrs, proc_fd_path,
    read_xattr_names, visible_xattr_names,
};

#[derive(Default)]
pub struct Words(pub Vec<u8>);

impl Words {
    pub fn word(&mut self, value: u32) {
        self.0.extend(value.to_be_bytes());
    }

    pub fn wide(&mut self, value: u64) {
        self.0.extend(value.to_be_bytes());
    }

    pub fn opaque(&mut self, value: &[u8]) {
        self.word(value.len() as u32);
        self.0.extend(value);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }

    fn read_data(&mut self, file: &File, offset: u64, size: u64, length: usize) -> IoResult<()> {
        let header = self.0.len();
        self.0.reserve(8 + length.next_multiple_of(4));
        self.0.extend([0; 8]); // eof and opaque length
        let start = self.0.len();
        // SAFETY: reserve leaves at least length writable bytes after the
        // header. pread only writes to this region and never retains it.
        let read = unsafe {
            libc::pread(
                file.as_raw_fd(),
                self.0.spare_capacity_mut()[..length].as_mut_ptr().cast(),
                length,
                offset as libc::off_t,
            )
        };
        if read < 0 {
            let error = io::Error::last_os_error();
            self.0.truncate(header);
            return Err(error);
        }
        let read = read as usize;
        // SAFETY: pread initialized exactly this prefix. Zero only the XDR
        // padding, including when EOF shortened the requested payload.
        unsafe { self.0.set_len(start + read) };
        self.0.resize(start + read.next_multiple_of(4), 0);
        // A truncate can make the size observed before pread stale.
        let eof = (length != 0 && read == 0) || offset.saturating_add(read as u64) >= size;
        self.0[header..header + 4].copy_from_slice(&u32::from(eof).to_be_bytes());
        self.0[header + 4..start].copy_from_slice(&(read as u32).to_be_bytes());
        Ok(())
    }

    fn bitmap(&mut self, attrs: [u32; 3]) {
        let size = attrs
            .iter()
            .rposition(|value| *value != 0)
            .map_or(0, |i| i + 1);
        self.word(size as u32);
        for value in attrs.into_iter().take(size) {
            self.word(value);
        }
    }
}

const MAX_FILE_SIZE: u64 = i64::MAX as u64;

const DELEGATION_TIMES: [u32; 2] = [FATTR4_TIME_DELEG_ACCESS, FATTR4_TIME_DELEG_MODIFY];
const SETTABLE_TIMES: [u32; 2] = [FATTR4_TIME_ACCESS_SET, FATTR4_TIME_MODIFY_SET];
const EXCLUSIVE_CREATE_ATTRS: &[u32] =
    &[FATTR4_SIZE, FATTR4_MODE, FATTR4_OWNER, FATTR4_OWNER_GROUP];
const NODE_CREATE_ATTRS: &[u32] = &[
    FATTR4_MODE,
    FATTR4_OWNER,
    FATTR4_OWNER_GROUP,
    FATTR4_TIME_ACCESS_SET,
    FATTR4_TIME_MODIFY_SET,
];
const SETATTR_ATTRS: &[u32] = &[
    FATTR4_SIZE,
    FATTR4_MODE,
    FATTR4_OWNER,
    FATTR4_OWNER_GROUP,
    FATTR4_TIME_ACCESS_SET,
    FATTR4_TIME_MODIFY_SET,
];

fn settable_attrs(base: &[u32], posix_acl: bool) -> impl Iterator<Item = u32> + '_ {
    base.iter().copied().chain(posix_acl.then_some(FATTR4_ACL))
}

const FILESYSTEM_ATTRS: [u32; 7] = [
    FATTR4_MAXNAME,
    FATTR4_FILES_AVAIL,
    FATTR4_FILES_FREE,
    FATTR4_FILES_TOTAL,
    FATTR4_SPACE_AVAIL,
    FATTR4_SPACE_FREE,
    FATTR4_SPACE_TOTAL,
];

const SUPPORTED: &[u32] = &[
    FATTR4_SUPPORTED_ATTRS,
    FATTR4_TYPE,
    FATTR4_FH_EXPIRE_TYPE,
    FATTR4_CHANGE,
    FATTR4_SIZE,
    FATTR4_LINK_SUPPORT,
    FATTR4_SYMLINK_SUPPORT,
    FATTR4_NAMED_ATTR,
    FATTR4_FSID,
    FATTR4_UNIQUE_HANDLES,
    FATTR4_LEASE_TIME,
    FATTR4_RDATTR_ERROR,
    FATTR4_ACL,
    FATTR4_ACLSUPPORT,
    FATTR4_CANSETTIME,
    FATTR4_CHOWN_RESTRICTED,
    FATTR4_CASE_INSENSITIVE,
    FATTR4_CASE_PRESERVING,
    FATTR4_FILEHANDLE,
    FATTR4_FILEID,
    FATTR4_HOMOGENEOUS,
    FATTR4_MAXFILESIZE,
    FATTR4_MAXLINK,
    FATTR4_MAXREAD,
    FATTR4_MAXWRITE,
    FATTR4_MODE,
    FATTR4_NO_TRUNC,
    FATTR4_NUMLINKS,
    FATTR4_OWNER,
    FATTR4_OWNER_GROUP,
    FATTR4_RAWDEV,
    FATTR4_SPACE_USED,
    FATTR4_TIME_ACCESS,
    FATTR4_TIME_DELTA,
    FATTR4_TIME_METADATA,
    FATTR4_TIME_MODIFY,
    FATTR4_MOUNTED_ON_FILEID,
];

fn mask(values: impl Iterator<Item = u32>) -> [u32; 3] {
    let mut words = [0; 3];
    for value in values {
        words[value as usize / 32] |= 1 << (value % 32);
    }
    words
}

pub(crate) fn change_time((seconds, nanos): crate::export::FileTime) -> u64 {
    (seconds as u64)
        .wrapping_mul(1_000_000_000)
        .wrapping_add(nanos as u64)
}

fn filesystem_attrs(file: &File, requested: bitmap4) -> Result<Option<libc::statvfs>, nfsstat4> {
    if !FILESYSTEM_ATTRS
        .into_iter()
        .any(|attr| requests(requested, attr))
    {
        return Ok(None);
    }
    filesystem_info(file).map(Some).map_err(status)
}

pub(crate) fn requests(bitmap: bitmap4, attr: u32) -> bool {
    bitmap.map[attr as usize / 32] & (1 << (attr % 32)) != 0
}

#[derive(Clone, Copy)]
struct AttributeFeatures<'a> {
    minor: u32,
    link_support: bool,
    symlink_support: bool,
    can_set_client_time: bool,
    max_read_size: u32,
    advertised_max_write: u32,
    posix_acl: bool,
    acl: Option<&'a [u8]>,
    xattrs: Option<bool>,
    named_attr: bool,
    referrals: bool,
    pnfs: bool,
    allow_delegated_times: bool,
    delegated: Option<DelegatedAttrs>,
    ctime: Option<crate::export::FileTime>,
    mounted_on_fileid: Option<u64>,
    filesystem_id: Option<(u64, u64)>,
}

const SESSION_ATTRS: [u32; 3] = [
    FATTR4_SUPPATTR_EXCLCREAT,
    FATTR4_FS_LAYOUT_TYPES,
    FATTR4_LAYOUT_BLKSIZE,
];
const PNFS_ATTRS: [u32; 2] = [FATTR4_LAYOUT_TYPES, FATTR4_LAYOUT_ALIGNMENT];

fn check_readable_attrs(bitmap: bitmap4, minor: u32) -> Result<(), nfsstat4> {
    if [
        FATTR4_TIME_ACCESS_SET,
        FATTR4_TIME_MODIFY_SET,
        FATTR4_LAYOUT_HINT,
        FATTR4_RETENTION_SET,
        FATTR4_RETENTEVT_SET,
        FATTR4_MODE_SET_MASKED,
    ]
    .into_iter()
    .chain(DELEGATION_TIMES.into_iter().filter(|_| minor >= 2))
    .any(|attr| requests(bitmap, attr))
    {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    Ok(())
}

fn file_kind(mode: u32) -> u32 {
    match mode & libc::S_IFMT {
        libc::S_IFDIR => nfs_ftype4_NF4DIR,
        libc::S_IFLNK => nfs_ftype4_NF4LNK,
        libc::S_IFCHR => nfs_ftype4_NF4CHR,
        libc::S_IFBLK => nfs_ftype4_NF4BLK,
        libc::S_IFIFO => nfs_ftype4_NF4FIFO,
        libc::S_IFSOCK => nfs_ftype4_NF4SOCK,
        _ => nfs_ftype4_NF4REG,
    }
}

// These attributes need only a single no-follow stat. Keep the subset in
// wire order and leave ACLs, file handles and delegated fields to attrs().
fn basic_request(requested: bitmap4) -> bool {
    let available = mask(
        [
            FATTR4_TYPE,
            FATTR4_SIZE,
            FATTR4_FSID,
            FATTR4_RDATTR_ERROR,
            FATTR4_FILEID,
            FATTR4_MODE,
            FATTR4_NUMLINKS,
            FATTR4_MOUNTED_ON_FILEID,
        ]
        .into_iter(),
    );
    requested
        .map
        .into_iter()
        .zip(available)
        .all(|(asked, allowed)| asked & !allowed == 0)
}

struct BasicAttrs {
    mode: u32,
    size: u64,
    fsid: (u64, u64),
    inode: u64,
    links: u32,
}

impl BasicAttrs {
    fn encode(&self, out: &mut Words, requested: bitmap4) {
        out.bitmap(requested.map);
        let offset = out.0.len();
        out.word(0);
        if requests(requested, FATTR4_TYPE) {
            out.word(file_kind(self.mode));
        }
        if requests(requested, FATTR4_SIZE) {
            out.wide(self.size);
        }
        if requests(requested, FATTR4_FSID) {
            encode_fsid(out, self.fsid, None);
        }
        if requests(requested, FATTR4_RDATTR_ERROR) {
            out.word(nfsstat4_NFS4_OK);
        }
        if requests(requested, FATTR4_FILEID) {
            out.wide(self.inode);
        }
        if requests(requested, FATTR4_MODE) {
            out.word(self.mode & 0o7777);
        }
        if requests(requested, FATTR4_NUMLINKS) {
            out.word(self.links);
        }
        if requests(requested, FATTR4_MOUNTED_ON_FILEID) {
            out.wide(self.inode);
        }
        let size = (out.0.len() - offset - 4) as u32;
        out.0[offset..offset + 4].copy_from_slice(&size.to_be_bytes());
    }

    fn child(
        directory_fd: std::os::fd::RawFd,
        name: &CStr,
        device: u64,
        fsid: (u64, u64),
    ) -> Option<Self> {
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: The directory and terminated dirent name are live, and
        // fstatat initializes the stat buffer on success.
        let st = unsafe {
            if libc::fstatat(
                directory_fd,
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT,
            ) != 0
            {
                return None;
            }
            stat.assume_init()
        };
        (st.st_dev == device).then_some(Self {
            mode: st.st_mode,
            size: st.st_size as u64,
            fsid,
            inode: st.st_ino,
            links: st.st_nlink as u32,
        })
    }
}

fn attrs(
    out: &mut Words,
    meta: &Metadata,
    handle: &WireHandle,
    requested: bitmap4,
    filesystem: Option<&libc::statvfs>,
    features: AttributeFeatures<'_>,
) {
    let (bitmap, values) = attribute_values(meta, handle, requested, filesystem, features, None);
    out.bitmap(bitmap.map);
    out.opaque(&values.0);
}

fn readable_attributes(features: AttributeFeatures<'_>) -> impl Iterator<Item = u32> {
    SUPPORTED
        .iter()
        .copied()
        .chain(FILESYSTEM_ATTRS)
        .chain(
            SESSION_ATTRS
                .into_iter()
                .filter(move |_| features.minor >= 1),
        )
        .chain(PNFS_ATTRS.into_iter().filter(move |_| features.pnfs))
        .chain(features.xattrs.map(|_| FATTR4_XATTR_SUPPORT))
        .chain(features.referrals.then_some(FATTR4_FS_LOCATIONS))
        .chain((features.minor >= 2).then_some(FATTR4_OPEN_ARGUMENTS))
}

fn attribute_values(
    meta: &Metadata,
    handle: &WireHandle,
    requested: bitmap4,
    filesystem: Option<&libc::statvfs>,
    features: AttributeFeatures<'_>,
    location: Option<&referral::Location>,
) -> (bitmap4, Words) {
    let supported = bitmap4 {
        bitmap4_len: 3,
        map: mask(readable_attributes(features).filter(|&attr| {
            requests(requested, attr)
                && (attr != FATTR4_FS_LOCATIONS || location.is_some())
                && (attr != FATTR4_ACL || features.acl.is_some())
        })),
    };
    let mut values = Words::default();
    let ctime = features
        .ctime
        .unwrap_or_else(|| (meta.ctime(), meta.ctime_nsec()));
    // Encode selected attributes in wire order without scanning 96 bits per entry.
    let selected = supported
        .map
        .into_iter()
        .enumerate()
        .flat_map(|(index, mut bits)| {
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros();
                bits &= bits - 1;
                Some(index as u32 * 32 + bit)
            })
        });
    for attr in selected {
        match attr {
            FATTR4_SUPPORTED_ATTRS => values.bitmap(mask(
                readable_attributes(features)
                    .filter(|&attr| attr != FATTR4_ACL || features.posix_acl)
                    .chain(SETTABLE_TIMES)
                    .chain(
                        DELEGATION_TIMES
                            .into_iter()
                            .filter(|_| features.minor >= 2 && features.allow_delegated_times),
                    ),
            )),
            FATTR4_OPEN_ARGUMENTS => {
                values.bitmap([OPEN4_SHARE_ACCESS_BOTH, 0, 0]);
                values.bitmap([OPEN4_SHARE_DENY_BOTH, 0, 0]);
                values.bitmap([
                    OPEN4_SHARE_ACCESS_WANT_DELEG_MASK
                        | if features.allow_delegated_times {
                            OPEN4_SHARE_ACCESS_WANT_DELEG_TIMESTAMPS
                        } else {
                            0
                        },
                    0,
                    0,
                ]);
                values.bitmap([0; 3]); // Standard claim types.
                values.bitmap([0; 3]); // Standard create modes.
            }
            FATTR4_XATTR_SUPPORT => values.word(u32::from(features.xattrs.unwrap_or(false))),
            FATTR4_FS_LAYOUT_TYPES | FATTR4_LAYOUT_TYPES => {
                values.word(u32::from(features.pnfs));
                if features.pnfs {
                    values.word(pnfs::FILE_LAYOUT);
                }
            }
            FATTR4_LAYOUT_ALIGNMENT | FATTR4_LAYOUT_BLKSIZE => {
                values.word(if features.pnfs { pnfs::STRIPE_SIZE } else { 0 });
            }
            FATTR4_SUPPATTR_EXCLCREAT => values.bitmap(mask(settable_attrs(
                EXCLUSIVE_CREATE_ATTRS,
                features.posix_acl,
            ))),
            FATTR4_TYPE => values.word(file_kind(meta.mode())),
            FATTR4_FH_EXPIRE_TYPE => values.word(
                if handle[24..28] == [0xff; 4] || handle[52..] == [0xff; 4] {
                    FH4_VOLATILE_ANY
                } else {
                    FH4_PERSISTENT
                },
            ),
            FATTR4_CHANGE => values.wide(
                features
                    .delegated
                    .map_or_else(|| change_time(ctime), |a| a.change),
            ),
            FATTR4_SIZE => values.wide(features.delegated.map_or(meta.len(), |a| a.size)),
            FATTR4_LINK_SUPPORT => values.word(u32::from(features.link_support)),
            FATTR4_SYMLINK_SUPPORT => values.word(u32::from(features.symlink_support)),
            FATTR4_UNIQUE_HANDLES
            | FATTR4_CASE_PRESERVING
            | FATTR4_HOMOGENEOUS
            | FATTR4_CHOWN_RESTRICTED
            | FATTR4_NO_TRUNC => values.word(1),
            FATTR4_CANSETTIME => values.word(u32::from(features.can_set_client_time)),
            FATTR4_NAMED_ATTR => values.word(u32::from(features.named_attr)),
            FATTR4_CASE_INSENSITIVE | FATTR4_RDATTR_ERROR => values.word(0),
            FATTR4_ACLSUPPORT => values.word(if features.posix_acl {
                ACL4_SUPPORT_ALLOW_ACL | ACL4_SUPPORT_DENY_ACL
            } else {
                ACL4_SUPPORT_ALLOW_ACL
            }),
            FATTR4_ACL => values.0.extend_from_slice(features.acl.unwrap()),
            FATTR4_FSID => encode_fsid(
                &mut values,
                features.filesystem_id.unwrap_or((meta.dev(), 0)),
                location,
            ),
            FATTR4_FS_LOCATIONS => location.unwrap().encode(&mut values),
            FATTR4_LEASE_TIME => values.word(crate::session::lease_seconds()),
            FATTR4_FILEHANDLE => values.opaque(handle),
            FATTR4_FILEID => values.wide(meta.ino()),
            FATTR4_MOUNTED_ON_FILEID => {
                values.wide(features.mounted_on_fileid.unwrap_or_else(|| meta.ino()));
            }
            FATTR4_MAXFILESIZE => values.wide(MAX_FILE_SIZE),
            // Ganesha VFS advertises _POSIX_LINK_MAX.
            FATTR4_MAXLINK => values.word(8),
            FATTR4_FILES_AVAIL => values.wide(filesystem.unwrap().f_favail),
            FATTR4_FILES_FREE => values.wide(filesystem.unwrap().f_ffree),
            FATTR4_FILES_TOTAL => values.wide(filesystem.unwrap().f_files),
            FATTR4_MAXNAME => {
                values.word(filesystem.unwrap().f_namemax.min(libc::NAME_MAX as _) as u32)
            }
            FATTR4_SPACE_AVAIL | FATTR4_SPACE_FREE | FATTR4_SPACE_TOTAL => {
                let filesystem = filesystem.unwrap();
                let blocks = match attr {
                    FATTR4_SPACE_AVAIL => filesystem.f_bavail,
                    FATTR4_SPACE_FREE => filesystem.f_bfree,
                    _ => filesystem.f_blocks,
                };
                values.wide(blocks.saturating_mul(filesystem.f_frsize));
            }
            FATTR4_MAXREAD => values.wide(features.max_read_size.into()),
            FATTR4_MAXWRITE => values.wide(features.advertised_max_write.into()),
            FATTR4_MODE => values.word(meta.mode() & 0o7777),
            FATTR4_NUMLINKS => values.word(meta.nlink() as u32),
            FATTR4_OWNER => values.opaque(meta.uid().to_string().as_bytes()),
            FATTR4_OWNER_GROUP => values.opaque(meta.gid().to_string().as_bytes()),
            FATTR4_RAWDEV => {
                values.word(libc::major(meta.rdev()));
                values.word(libc::minor(meta.rdev()));
            }
            FATTR4_SPACE_USED => values.wide(meta.blocks() * 512),
            FATTR4_TIME_ACCESS => {
                let atime = features
                    .delegated
                    .and_then(|attrs| attrs.times)
                    .map(|times| times[0]);
                values.wide(atime.map_or(meta.atime(), |time| time.tv_sec) as u64);
                values.word(atime.map_or(meta.atime_nsec(), |time| time.tv_nsec) as u32);
            }
            FATTR4_TIME_METADATA => {
                let (seconds, nanos) = features
                    .delegated
                    .map_or(ctime, |attrs| attrs.metadata_time);
                values.wide(seconds as u64);
                values.word(nanos as u32);
            }
            FATTR4_TIME_MODIFY => {
                let (seconds, nanos) = features.delegated.map_or(
                    (meta.mtime() as u64, meta.mtime_nsec() as u32),
                    |attrs| {
                        if let Some(times) = attrs.times {
                            return (times[1].tv_sec as u64, times[1].tv_nsec as u32);
                        }
                        attrs
                            .modified_at
                            .map_or((meta.mtime() as u64, meta.mtime_nsec() as u32), |time| {
                                (time.as_secs(), time.subsec_nanos())
                            })
                    },
                );
                values.wide(seconds);
                values.word(nanos);
            }
            FATTR4_TIME_DELTA => {
                values.wide(0);
                // Ganesha VFS reports the default FSAL granularity.
                values.word(100);
            }
            _ => unreachable!(),
        }
    }
    (supported, values)
}

fn asks_referral_location(requested: bitmap4) -> bool {
    requests(requested, FATTR4_FS_LOCATIONS) || requests(requested, FATTR4_FSID)
}

fn encode_fsid(out: &mut Words, filesystem_id: (u64, u64), location: Option<&referral::Location>) {
    let (major, minor) = location.map_or(filesystem_id, |target| {
        let id = target.fsid();
        (id, id)
    });
    out.wide(major);
    out.wide(minor);
}

fn check_referral(export: &Export, handle: Handle) -> Result<(), nfsstat4> {
    if export.referrals
        && export.file_type(handle).map_err(status)?.is_dir()
        && referral::is_marker(
            &export
                .file(handle)
                .and_then(File::metadata)
                .map_err(status)?,
        )
    {
        return Err(nfsstat4_NFS4ERR_MOVED);
    }
    Ok(())
}

fn referral_attrs(
    out: &mut Words,
    requested: bitmap4,
    metadata: &Metadata,
    location: Option<&referral::Location>,
    mounted_on_fileid: Option<u64>,
    filesystem_id: (u64, u64),
) -> Result<(), nfsstat4> {
    if !requests(requested, FATTR4_FS_LOCATIONS) && !requests(requested, FATTR4_RDATTR_ERROR) {
        return Err(nfsstat4_NFS4ERR_MOVED);
    }
    let mask = mask(
        [
            FATTR4_FSID,
            FATTR4_RDATTR_ERROR,
            FATTR4_FS_LOCATIONS,
            FATTR4_MOUNTED_ON_FILEID,
        ]
        .into_iter()
        .filter(|&attr| {
            requests(requested, attr) && (attr != FATTR4_FS_LOCATIONS || location.is_some())
        }),
    );
    let mut values = Words::default();
    if requests(requested, FATTR4_FSID) {
        encode_fsid(&mut values, filesystem_id, location);
    }
    if requests(requested, FATTR4_RDATTR_ERROR) {
        values.word(nfsstat4_NFS4ERR_MOVED);
    }
    if requests(requested, FATTR4_FS_LOCATIONS)
        && let Some(location) = location
    {
        location.encode(&mut values);
    }
    if requests(requested, FATTR4_MOUNTED_ON_FILEID) {
        values.wide(mounted_on_fileid.unwrap_or_else(|| metadata.ino()));
    }
    out.bitmap(mask);
    out.opaque(&values.0);
    Ok(())
}

fn dirent_attributes(requested: bitmap4, inode: u64, kind: u8) -> Option<Words> {
    let available = mask(
        [
            FATTR4_TYPE,
            FATTR4_RDATTR_ERROR,
            FATTR4_FILEID,
            FATTR4_MOUNTED_ON_FILEID,
        ]
        .into_iter(),
    );
    if requested
        .map
        .into_iter()
        .zip(available)
        .any(|(asked, available)| asked & !available != 0)
    {
        return None;
    }
    let mut values = Words::default();
    if requests(requested, FATTR4_TYPE) {
        values.word(match kind {
            libc::DT_REG => nfs_ftype4_NF4REG,
            libc::DT_DIR => nfs_ftype4_NF4DIR,
            libc::DT_LNK => nfs_ftype4_NF4LNK,
            libc::DT_BLK => nfs_ftype4_NF4BLK,
            libc::DT_CHR => nfs_ftype4_NF4CHR,
            libc::DT_FIFO => nfs_ftype4_NF4FIFO,
            libc::DT_SOCK => nfs_ftype4_NF4SOCK,
            _ => return None,
        });
    }
    if requests(requested, FATTR4_RDATTR_ERROR) {
        values.word(nfsstat4_NFS4_OK);
    }
    for attr in [FATTR4_FILEID, FATTR4_MOUNTED_ON_FILEID] {
        if requests(requested, attr) {
            values.wide(inode);
        }
    }
    Some(values)
}

fn readdir(
    export: &mut Export,
    handle: Handle,
    request: READDIR4args,
    out: &mut Words,
    budget: usize,
    features: AttributeFeatures<'_>,
) -> Result<(), nfsstat4> {
    let file = export.directory(handle).map_err(status)?;
    check_readable_attrs(request.attr_request, features.minor)?;
    let metadata = file.metadata().map_err(status)?;
    // Linux can enumerate an unlinked directory through its pinned descriptor.
    if metadata.nlink() == 0 {
        export.mark_stale(handle);
        return Err(nfsstat4_NFS4ERR_STALE);
    }
    let filesystem = filesystem_attrs(file, request.attr_request)?;
    let policy = export.readdir_verifier;
    let verifier = if policy == crate::export::ReaddirVerifier::None {
        [0; 8]
    } else {
        let mut verifier = u64::from_be_bytes(export.write_verifier)
            ^ metadata.ino()
            ^ metadata.dev().rotate_left(16);
        if policy == crate::export::ReaddirVerifier::Change {
            verifier ^= change_time((metadata.ctime(), metadata.ctime_nsec())).rotate_left(32);
        }
        verifier.to_be_bytes()
    };
    let offset = match request.cookie {
        0 => 0,
        1 | 2 => return Err(nfsstat4_NFS4ERR_BAD_COOKIE),
        cookie
            if policy == crate::export::ReaddirVerifier::None
                || request.cookieverf.map(|byte| byte.to_ne_bytes()[0]) == verifier =>
        {
            i64::try_from(cookie - 3).map_err(|_| nfsstat4_NFS4ERR_BAD_COOKIE)?
        }
        _ => return Err(nfsstat4_NFS4ERR_BAD_COOKIE),
    };
    let maxcount = (request.maxcount as usize)
        .min(budget)
        .min(export.readdir_reply_bytes);
    if maxcount < 16 {
        return Err(nfsstat4_NFS4ERR_TOOSMALL);
    }
    let handles = if !requests(request.attr_request, FATTR4_FILEHANDLE) {
        DirectoryHandles::Omit
    } else if export.can_scan_directory(handle) {
        DirectoryHandles::Recoverable
    } else {
        DirectoryHandles::Pin
    };
    let needs_attrs = features.referrals
        || readable_attributes(features).any(|attr| requests(request.attr_request, attr));
    let basic = needs_attrs && !features.referrals && basic_request(request.attr_request);
    let fsid = export.filesystem_id(metadata.dev());
    let directory_fd = file.as_raw_fd();
    // Reopen even on a hit to recheck permission. Only reuse buffered
    // names, never child attributes, and only on an unchanged directory.
    let fresh = DirectoryStream::open(file, offset).map_err(status)?;
    let change = (metadata.ctime(), metadata.ctime_nsec());
    let cached = export.continuation.get_mut().unwrap().take().filter(|c| {
        basic
            && request.cookie != 0
            && c.handle == handle
            && c.cookie == request.cookie
            && c.change == change
    });
    let mut entries = cached.map_or(fresh, |c| c.stream);
    let mut cookie = request.cookie;
    out.0.extend(verifier);
    let mut eof = true;
    let mut entry = Words::default();
    let mut dir_bytes = 0usize;
    let mut count = 0;
    while let Some(Dirent {
        offset,
        inode,
        kind,
        name,
    }) = entries.peek().map_err(status)?
    {
        if count == export.readdir_max_entries {
            eof = false;
            break;
        }
        let requested = request.attr_request;
        entry.0.clear();
        entry.word(1);
        entry.wide(offset + 3);
        entry.opaque(name.to_bytes());
        // dircount covers the cookie and name, excluding the list marker.
        let directory_bytes = entry.0.len() - 4;
        if basic && let Some(info) = BasicAttrs::child(directory_fd, name, metadata.dev(), fsid) {
            info.encode(&mut entry, requested);
        } else if needs_attrs {
            match export.directory_entry(
                handle,
                name.to_bytes(),
                handles,
                requested,
                features.referrals && asks_referral_location(requested),
                filesystem.is_some(),
            ) {
                Ok(info) if features.referrals && referral::is_marker(&info.metadata) => {
                    referral_attrs(
                        &mut entry,
                        requested,
                        &info.metadata,
                        info.referral.as_ref(),
                        info.crossed_mount.then_some(inode),
                        export.filesystem_id(info.metadata.dev()),
                    )?;
                }
                Ok(crate::export::DirectoryEntry {
                    metadata,
                    wire,
                    named_attr,
                    acl,
                    filesystem: child_filesystem,
                    crossed_mount,
                    ..
                }) => attrs(
                    &mut entry,
                    &metadata,
                    &wire,
                    requested,
                    child_filesystem.as_ref().or(filesystem.as_ref()),
                    AttributeFeatures {
                        named_attr,
                        acl: acl.as_deref(),
                        mounted_on_fileid: crossed_mount.then_some(inode),
                        filesystem_id: Some(export.filesystem_id(metadata.dev())),
                        ctime: if features.allow_delegated_times {
                            export
                                .cached_handle(&wire)
                                .ok()
                                .flatten()
                                .map(|handle| export.reported_ctime(handle, &metadata))
                        } else {
                            None
                        },
                        ..features
                    },
                ),
                Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {
                    entries.advance();
                    continue;
                }
                Err(error) => {
                    // A readable directory can expose its native entries even if
                    // search permission prevents looking up a child.
                    if error.raw_os_error() == Some(libc::EACCES)
                        && let Some(values) = dirent_attributes(requested, inode, kind)
                    {
                        entry.bitmap(requested.map);
                        entry.opaque(&values.0);
                    } else if requests(requested, FATTR4_RDATTR_ERROR) {
                        entry.bitmap(mask(std::iter::once(FATTR4_RDATTR_ERROR)));
                        entry.opaque(&status(error).to_be_bytes());
                    } else {
                        return Err(status(error));
                    }
                }
            }
        } else {
            entry.bitmap([0; 3]);
            entry.opaque(&[]);
        }
        if out.0.len() + entry.0.len() + 8 > maxcount
            || (request.dircount != 0 && dir_bytes + directory_bytes > request.dircount as usize)
        {
            if dir_bytes == 0 {
                return Err(nfsstat4_NFS4ERR_TOOSMALL);
            }
            eof = false;
            break;
        }
        out.0.extend_from_slice(&entry.0);
        entries.advance();
        cookie = offset + 3;
        dir_bytes += directory_bytes;
        count += 1;
    }
    if basic && !eof {
        *export.continuation.get_mut().unwrap() = Some(crate::export::Continuation {
            handle,
            cookie,
            change,
            stream: entries,
        });
    }
    out.word(0);
    out.word(u32::from(eof));
    Ok(())
}

// Successful result bodies for operations that change server state, including
// the largest supported attribute bitmap in OPEN, CREATE and SETATTR.
#[allow(non_upper_case_globals)]
pub fn mutation_result_size(operation: nfs_opnum4) -> Option<usize> {
    Some(match operation {
        nfs_opnum4_NFS4_OP_OPEN => 56,
        nfs_opnum4_NFS4_OP_CREATE => 32,
        nfs_opnum4_NFS4_OP_COPY => 32,
        nfs_opnum4_NFS4_OP_COPY_NOTIFY if inter_copy::enabled() => 104,
        nfs_opnum4_NFS4_OP_RENAME | nfs_opnum4_NFS4_OP_RENAME2 => 40,
        nfs_opnum4_NFS4_OP_LINK
        | nfs_opnum4_NFS4_OP_REMOVE
        | nfs_opnum4_NFS4_OP_SETXATTR
        | nfs_opnum4_NFS4_OP_REMOVEXATTR => 20,
        nfs_opnum4_NFS4_OP_CLOSE
        | nfs_opnum4_NFS4_OP_OPEN_CONFIRM
        | nfs_opnum4_NFS4_OP_WRITE
        | nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE
        | nfs_opnum4_NFS4_OP_LOCK
        | nfs_opnum4_NFS4_OP_LOCKU => 16,
        nfs_opnum4_NFS4_OP_SETATTR | nfs_opnum4_NFS4_OP_LAYOUTCOMMIT => 12,
        nfs_opnum4_NFS4_OP_LAYOUTRETURN => 20,
        nfs_opnum4_NFS4_OP_COMMIT => 8,
        nfs_opnum4_NFS4_OP_BACKCHANNEL_CTL
        | nfs_opnum4_NFS4_OP_DESTROY_SESSION
        | nfs_opnum4_NFS4_OP_DESTROY_CLIENTID
        | nfs_opnum4_NFS4_OP_ALLOCATE
        | nfs_opnum4_NFS4_OP_DEALLOCATE
        | nfs_opnum4_NFS4_OP_OFFLOAD_CANCEL => 0,
        _ => return None,
    })
}

fn require_data_write(export: &Export) -> Result<(), nfsstat4> {
    if export.metadata_only {
        return Err(nfsstat4_NFS4ERR_ROFS);
    }
    require_writable(export)
}

fn require_writable(export: &Export) -> Result<(), nfsstat4> {
    if !export.writable {
        return Err(nfsstat4_NFS4ERR_ROFS);
    }
    Ok(())
}

fn change_info(
    out: &mut Words,
    before: &Metadata,
    export: &Export,
    directory: Handle,
) -> Result<(), nfsstat4> {
    let after = export
        .file(directory)
        .and_then(|f| f.metadata())
        .map_err(status)?;
    out.word(0);
    out.wide(change_time(export.reported_ctime(directory, before)));
    out.wide(change_time(export.reported_ctime(directory, &after)));
    Ok(())
}

// SAFETY: A nonempty decoded XDR value owns the specified number of bytes.
unsafe fn text(value: utf8string, _op: &nfs_argop4) -> &[u8] {
    if value.utf8string_len == 0 {
        return &[];
    }
    // SAFETY: The caller keeps the owning operation live for this borrow.
    unsafe {
        std::slice::from_raw_parts(value.utf8string_val.cast(), value.utf8string_len as usize)
    }
}

pub(crate) fn valid_utf8(bytes: &[u8]) -> bool {
    // Ganesha excludes U+FFFE and U+FFFF in strict mode.
    std::str::from_utf8(bytes).is_ok_and(|text| !text.contains(['\u{fffe}', '\u{ffff}']))
}

// SAFETY: The decoded name is borrowed from the live operation.
unsafe fn filename(
    value: utf8string,
    op: &nfs_argop4,
    enforce_utf8_validation: bool,
) -> Result<&[u8], nfsstat4> {
    // SAFETY: The caller keeps the owning operation live for this borrow.
    let name = unsafe { text(value, op) };
    if name.is_empty() || name.contains(&0) {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    if name.len() > libc::NAME_MAX as usize {
        return Err(nfsstat4_NFS4ERR_NAMETOOLONG);
    }
    if matches!(name, b"." | b"..") {
        return Err(nfsstat4_NFS4ERR_BADNAME);
    }
    let slash = name.iter().position(|&byte| byte == b'/');
    if enforce_utf8_validation {
        // The first invalid byte determines the error.
        let prefix = &name[..slash.unwrap_or(name.len())];
        if !valid_utf8(prefix) {
            return Err(nfsstat4_NFS4ERR_INVAL);
        }
    }
    if slash.is_some() {
        return Err(nfsstat4_NFS4ERR_BADCHAR);
    }
    Ok(name)
}

#[derive(Default)]
pub(crate) struct SetAttrs {
    acl: Option<posix_acl::Acl>,
    mode: Option<u32>,
    size: Option<u64>,
    uid: Option<u32>,
    gid: Option<u32>,
    atime: Option<libc::timespec>,
    mtime: Option<libc::timespec>,
    delegated_atime: Option<libc::timespec>,
    delegated_mtime: Option<libc::timespec>,
    bitmap: [u32; 3],
}

impl SetAttrs {
    fn creation(&self, default_mode: u32, umask: u32) -> CreationAttrs<'_> {
        CreationAttrs {
            acl: self.acl.as_ref(),
            mode: self.mode.unwrap_or(default_mode) & !umask,
            size: self.size,
            uid: self.uid,
            gid: self.gid,
            atime: self.atime,
            mtime: self.mtime,
        }
    }

    // SAFETY: The caller owns the live decoded XDR arguments.
    unsafe fn decode(
        args: fattr4,
        allowed: impl Iterator<Item = u32>,
        features: AttributeFeatures<'_>,
    ) -> Result<Self, nfsstat4> {
        let bitmap = args.attrmask.map;
        let supported = mask(allowed);
        if bitmap
            .into_iter()
            .zip(supported)
            .any(|(asked, valid)| asked & !valid != 0)
        {
            let read_only = readable_attributes(features).any(|attr| {
                requests(args.attrmask, attr)
                    && attr != FATTR4_ACL
                    && !SETATTR_ATTRS.contains(&attr)
            });
            return Err(if read_only {
                nfsstat4_NFS4ERR_INVAL
            } else {
                nfsstat4_NFS4ERR_ATTRNOTSUPP
            });
        }
        let has = |attr: u32| bitmap[attr as usize / 32] & (1 << (attr % 32)) != 0;
        // SAFETY: The caller keeps the decoded attribute buffer alive during this parse.
        let mut bytes = unsafe { attribute_payload(&args) };
        let size = if has(FATTR4_SIZE) {
            let size = u64::from_be_bytes(take(&mut bytes)?);
            if size > i64::MAX as u64 {
                return Err(nfsstat4_NFS4ERR_FBIG);
            }
            Some(size)
        } else {
            None
        };
        let acl = has(FATTR4_ACL)
            .then(|| posix_acl::Acl::decode(&mut bytes))
            .transpose()?;
        let mode = if has(FATTR4_MODE) {
            Some(u32::from_be_bytes(take(&mut bytes)?) & 0o7777)
        } else {
            None
        };
        let uid = has(FATTR4_OWNER)
            .then(|| decode_owner(&mut bytes))
            .transpose()?;
        let gid = has(FATTR4_OWNER_GROUP)
            .then(|| decode_owner(&mut bytes))
            .transpose()?;
        let atime = has(FATTR4_TIME_ACCESS_SET)
            .then(|| decode_time(&mut bytes))
            .transpose()?;
        let mtime = has(FATTR4_TIME_MODIFY_SET)
            .then(|| decode_time(&mut bytes))
            .transpose()?;
        let delegated_atime = has(FATTR4_TIME_DELEG_ACCESS)
            .then(|| decode_nfstime(&mut bytes))
            .transpose()?;
        let delegated_mtime = has(FATTR4_TIME_DELEG_MODIFY)
            .then(|| decode_nfstime(&mut bytes))
            .transpose()?;
        if !bytes.is_empty() {
            return Err(nfsstat4_NFS4ERR_BADXDR);
        }
        Ok(Self {
            acl,
            mode,
            size,
            uid,
            gid,
            atime,
            mtime,
            delegated_atime,
            delegated_mtime,
            bitmap,
        })
    }
}

// SAFETY: The caller owns the live decoded fattr4 value for the supplied borrow.
unsafe fn attribute_payload(args: &fattr4) -> &[u8] {
    let length = args.attr_vals.attrlist4_len as usize;
    if length == 0 {
        return &[];
    }
    // SAFETY: The live XDR allocation contains the stated number of bytes.
    unsafe { std::slice::from_raw_parts(args.attr_vals.attrlist4_val.cast(), length) }
}

fn decode_owner(bytes: &mut &[u8]) -> Result<u32, nfsstat4> {
    let name = take_opaque(bytes, NFS4_OPAQUE_LIMIT as usize)?;
    numeric_owner(name)
        .filter(|&id| id != u32::MAX)
        .ok_or(nfsstat4_NFS4ERR_BADOWNER)
}

pub(crate) fn numeric_owner(name: &[u8]) -> Option<u32> {
    if name.is_empty() || !name.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(name).ok()?.parse().ok()
}

pub(crate) fn take_opaque<'a>(bytes: &mut &'a [u8], limit: usize) -> Result<&'a [u8], nfsstat4> {
    let length = u32::from_be_bytes(take(bytes)?) as usize;
    if length > limit || bytes.len() < length.next_multiple_of(4) {
        return Err(nfsstat4_NFS4ERR_BADXDR);
    }
    let (data, rest) = bytes.split_at(length.next_multiple_of(4));
    *bytes = rest;
    Ok(&data[..length])
}

pub(crate) fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], nfsstat4> {
    let (value, rest) = bytes.split_first_chunk().ok_or(nfsstat4_NFS4ERR_BADXDR)?;
    *bytes = rest;
    Ok(*value)
}

#[allow(non_upper_case_globals)]
fn decode_time(bytes: &mut &[u8]) -> Result<libc::timespec, nfsstat4> {
    match u32::from_be_bytes(take(bytes)?) {
        time_how4_SET_TO_SERVER_TIME4 => Ok(libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_NOW,
        }),
        time_how4_SET_TO_CLIENT_TIME4 => decode_nfstime(bytes),
        _ => Err(nfsstat4_NFS4ERR_BADXDR),
    }
}

pub(crate) fn decode_nfstime(bytes: &mut &[u8]) -> Result<libc::timespec, nfsstat4> {
    let seconds = i64::from_be_bytes(take(bytes)?);
    let nanos = u32::from_be_bytes(take(bytes)?);
    if nanos >= 1_000_000_000 {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    Ok(libc::timespec {
        tv_sec: seconds,
        tv_nsec: nanos.into(),
    })
}

fn check_write_offset(limit: u64, offset: u64, count: u64) -> Result<(), nfsstat4> {
    let end = offset.checked_add(count).ok_or(nfsstat4_NFS4ERR_INVAL)?;
    if end > limit {
        return Err(nfsstat4_NFS4ERR_FBIG);
    }
    Ok(())
}

fn copy_range(
    source: &File,
    args: COPY4args,
    max_write_offset: u64,
) -> Result<CopyRange, nfsstat4> {
    let size = source.metadata().map_err(status)?.len();
    let available = size.saturating_sub(args.ca_src_offset);
    let count = if args.ca_count == 0 {
        available
    } else {
        args.ca_count
    };
    if count > available {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    if count != 0 {
        check_write_offset(
            max_write_offset.min(i64::MAX as u64),
            args.ca_dst_offset,
            count,
        )?;
    }

    Ok(CopyRange {
        source: args.ca_src_offset,
        destination: args.ca_dst_offset,
        count,
    })
}

fn xattr_target(
    export: &Export,
    current: &Current,
) -> Result<(Handle, Metadata, Option<CString>), nfsstat4> {
    let handle = current.handle()?;
    if !export.xattrs_supported {
        return Err(nfsstat4_NFS4ERR_NOTSUPP);
    }
    let file = export.file(handle).map_err(status)?;
    let metadata = file.metadata().map_err(status)?;
    // VFS xattr operations require a live data reference after the last unlink,
    // but a stale xattr request leaves the cached filehandle available.
    if metadata.nlink() == 0 && !export.has_data_reference(handle) {
        return Err(nfsstat4_NFS4ERR_STALE);
    }
    // Linux restricts user.* to files and directories. Never resolve a
    // symlink target or open a special file for an attribute operation.
    let path = (metadata.is_file() || metadata.is_dir()).then(|| proc_fd_path(file));
    Ok((handle, metadata, path))
}

fn xattr_name(name: &[u8]) -> Result<CString, nfsstat4> {
    if name.is_empty() {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    if name.len() > 255 - XATTR_PREFIX.len() {
        return Err(nfsstat4_NFS4ERR_NAMETOOLONG);
    }
    let name = CString::new([XATTR_PREFIX, name].concat()).map_err(|_| nfsstat4_NFS4ERR_INVAL)?;
    if name.as_c_str() == EXCLUSIVE_VERIFIER {
        return Err(nfsstat4_NFS4ERR_NOXATTR);
    }
    Ok(name)
}

fn xattr_size(result: isize) -> Result<usize, nfsstat4> {
    if result >= 0 {
        return Ok(result as usize);
    }
    Err(xattr_status(io::Error::last_os_error()))
}

fn xattr_status(error: io::Error) -> nfsstat4 {
    match error.raw_os_error() {
        Some(libc::ENODATA) => nfsstat4_NFS4ERR_NOXATTR,
        Some(libc::E2BIG | libc::ERANGE) => nfsstat4_NFS4ERR_XATTR2BIG,
        _ => status(error),
    }
}

fn get_xattr(out: &mut Words, path: &CStr, name: &CStr) -> Result<(), nfsstat4> {
    // Like Ganesha VFS, try a small buffer first and query the size on ERANGE.
    let mut small = [0; 1024];
    // SAFETY: The path and name are terminated and the buffer is writable.
    let size = unsafe {
        libc::getxattr(
            path.as_ptr(),
            name.as_ptr(),
            small.as_mut_ptr().cast(),
            small.len(),
        )
    };
    if size >= 0 {
        out.opaque(&small[..size as usize]);
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ERANGE) {
        return Err(xattr_status(error));
    }
    // SAFETY: Linux accepts NULL and a zero length to query the value size.
    let size = xattr_size(unsafe {
        libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0)
    })?;
    if size > XATTR_MAX_SIZE {
        return Err(nfsstat4_NFS4ERR_XATTR2BIG);
    }
    if size == 0 {
        out.opaque(&[]);
        return Ok(());
    }
    let mut value = vec![0; size];
    // SAFETY: The buffer is live and has the queried length.
    let size = xattr_size(unsafe {
        libc::getxattr(
            path.as_ptr(),
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            value.len(),
        )
    })?;
    out.opaque(&value[..size]);
    Ok(())
}

fn list_xattrs(out: &mut Words, path: Option<&CStr>, args: LISTXATTR4args) -> Result<(), nfsstat4> {
    // Cookie, array length, and EOF consume 16 bytes before encoding keys.
    // COMPOUND checks the negotiated response and reply-cache sizes separately.
    let limit = args.lxa_maxcount as usize;
    if limit < 16 {
        return Err(nfsstat4_NFS4ERR_TOOSMALL);
    }
    let mut bytes;
    let listed = if let Some(path) = path {
        bytes = vec![0u8; XATTR_MAX_SIZE];
        read_xattr_names(path, &mut bytes).map_err(xattr_status)?
    } else {
        &[][..]
    };
    let mut names: Vec<_> = visible_xattr_names(listed).collect();
    names.sort_unstable();

    let start = usize::try_from(args.lxa_cookie).map_err(|_| nfsstat4_NFS4ERR_BAD_COOKIE)?;
    let remaining = names.get(start..).ok_or(nfsstat4_NFS4ERR_BAD_COOKIE)?;
    let mut used = 16;
    let mut count = 0;
    for name in remaining {
        used += 4 + name.len().next_multiple_of(4);
        if used > limit {
            break;
        }
        count += 1;
    }
    if count == 0 && !remaining.is_empty() {
        return Err(nfsstat4_NFS4ERR_TOOSMALL);
    }
    out.wide((start + count) as u64);
    out.word(count as u32);
    for name in &remaining[..count] {
        out.opaque(name);
    }
    out.word(u32::from(count == remaining.len()));
    Ok(())
}

fn seek_extent(
    file: &File,
    offset: u64,
    size: u64,
    whence: libc::c_int,
) -> Result<Option<u64>, nfsstat4> {
    if offset >= size {
        return Ok(None);
    }
    // SAFETY: The fd is live and offset is below the file size returned by
    // stat. All data I/O on this descriptor uses explicit offsets.
    let found = unsafe { libc::lseek(file.as_raw_fd(), offset as libc::off_t, whence) };
    if found >= 0 {
        return Ok(Some((found as u64).min(size)));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENXIO) => Ok(None),
        Some(libc::EINVAL | libc::EOPNOTSUPP) if whence == libc::SEEK_DATA => Ok(Some(offset)),
        Some(libc::EINVAL | libc::EOPNOTSUPP) => Ok(Some(size)),
        _ => Err(status(error)),
    }
}

fn read_plus_data(out: &mut Words, eof: bool, offset: u64, data: &[u8]) {
    out.word(u32::from(eof));
    if eof && data.is_empty() {
        // Linux nfsd emits an empty segment array at EOF.
        out.word(0);
        return;
    }
    out.word(1);
    out.word(data_content4_NFS4_CONTENT_DATA);
    out.wide(offset);
    out.opaque(data);
}

fn read_plus(
    out: &mut Words,
    file: &File,
    offset: u64,
    size: u64,
    count: u32,
    budget: usize,
) -> Result<(), nfsstat4> {
    if offset >= size {
        read_plus_data(out, true, offset, &[]);
        return Ok(());
    }
    let requested_end = (offset + u64::from(count)).min(size);
    let next_data = seek_extent(file, offset, size, libc::SEEK_DATA)?.unwrap_or(size);
    if next_data > offset {
        let end = next_data.min(requested_end);
        out.word(u32::from(end == size));
        out.word(1);
        out.word(data_content4_NFS4_CONTENT_HOLE);
        out.wide(offset);
        out.wide(end - offset);
    } else {
        // A short reply describes the first extent. The caller can continue
        // from its end. Reserve the segment's discriminant, offset and length.
        let next_hole = seek_extent(file, offset, size, libc::SEEK_HOLE)?.unwrap_or(size);
        // An out-of-band truncation or hole punch can move the extent
        // between the two seeks. Fall back to a positional read in that case.
        let end = if next_hole == offset {
            requested_end
        } else {
            next_hole.min(requested_end)
        };
        let length = ((end - offset) as usize).min(budget.saturating_sub(16));
        let mut bytes = vec![0; length];
        let len = file.read_at(&mut bytes, offset).map_err(status)?;
        read_plus_data(
            out,
            offset + len as u64 >= size || len == 0,
            offset,
            &bytes[..len],
        );
    }
    Ok(())
}

pub(crate) fn status(error: io::Error) -> nfsstat4 {
    match error.raw_os_error() {
        Some(libc::ENOENT) => nfsstat4_NFS4ERR_NOENT,
        Some(libc::ENOTDIR) => nfsstat4_NFS4ERR_NOTDIR,
        Some(libc::ELOOP) => nfsstat4_NFS4ERR_SYMLINK,
        Some(libc::ENODEV) => nfsstat4_NFS4ERR_WRONG_TYPE,
        Some(libc::EACCES) => nfsstat4_NFS4ERR_ACCESS,
        Some(libc::EINVAL) => nfsstat4_NFS4ERR_INVAL,
        Some(libc::EISDIR) => nfsstat4_NFS4ERR_ISDIR,
        Some(libc::EROFS) => nfsstat4_NFS4ERR_ROFS,
        Some(libc::EFBIG) => nfsstat4_NFS4ERR_FBIG,
        Some(libc::ESTALE) => nfsstat4_NFS4ERR_STALE,
        Some(libc::EMFILE | libc::ENFILE) => nfsstat4_NFS4ERR_RESOURCE,
        Some(libc::EMLINK) => nfsstat4_NFS4ERR_MLINK,
        Some(libc::ENOSPC) => nfsstat4_NFS4ERR_NOSPC,
        Some(libc::EEXIST) => nfsstat4_NFS4ERR_EXIST,
        Some(libc::ENOTEMPTY) => nfsstat4_NFS4ERR_NOTEMPTY,
        Some(libc::ENAMETOOLONG) => nfsstat4_NFS4ERR_NAMETOOLONG,
        Some(libc::EPERM) => nfsstat4_NFS4ERR_PERM,
        Some(libc::EOPNOTSUPP) => nfsstat4_NFS4ERR_NOTSUPP,
        Some(libc::EDQUOT) => nfsstat4_NFS4ERR_DQUOT,
        Some(libc::EXDEV) => nfsstat4_NFS4ERR_XDEV,
        _ => nfsstat4_NFS4ERR_IO,
    }
}

#[derive(Default)]
pub struct Current {
    group_owner: Option<u64>,
    pub group_parent: Option<(Handle, Vec<u8>, Handle)>,
    retained_group_open: bool,
    pub pending_group_recovery: bool,
    pub peer: Option<std::net::IpAddr>,
    pub foreign: Option<inter_copy::ForeignSource>,
    pub after_lookup: bool,
    pub create_sync: crate::export::CreateSync,
    pub handle: Option<Handle>,
    minor: u32,
    pub backchannel: Option<(SEQUENCE4args, Route)>,
    pub legacy_callback: Option<Arc<crate::legacy_callback::Channel>>,
    pub pending_offloads: Vec<Pending>,
    pub pending_recalls: Vec<Recall>,
    pub pending_getattr: Vec<Getattr>,
    saved: Option<(Handle, Option<StateKey>)>,
    state: Option<StateKey>,
}

impl Current {
    pub fn set_foreign(&mut self, source: inter_copy::ForeignSource) {
        self.handle = None;
        self.state = None;
        self.saved = None;
        self.foreign = Some(source);
    }
    pub fn saved_parent(&self) -> bool {
        self.saved
            .is_some_and(|(handle, _)| self.handle == Some(handle))
    }

    pub fn new(minor: u32) -> Self {
        Self {
            minor,
            ..Self::default()
        }
    }

    fn attribute_features(&self, export: &Export) -> AttributeFeatures<'_> {
        AttributeFeatures {
            minor: self.minor,
            link_support: export.link_support,
            symlink_support: export.symlink_support,
            can_set_client_time: export.can_set_client_time,
            max_read_size: export.max_read_size,
            advertised_max_write: export.advertised_max_write,
            posix_acl: export.posix_acl,
            acl: None,
            xattrs: (self.minor >= 2).then_some(export.xattrs_supported),
            named_attr: false,
            referrals: export.referrals,
            delegated: None,
            ctime: None,
            mounted_on_fileid: None,
            filesystem_id: None,
            pnfs: self.minor >= 1 && pnfs::DEVICE.get().is_some(),
            allow_delegated_times: export.delegation_policy.allows(false) && export.writable,
        }
    }

    fn object_features(
        &self,
        export: &Export,
        file: &File,
        metadata: &Metadata,
        requested: bitmap4,
        handle: Handle,
    ) -> AttributeFeatures<'_> {
        AttributeFeatures {
            named_attr: export.xattrs_supported
                && requests(requested, FATTR4_NAMED_ATTR)
                && has_named_xattrs(file, metadata),
            ctime: Some(export.reported_ctime(handle, metadata)),
            filesystem_id: Some(export.filesystem_id(metadata.dev())),
            mounted_on_fileid: requests(requested, FATTR4_MOUNTED_ON_FILEID)
                .then(|| export.mounted_on_fileid(handle))
                .flatten(),
            ..self.attribute_features(export)
        }
    }

    fn getattr(
        &self,
        export: &Export,
        handle: Handle,
        requested: bitmap4,
        delegated: Option<DelegatedAttrs>,
        out: &mut Words,
    ) -> Result<(), nfsstat4> {
        if requested.bitmap4_len == 0 {
            out.bitmap([0; 3]);
            out.opaque(&[]);
            return Ok(());
        }
        let (file, metadata) = if self.after_lookup
            && !export.has_delegations()
            && let Some(attrs) = export.lookup_attributes(handle)
        {
            attrs
        } else {
            export.attributes(handle).map_err(status)?
        };
        if export.referrals && referral::is_marker(&metadata) {
            let location = if asks_referral_location(requested) {
                export.referral_location(file)
            } else {
                None
            };
            let mounted_on_fileid = requests(requested, FATTR4_MOUNTED_ON_FILEID)
                .then(|| export.mounted_on_fileid(handle))
                .flatten();
            return referral_attrs(
                out,
                requested,
                &metadata,
                location.as_ref(),
                mounted_on_fileid,
                export.filesystem_id(metadata.dev()),
            );
        }
        if delegated.is_none()
            && !requests(requested, FATTR4_MOUNTED_ON_FILEID)
            && basic_request(requested)
        {
            BasicAttrs {
                mode: metadata.mode(),
                size: metadata.len(),
                fsid: export.filesystem_id(metadata.dev()),
                inode: metadata.ino(),
                links: metadata.nlink() as u32,
            }
            .encode(out, requested);
            return Ok(());
        }
        let filesystem = filesystem_attrs(file, requested)?;
        let acl = posix_acl::read_requested(file, &metadata, requested, export.posix_acl)
            .map_err(status)?;
        attrs(
            out,
            &metadata,
            &export.wire_handle(handle).map_err(status)?,
            requested,
            filesystem.as_ref(),
            AttributeFeatures {
                delegated,
                acl: acl.as_deref(),
                ..self.object_features(export, file, &metadata, requested, handle)
            },
        );
        Ok(())
    }

    fn state_key(&self, id: stateid4) -> Result<([u8; 12], u32), nfsstat4> {
        let key = id.other.map(|byte| byte.to_ne_bytes()[0]);
        if self.minor != 0 && key == [0; 12] && id.seqid == 1 {
            return self
                .state
                .map(|key| (key, 0))
                .ok_or(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        Ok((key, id.seqid))
    }

    fn layout_state_key(&self, id: stateid4) -> Result<(StateKey, u32), nfsstat4> {
        // Only the special current stateid can resolve to the latest layout sequence.
        if id.seqid == 0 {
            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        self.state_key(id)
    }

    fn offload_stateid(&self, mut id: stateid4) -> Result<stateid4, nfsstat4> {
        // Copy offload stateids always have seqid 1. A special current
        // stateid resolves to the job established earlier in this compound.
        if id.seqid == 1 && id.other == [0; 12] {
            id.other = self.state_key(id)?.0.map(|byte| byte as _);
        }
        Ok(id)
    }

    pub(crate) fn open_file<'a>(
        &self,
        export: &'a Export,
        client: u64,
        id: stateid4,
    ) -> Result<&'a OpenFile, nfsstat4> {
        self.open_file_at(export, client, self.handle()?, id)
    }

    fn open_file_at<'a>(
        &self,
        export: &'a Export,
        client: u64,
        handle: Handle,
        id: stateid4,
    ) -> Result<&'a OpenFile, nfsstat4> {
        let (key, sequence) = self.state_key(id)?;
        let state = export
            .state_file(client, handle, key)
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
        if self.minor == 0
            && !state
                .owner
                .wire()
                .is_some_and(|name| export.legacy_open_confirmed(client, name))
        {
            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        if self.minor == 0 || sequence != 0 {
            check_state_sequence(sequence, state.sequence)?;
        }
        Ok(state)
    }

    fn io_file<'a>(
        &self,
        export: &'a Export,
        client: u64,
        handle: Handle,
        id: stateid4,
    ) -> Result<&'a OpenFile, nfsstat4> {
        let (key, seq) = self.state_key(id)?;
        if export.state_file(client, handle, key).is_some() {
            return self.open_file_at(export, client, handle, id);
        }
        let open = export.lock_open(client, handle, key, seq)?;
        export
            .state_file(client, handle, open)
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)
    }

    fn recall_callback(&self) -> Option<Callback> {
        if let Some(channel) = self.legacy_callback.as_ref() {
            return Some(Callback::Legacy(Arc::clone(channel)));
        }
        self.backchannel
            .as_ref()
            .filter(|(_, channel)| channel.usable())
            .map(|(_, channel)| Callback::Session(channel.clone()))
    }

    fn io_data<'a>(
        &self,
        export: &'a Export,
        client: u64,
        handle: Handle,
        id: stateid4,
        write: bool,
    ) -> Result<&'a Arc<File>, nfsstat4> {
        let (key, seq) = self.state_key(id)?;
        match export.delegation_file(handle, client, key, seq, write) {
            Ok(Some(_)) if self.minor == 0 && seq == 0 => return Err(nfsstat4_NFS4ERR_BAD_STATEID),
            Ok(Some(file)) => return Ok(file),
            Err(error) if self.minor == 0 && error == nfsstat4_NFS4ERR_DELEG_REVOKED => {
                return Err(nfsstat4_NFS4ERR_ADMIN_REVOKED);
            }
            Err(error) => return Err(error),
            Ok(None) => {}
        }
        let state = self.io_file(export, client, handle, id)?;
        let file = if write { &state.write } else { &state.read };
        file.as_ref().ok_or(nfsstat4_NFS4ERR_OPENMODE)
    }

    fn copy_file(
        &self,
        export: &Export,
        client: u64,
        handle: Handle,
        id: stateid4,
        write: bool,
    ) -> Result<Arc<File>, nfsstat4> {
        if anonymous(id) {
            let access = if write {
                OPEN4_SHARE_ACCESS_WRITE
            } else {
                OPEN4_SHARE_ACCESS_READ
            };
            export.check_anonymous_io(handle, access)?;
            export
                .open_anonymous_data(handle, write)
                .map(Arc::new)
                .map_err(status)
        } else {
            self.io_data(export, client, handle, id, write)
                .map(Arc::clone)
        }
    }

    fn recall_named(
        &mut self,
        export: &mut Export,
        dir: Handle,
        name: &[u8],
        layout: bool,
    ) -> Result<(), nfsstat4> {
        if !export.has_delegations() && (!layout || pnfs::DEVICE.get().is_none()) {
            return Ok(());
        }
        match export.lookup(dir, name) {
            Ok(handle) => {
                if layout {
                    export.recall_layouts(handle, &mut self.pending_recalls)?;
                }
                export.delegation_conflict(handle, 0, true, &mut self.pending_recalls)
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
            Err(error) => Err(status(error)),
        }
    }

    fn set_handle(&mut self, handle: Handle) {
        self.handle = Some(handle);
        self.state = None;
    }

    fn handle(&self) -> Result<Handle, nfsstat4> {
        self.handle.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)
    }
}

#[allow(non_upper_case_globals)]
pub fn changes_recovery(operation: nfs_opnum4) -> bool {
    matches!(
        operation,
        nfs_opnum4_NFS4_OP_OPEN
            | nfs_opnum4_NFS4_OP_CLOSE
            | nfs_opnum4_NFS4_OP_OPEN_CONFIRM
            | nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE
            | nfs_opnum4_NFS4_OP_LOCK
            | nfs_opnum4_NFS4_OP_LOCKU
            | nfs_opnum4_NFS4_OP_DELEGRETURN
            | nfs_opnum4_NFS4_OP_LAYOUTGET
            | nfs_opnum4_NFS4_OP_LAYOUTRETURN
            | nfs_opnum4_NFS4_OP_RECLAIM_COMPLETE
    )
}

#[allow(non_upper_case_globals)]
fn needs_normal_io(operation: nfs_opnum4) -> bool {
    matches!(
        operation,
        nfs_opnum4_NFS4_OP_WRITE
            | nfs_opnum4_NFS4_OP_REMOVE
            | nfs_opnum4_NFS4_OP_CREATE
            | nfs_opnum4_NFS4_OP_ALLOCATE
            | nfs_opnum4_NFS4_OP_DEALLOCATE
            | nfs_opnum4_NFS4_OP_SETXATTR
            | nfs_opnum4_NFS4_OP_REMOVEXATTR
    )
}

fn anonymous(state: stateid4) -> bool {
    (state.seqid == 0 && state.other == [0; 12]) || read_bypass(state)
}

fn read_bypass(state: stateid4) -> bool {
    state.seqid == u32::MAX && state.other.map(|byte| byte.to_ne_bytes()[0]) == [0xff; 12]
}

fn require_regular_file(export: &Export, handle: Handle) -> Result<(), nfsstat4> {
    let kind = export.file_type(handle).map_err(status)?;
    if kind.is_file() {
        Ok(())
    } else if kind.is_dir() {
        Err(nfsstat4_NFS4ERR_ISDIR)
    } else {
        Err(nfsstat4_NFS4ERR_INVAL)
    }
}

#[allow(non_upper_case_globals)]
pub(crate) fn state_operation_handle(
    current: &Current,
    export: &Export,
    operation: nfs_opnum4,
) -> Result<Handle, nfsstat4> {
    let handle = current.handle()?;
    match require_regular_file(export, handle) {
        Err(nfsstat4_NFS4ERR_ISDIR)
            if operation == nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE
                || operation == nfs_opnum4_NFS4_OP_DELEGRETURN =>
        {
            Err(nfsstat4_NFS4ERR_INVAL)
        }
        result => result.map(|()| handle),
    }
}

fn lock_handle(current: &Current, export: &Export) -> Result<Handle, nfsstat4> {
    let handle = current.handle()?;
    let kind = export.file_type(handle).map_err(status)?;
    // RFC 8881 sections 18.10–18.12 distinguish symlinks from other
    // non-regular objects before validating the lock stateid.
    if kind.is_file() {
        Ok(handle)
    } else if kind.is_dir() {
        Err(nfsstat4_NFS4ERR_ISDIR)
    } else if current.minor == 0 {
        Err(nfsstat4_NFS4ERR_INVAL)
    } else if kind.is_symlink() {
        Err(nfsstat4_NFS4ERR_SYMLINK)
    } else {
        Err(nfsstat4_NFS4ERR_WRONG_TYPE)
    }
}

pub(crate) fn regular_io_handle(
    current: &Current,
    export: &Export,
    write: bool,
) -> Result<Handle, nfsstat4> {
    let handle = current.handle()?;
    if write {
        require_data_write(export)?;
    } else if export.metadata_only {
        return Err(nfsstat4_NFS4ERR_ACCESS);
    }
    require_regular_file(export, handle)?;
    Ok(handle)
}

// SAFETY: The caller owns the live decoded SETATTR arguments.
pub(crate) unsafe fn setattr_preflight(
    current: &Current,
    export: &Export,
    attrs: fattr4,
) -> Result<(Handle, SetAttrs), nfsstat4> {
    export.check_grace(false)?;
    let handle = current.handle()?;
    require_writable(export)?;
    let delegated = DELEGATION_TIMES.into_iter().filter(|_| current.minor >= 2);
    // SAFETY: The live SETATTR request owns the counted attribute buffer.
    let attrs = unsafe {
        SetAttrs::decode(
            attrs,
            settable_attrs(SETATTR_ATTRS, export.posix_acl).chain(delegated),
            current.attribute_features(export),
        )
    }?;
    if (attrs.atime.is_some() && attrs.delegated_atime.is_some())
        || (attrs.mtime.is_some() && attrs.delegated_mtime.is_some())
    {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    if attrs.size.is_some() {
        require_data_write(export)?;
        require_regular_file(export, handle)?;
    }
    if !export.can_set_client_time
        && ([attrs.atime, attrs.mtime]
            .into_iter()
            .flatten()
            .any(|time| time.tv_nsec != libc::UTIME_NOW)
            || attrs.delegated_atime.is_some()
            || attrs.delegated_mtime.is_some())
    {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    Ok((handle, attrs))
}

fn open_regular(
    export: &Export,
    handle: Handle,
    read: bool,
    write: bool,
) -> Result<File, nfsstat4> {
    export.open_data(handle, read, write).map_err(|error| {
        if error.raw_os_error() == Some(libc::ENODEV) {
            nfsstat4_NFS4ERR_SYMLINK
        } else {
            status(error)
        }
    })
}

#[allow(non_upper_case_globals)]
fn lock_kind_is_write(kind: nfs_lock_type4) -> Result<bool, nfsstat4> {
    match kind {
        nfs_lock_type4_READ_LT | nfs_lock_type4_READW_LT => Ok(false),
        nfs_lock_type4_WRITE_LT | nfs_lock_type4_WRITEW_LT => Ok(true),
        _ => Err(nfsstat4_NFS4ERR_INVAL),
    }
}

pub(crate) fn lock_stateful_preflight(
    current: &Current,
    export: &Export,
    kind: nfs_lock_type4,
) -> Result<Handle, nfsstat4> {
    let handle = lock_handle(current, export)?;
    lock_kind_is_write(kind)?;
    Ok(handle)
}

pub fn lock_range(kind: nfs_lock_type4, first: u64, length: u64) -> Result<Range, nfsstat4> {
    let write = lock_kind_is_write(kind)?;
    Range::new(first, length, write)
        .and_then(Range::for_backing_lock)
        .ok_or(nfsstat4_NFS4ERR_INVAL)
}

pub(crate) fn lock_test_preflight(
    current: &Current,
    export: &Export,
    args: LOCKT4args,
) -> Result<(Handle, Range), nfsstat4> {
    let handle = lock_handle(current, export)?;
    if args.length == 0 {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    export.check_grace(false)?;
    let range = lock_range(args.locktype, args.offset, args.length)?;
    Ok((handle, range))
}

fn encode_stateid(out: &mut Words, key: StateKey, sequence: u32) {
    out.word(sequence);
    out.0.extend(key);
}

pub(crate) fn encode_lock_denied(
    out: &mut Words,
    conflict: Conflict<'_>,
    budget: usize,
) -> nfsstat4 {
    let owner = conflict.owner;
    if budget < 32 + owner.len().next_multiple_of(4) {
        return nfsstat4_NFS4ERR_RESOURCE;
    }
    out.wide(conflict.range.first);
    // The Linux flock sentinel of zero is not a legal NFS lock length.
    out.wide(conflict.range.length());
    out.word(if conflict.range.write {
        nfs_lock_type4_WRITE_LT
    } else {
        nfs_lock_type4_READ_LT
    });
    out.wide(conflict.client);
    out.opaque(owner);
    nfsstat4_NFS4ERR_DENIED
}

// SAFETY: The counted owner buffer belongs to a live decoded operation.
pub(crate) unsafe fn lock_owner(owner: &state_owner4) -> Result<&[u8], nfsstat4> {
    // Minor versions 1 and 2 derive the client ID from SEQUENCE.
    if owner.owner.owner_len > NFS4_OPAQUE_LIMIT {
        return Err(nfsstat4_NFS4ERR_BADOWNER);
    }
    if owner.owner.owner_len == 0 {
        return Ok(&[]);
    }
    // SAFETY: The decoder keeps the nonempty counted buffer live.
    Ok(unsafe {
        std::slice::from_raw_parts(owner.owner.owner_val.cast(), owner.owner.owner_len as usize)
    })
}

// SAFETY: The caller passes a live decoded PUTFH operation.
unsafe fn putfh(op: &nfs_argop4) -> Result<crate::export::WireHandle, nfsstat4> {
    // SAFETY: The caller checked the opcode and retains its decoded argument.
    let fh = unsafe { op.nfs_argop4_u.opputfh.object };
    // SAFETY: PUTFH's decoded argument remains live through the copy.
    unsafe { decode_handle(fh) }
}

// SAFETY: The caller retains a live decoded filehandle.
unsafe fn decode_handle(fh: nfs_fh4) -> Result<crate::export::WireHandle, nfsstat4> {
    if fh.nfs_fh4_len as usize != WIRE_HANDLE_SIZE {
        return Err(nfsstat4_NFS4ERR_BADHANDLE);
    }
    // SAFETY: The decoded counted buffer lives through the copy.
    Ok(
        unsafe { std::slice::from_raw_parts(fh.nfs_fh4_val.cast(), WIRE_HANDLE_SIZE) }
            .try_into()
            .unwrap(),
    )
}

// SAFETY: The operations are live decoded arguments. The caller holds the
// export guard across this check and any subsequent shared execution.
#[allow(non_upper_case_globals)]
pub unsafe fn can_execute_shared(ops: &[nfs_argop4], export: &Export) -> bool {
    !export.has_delegations()
        && ops.iter().all(|op| match op.argop {
            nfs_opnum4_NFS4_OP_PUTFH => {
                // An invalid handle can fail under a shared guard too. Only a
                // valid cold handle needs to take the exclusive resolution path.
                // SAFETY: This arm matches a live decoded PUTFH operation.
                match unsafe { putfh(op) } {
                    Ok(wire) => !matches!(export.cached_handle(&wire), Ok(None)),
                    Err(_) => true,
                }
            }
            nfs_opnum4_NFS4_OP_PUTROOTFH
            | nfs_opnum4_NFS4_OP_PUTPUBFH
            | nfs_opnum4_NFS4_OP_GETFH
            | nfs_opnum4_NFS4_OP_SAVEFH
            | nfs_opnum4_NFS4_OP_RESTOREFH
            | nfs_opnum4_NFS4_OP_GETATTR
            | nfs_opnum4_NFS4_OP_READ
            | nfs_opnum4_NFS4_OP_READ_PLUS
            | nfs_opnum4_NFS4_OP_SEEK
            | nfs_opnum4_NFS4_OP_TEST_STATEID
            | nfs_opnum4_NFS4_OP_IO_ADVISE
            | nfs_opnum4_NFS4_OP_GETXATTR
            | nfs_opnum4_NFS4_OP_OFFLOAD_STATUS
            | nfs_opnum4_NFS4_OP_LISTXATTR => true,
            _ => false,
        })
}

// SAFETY: The caller owns the live decoded arguments.
#[allow(non_upper_case_globals)]
pub unsafe fn execute_shared(
    op: &nfs_argop4,
    export: &Export,
    current: &mut Current,
    out: &mut Words,
    read_budget: usize,
    client: u64,
) -> Result<(), nfsstat4> {
    // SAFETY: Each arm reads only the union field selected by the decoded opcode.
    unsafe {
        match op.argop {
            nfs_opnum4_NFS4_OP_PUTROOTFH | nfs_opnum4_NFS4_OP_PUTPUBFH => current.set_handle(ROOT),
            nfs_opnum4_NFS4_OP_PUTFH => {
                let handle = export
                    .cached_handle(&putfh(op)?)
                    .map_err(status)?
                    .ok_or(nfsstat4_NFS4ERR_STALE)?;
                current.set_handle(handle);
            }
            nfs_opnum4_NFS4_OP_GETFH => {
                let handle = current.handle()?;
                check_referral(export, handle)?;
                out.opaque(&export.wire_handle(handle).map_err(status)?)
            }
            nfs_opnum4_NFS4_OP_SAVEFH => current.saved = Some((current.handle()?, current.state)),
            nfs_opnum4_NFS4_OP_RESTOREFH => {
                let (handle, state) = current.saved.ok_or(nfsstat4_NFS4ERR_RESTOREFH)?;
                current.handle = Some(handle);
                current.state = state;
            }
            nfs_opnum4_NFS4_OP_GETATTR => {
                let requested = op.nfs_argop4_u.opgetattr.attr_request;
                let handle = current.handle()?;
                check_readable_attrs(requested, current.minor)?;
                current.getattr(export, handle, requested, None, out)?;
            }
            nfs_opnum4_NFS4_OP_OFFLOAD_STATUS => {
                let file = export.wire_handle(current.handle()?).map_err(status)?;
                let id = current.offload_stateid(op.nfs_argop4_u.opoffload_status.osa_stateid)?;
                let (copied, complete) = offload::status(client, &file, id)?;
                out.wide(copied);
                out.word(u32::from(complete.is_some()));
                if let Some(status) = complete {
                    out.word(status);
                }
            }
            nfs_opnum4_NFS4_OP_IO_ADVISE => {
                let args = op.nfs_argop4_u.opio_advise;
                let handle = current.handle()?;
                require_regular_file(export, handle)?;
                if anonymous(args.iar_stateid) {
                    out.word(0);
                } else {
                    let (key, sequence) = current.state_key(args.iar_stateid)?;
                    if export
                        .delegation_file(handle, client, key, sequence, false)?
                        .is_none()
                    {
                        current.io_file(export, client, handle, args.iar_stateid)?;
                    }
                    // Like Ganesha's VFS backend, accept valid hints and
                    // report that none were applied to the file.
                    out.word(1);
                    out.word(0);
                }
            }
            nfs_opnum4_NFS4_OP_GETXATTR => {
                let (_, _, path) = xattr_target(export, current)?;
                let name = xattr_name(text(op.nfs_argop4_u.opgetxattr.gxa_name, op))?;
                get_xattr(out, &path.ok_or(nfsstat4_NFS4ERR_NOXATTR)?, &name)?;
            }
            nfs_opnum4_NFS4_OP_LISTXATTR => {
                let (_, _, path) = xattr_target(export, current)?;
                let args = op.nfs_argop4_u.oplistxattr;
                list_xattrs(out, path.as_deref(), args)?;
            }
            nfs_opnum4_NFS4_OP_TEST_STATEID => {
                let states = op.nfs_argop4_u.optest_stateid.ts_stateids;
                out.word(states.ts_stateids_len);
                if states.ts_stateids_len != 0 {
                    let ids = std::slice::from_raw_parts(
                        states.ts_stateids_val,
                        states.ts_stateids_len as usize,
                    );
                    for &id in ids {
                        out.word(export.test_stateid(client, id));
                    }
                }
            }
            nfs_opnum4_NFS4_OP_READ | nfs_opnum4_NFS4_OP_READ_PLUS | nfs_opnum4_NFS4_OP_SEEK => {
                let (id, offset, mut count) = match op.argop {
                    nfs_opnum4_NFS4_OP_READ => {
                        let arg = op.nfs_argop4_u.opread;
                        (arg.stateid, arg.offset, arg.count)
                    }
                    nfs_opnum4_NFS4_OP_READ_PLUS => {
                        let arg = op.nfs_argop4_u.opread_plus;
                        (arg.rpa_stateid, arg.rpa_offset, arg.rpa_count)
                    }
                    _ => {
                        let arg = op.nfs_argop4_u.opseek;
                        (arg.sa_stateid, arg.sa_offset, 0)
                    }
                };
                let handle = regular_io_handle(current, export, false)?;
                let seek = op.argop == nfs_opnum4_NFS4_OP_SEEK;
                let limit = export.max_read_offset;
                if !seek {
                    count = count.min(export.max_read_size);
                    if limit != u64::MAX {
                        count = u64::from(count).min(limit.saturating_sub(offset)) as u32;
                    }
                }
                let opened_file;
                let file = if anonymous(id) {
                    if !read_bypass(id) {
                        export.check_grace(false)?;
                        if seek || count != 0 {
                            export.check_anonymous_io(handle, OPEN4_SHARE_ACCESS_READ)?;
                        }
                    }
                    opened_file = if seek {
                        export.open_pinned_data(handle, true, false)
                    } else {
                        export.open_anonymous_data(handle, false)
                    }
                    .map_err(status)?;
                    &opened_file
                } else if !seek
                    && let Some(reader) = inter_copy::reader(current, export, handle, id)
                {
                    reader?
                } else {
                    match current.io_data(export, client, handle, id, false) {
                        // VFS can inspect extents through either descriptor mode.
                        Err(nfsstat4_NFS4ERR_OPENMODE) if seek => {
                            current.io_data(export, client, handle, id, true)?
                        }
                        Err(nfsstat4_NFS4ERR_OPENMODE) => {
                            let state = current.io_file(export, client, handle, id)?;
                            if state.denies_read() {
                                return Err(nfsstat4_NFS4ERR_OPENMODE);
                            }
                            // A write-only OPEN holds no read reservation of its own.
                            if count != 0 {
                                export.check_anonymous_io(handle, OPEN4_SHARE_ACCESS_READ)?;
                            }
                            opened_file = export
                                .open_pinned_data(handle, true, false)
                                .map_err(status)?;
                            &opened_file
                        }
                        result => result?,
                    }
                };
                if !seek {
                    if count == 0 {
                        let eof = offset > limit;
                        if op.argop == nfs_opnum4_NFS4_OP_READ_PLUS {
                            read_plus_data(
                                out,
                                eof || offset >= file.metadata().map_err(status)?.len(),
                                offset,
                                &[],
                            );
                        } else {
                            out.word(u32::from(eof));
                            out.word(0);
                        }
                        return Ok(());
                    }
                    if offset
                        .checked_add(u64::from(count))
                        .is_none_or(|end| end > i64::MAX as u64)
                    {
                        return Err(nfsstat4_NFS4ERR_INVAL);
                    }
                }
                let size = file.metadata().map_err(status)?.len();
                match op.argop {
                    nfs_opnum4_NFS4_OP_SEEK => {
                        if offset >= size {
                            return Err(nfsstat4_NFS4ERR_NXIO);
                        }
                        let whence = match op.nfs_argop4_u.opseek.sa_what {
                            data_content4_NFS4_CONTENT_DATA => libc::SEEK_DATA,
                            data_content4_NFS4_CONTENT_HOLE => libc::SEEK_HOLE,
                            _ => return Err(nfsstat4_NFS4ERR_UNION_NOTSUPP),
                        };
                        let found = seek_extent(file, offset, size, whence)?;
                        out.word(u32::from(found.is_none_or(|found| found == size)));
                        // Like Ganesha VFS, retain the requested offset when no extent follows.
                        out.wide(found.unwrap_or(offset));
                    }
                    nfs_opnum4_NFS4_OP_READ_PLUS => {
                        read_plus(out, file, offset, size, count, read_budget)?;
                    }
                    _ => {
                        let length = (count as usize).min(read_budget);
                        out.read_data(file, offset, size, length).map_err(status)?;
                    }
                }
                if anonymous(id) && count != 0 {
                    export.remember_anonymous_data(handle);
                }
            }
            _ => return Err(nfsstat4_NFS4ERR_NOTSUPP),
        }
    }
    Ok(())
}

pub(crate) fn execute_copy<'a>(
    lock: &'a RwLock<Export>,
    guard: &mut Option<RwLockWriteGuard<'a, Export>>,
    copy: COPY4args,
    current: &mut Current,
    out: &mut Words,
    client: u64,
) -> Result<(), nfsstat4> {
    let export = guard.as_deref_mut().unwrap();
    // COPY has a separate dispatch path that can release the export lock.
    export.check_grace(false)?;
    if !export.copy_offload {
        return Err(nfsstat4_NFS4ERR_NOTSUPP);
    }
    require_data_write(export)?;
    if copy.ca_source_server_len != 0 {
        let copied = inter_copy::pull(lock, guard, copy, current, client)?;
        return sync_copy_response(guard.as_deref().unwrap(), out, copied);
    }
    let (source, _) = current.saved.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)?;
    let destination = current.handle()?;
    require_regular_file(export, destination)?;
    require_regular_file(export, source)?;
    if source == destination {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    export.delegation_conflict(source, client, false, &mut current.pending_recalls)?;
    export.delegation_conflict(destination, client, true, &mut current.pending_recalls)?;
    let reader = current.copy_file(export, client, source, copy.ca_src_stateid, false)?;
    let writer = current.copy_file(export, client, destination, copy.ca_dst_stateid, true)?;
    let mut range = copy_range(&reader, copy, export.max_write_offset)?;
    if let Some(limit) = export.short_copy_limit {
        range.count = range.count.min(limit);
    }
    if let Some((referring, channel)) = current
        .backchannel
        .as_ref()
        .filter(|_| copy.ca_synchronous == 0 && range.count != 0)
    {
        let worker = offload::WorkerSlot::acquire(export.max_copy_workers)?;
        let request = offload::CopyRequest {
            client,
            destination: export.wire_handle(destination).map_err(status)?,
            source_cache: anonymous(copy.ca_src_stateid)
                .then(|| export.file_cache(source))
                .transpose()
                .map_err(status)?,
            destination_cache: export.file_cache(destination).map_err(status)?,
            anonymous_destination: anonymous(copy.ca_dst_stateid),
            reader,
            writer,
            range,
            callback: channel.clone(),
            referring: *referring,
            verifier: export.write_verifier,
        };
        let (id, job) = Pending::new(request, worker)?;
        current.pending_offloads.push(job);
        let key = id.other.map(|byte| byte.to_ne_bytes()[0]);
        current.state = Some(key);
        out.word(1);
        encode_stateid(out, key, id.seqid);
        out.wide(0); // The worker has not started.
        out.word(stable_how4_UNSTABLE4);
        out.wide(0); // The completion callback carries the write verifier.
        out.word(1); // Consecutive.
        out.word(0); // Asynchronous.
        return Ok(());
    }

    let copied = if range.count == 0 {
        0
    } else {
        let worker = offload::WorkerSlot::acquire(export.max_copy_workers)?;
        let source_cache = anonymous(copy.ca_src_stateid)
            .then(|| export.file_cache(source))
            .transpose()
            .map_err(status)?;
        let destination_cache = anonymous(copy.ca_dst_stateid)
            .then(|| export.file_cache(destination))
            .transpose()
            .map_err(status)?;
        // Both files are pinned by owned descriptors. Let other compounds
        // proceed while this request waits for COPY to finish.
        drop(guard.take());
        let mut changed = false;
        let result = offload::copy_with_faults(
            crate::faults::COPY_SYNC_WORKER,
            &reader,
            &writer,
            range,
            |copied| {
                changed |= copied != 0;
                true
            },
        );
        drop(worker);
        let export = guard.insert(lock.write().unwrap());
        if changed {
            if let Some(cache) = source_cache {
                cache.remember_anonymous_data();
            }
            if let Some(cache) = destination_cache {
                cache.remember_anonymous_data();
            }
            export.refresh_attributes(destination);
        }
        result?
    };
    sync_copy_response(guard.as_deref().unwrap(), out, copied)
}
fn sync_copy_response(export: &Export, out: &mut Words, copied: u64) -> Result<(), nfsstat4> {
    out.word(0);
    out.wide(copied);
    out.word(stable_how4_FILE_SYNC4);
    out.0.extend(export.write_verifier);
    out.word(1);
    out.word(1);
    Ok(())
}

// SAFETY: The decoded op and its pointed-to arguments belong to a live XDR
// tree for the duration of this call. Each arm reads only its tagged union.
#[allow(non_upper_case_globals)]
pub unsafe fn execute(
    op: &nfs_argop4,
    export: &mut Export,
    current: &mut Current,
    out: &mut Words,
    read_budget: usize,
    client: u64,
) -> Result<(), nfsstat4> {
    if needs_normal_io(op.argop) {
        export.check_grace(false)?;
    }
    if export.has_delegations() {
        let write = match op.argop {
            nfs_opnum4_NFS4_OP_VERIFY
            | nfs_opnum4_NFS4_OP_NVERIFY
            | nfs_opnum4_NFS4_OP_READ
            | nfs_opnum4_NFS4_OP_READ_PLUS
            | nfs_opnum4_NFS4_OP_SEEK => Some(false),
            nfs_opnum4_NFS4_OP_WRITE => Some(true),
            _ => None,
        };
        if let Some(write) = write {
            export.delegation_conflict(
                current.handle()?,
                client,
                write,
                &mut current.pending_recalls,
            )?;
        }
    }
    // SAFETY: The discriminant and XDR argument ownership are guaranteed by the caller.
    unsafe {
        match op.argop {
            nfs_opnum4_NFS4_OP_GETATTR => {
                let handle = current.handle()?;
                let requested = op.nfs_argop4_u.opgetattr.attr_request;
                check_readable_attrs(requested, current.minor)?;
                let delegated = if requested.map != [0; 3] {
                    export.delegated_attrs(
                        handle,
                        client,
                        &mut current.pending_getattr,
                        &mut current.pending_recalls,
                    )?
                } else {
                    None
                };
                current.getattr(export, handle, requested, delegated, out)?;
            }
            nfs_opnum4_NFS4_OP_PUTFH => {
                current.set_handle(export.resolve_handle(putfh(op)?).map_err(status)?);
            }
            nfs_opnum4_NFS4_OP_LOOKUP => {
                let name = filename(
                    op.nfs_argop4_u.oplookup.objname,
                    op,
                    export.enforce_utf8_validation,
                )?;
                current.set_handle(export.lookup(current.handle()?, name).map_err(status)?);
            }
            nfs_opnum4_NFS4_OP_LOOKUPP => {
                let handle = current.handle()?;
                current.set_handle(export.directory_parent(handle).map_err(status)?);
            }
            nfs_opnum4_NFS4_OP_VERIFY | nfs_opnum4_NFS4_OP_NVERIFY => {
                let verify = if op.argop == nfs_opnum4_NFS4_OP_VERIFY {
                    op.nfs_argop4_u.opverify.obj_attributes
                } else {
                    op.nfs_argop4_u.opnverify.obj_attributes
                };
                let handle = current.handle()?;
                check_readable_attrs(verify.attrmask, current.minor)?;
                if requests(verify.attrmask, FATTR4_RDATTR_ERROR) {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let (file, metadata) = export.attributes(handle).map_err(status)?;
                let filesystem = filesystem_attrs(file, verify.attrmask)?;
                let location = if export.referrals
                    && referral::is_marker(&metadata)
                    && asks_referral_location(verify.attrmask)
                {
                    export.referral_location(file)
                } else {
                    None
                };
                if !export.posix_acl && requests(verify.attrmask, FATTR4_ACL) {
                    return Err(nfsstat4_NFS4ERR_ATTRNOTSUPP);
                }
                let acl =
                    posix_acl::read_requested(file, &metadata, verify.attrmask, export.posix_acl)
                        .map_err(status)?;
                let (bitmap, values) = attribute_values(
                    &metadata,
                    &export.wire_handle(handle).map_err(status)?,
                    verify.attrmask,
                    filesystem.as_ref(),
                    AttributeFeatures {
                        acl: acl.as_deref(),
                        ..current.object_features(export, file, &metadata, verify.attrmask, handle)
                    },
                    location.as_ref(),
                );
                if bitmap.map != verify.attrmask.map {
                    return Err(nfsstat4_NFS4ERR_ATTRNOTSUPP);
                }
                let same = values.0 == attribute_payload(&verify);
                if same && op.argop == nfs_opnum4_NFS4_OP_NVERIFY {
                    return Err(nfsstat4_NFS4ERR_SAME);
                }
                if !same && op.argop == nfs_opnum4_NFS4_OP_VERIFY {
                    return Err(nfsstat4_NFS4ERR_NOT_SAME);
                }
            }
            nfs_opnum4_NFS4_OP_ACCESS => {
                let (file, metadata) = export.attributes(current.handle()?).map_err(status)?;
                let asked = op.nfs_argop4_u.opaccess.access;
                const FILE_ACCESS: u32 = ACCESS4_READ
                    | ACCESS4_LOOKUP
                    | ACCESS4_MODIFY
                    | ACCESS4_EXTEND
                    | ACCESS4_DELETE
                    | ACCESS4_EXECUTE;
                const XATTR_ACCESS: u32 = ACCESS4_XAREAD | ACCESS4_XAWRITE | ACCESS4_XALIST;
                let valid = if current.minor >= 2 {
                    FILE_ACCESS | XATTR_ACCESS
                } else {
                    FILE_ACCESS
                };
                if asked & !valid != 0 {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let mut reading = ACCESS4_READ;
                let mut writing = ACCESS4_MODIFY | ACCESS4_EXTEND;
                let executing = if metadata.is_dir() {
                    writing |= ACCESS4_DELETE;
                    ACCESS4_LOOKUP
                } else {
                    ACCESS4_EXECUTE
                };
                // These bits report permission to attempt an xattr operation.
                // The operation itself checks whether the backing object supports xattrs.
                if current.minor >= 2 {
                    reading |= ACCESS4_XAREAD | ACCESS4_XALIST;
                    writing |= ACCESS4_XAWRITE;
                }
                let supported = asked & (reading | writing | executing);
                let mut access = 0;
                for (bits, mode) in [
                    (reading, libc::R_OK),
                    (executing, libc::X_OK),
                    // ACCESS is advisory. Namespace mutations still require search permission.
                    (writing, libc::W_OK),
                ] {
                    if supported & bits != 0
                        && (mode & libc::W_OK == 0 || (export.writable && !export.metadata_only))
                        && allows_access(file, mode).map_err(status)?
                    {
                        access |= supported & bits;
                    }
                }
                out.word(supported);
                out.word(access);
            }
            nfs_opnum4_NFS4_OP_READDIR => {
                readdir(
                    export,
                    current.handle()?,
                    op.nfs_argop4_u.opreaddir,
                    out,
                    read_budget,
                    current.attribute_features(export),
                )?;
            }
            nfs_opnum4_NFS4_OP_OPEN => {
                let open = op.nfs_argop4_u.opopen;
                let access = open.share_access & OPEN4_SHARE_ACCESS_BOTH;
                if open.openhow.opentype != opentype4_OPEN4_NOCREATE {
                    require_writable(export)?;
                }
                if access & OPEN4_SHARE_ACCESS_WRITE != 0 {
                    require_data_write(export)?;
                }
                let wants_timestamps =
                    open.share_access & OPEN4_SHARE_ACCESS_WANT_DELEG_TIMESTAMPS != 0;
                let mut valid_access = OPEN4_SHARE_ACCESS_BOTH;
                if current.minor >= 1 {
                    valid_access |= OPEN4_SHARE_ACCESS_WANT_DELEG_MASK
                        | OPEN4_SHARE_ACCESS_WANT_SIGNAL_DELEG_WHEN_RESRC_AVAIL
                        | OPEN4_SHARE_ACCESS_WANT_PUSH_DELEG_WHEN_UNCONTENDED;
                }
                if current.minor >= 2 {
                    valid_access |= OPEN4_SHARE_ACCESS_WANT_DELEG_TIMESTAMPS;
                }
                if access == 0
                    || open.share_access & !valid_access != 0
                    || open.share_deny & !OPEN4_SHARE_DENY_BOTH != 0
                {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let claim = open.claim.claim;
                let reclaim = claim == open_claim_type4_CLAIM_PREVIOUS;
                match claim {
                    open_claim_type4_CLAIM_NULL | open_claim_type4_CLAIM_PREVIOUS => {
                        if current.minor == 0 {
                            export.check_grace(reclaim)?;
                        } else {
                            export.check_locking(client, reclaim)?;
                        }
                    }
                    open_claim_type4_CLAIM_FH if current.minor != 0 => {
                        export.check_grace(false)?;
                    }
                    open_claim_type4_CLAIM_DELEGATE_CUR => {}
                    open_claim_type4_CLAIM_DELEG_CUR_FH if current.minor != 0 => {}
                    open_claim_type4_CLAIM_FH
                    | open_claim_type4_CLAIM_DELEG_CUR_FH
                    | open_claim_type4_CLAIM_DELEGATE_PREV
                    | open_claim_type4_CLAIM_DELEG_PREV_FH => {
                        return Err(nfsstat4_NFS4ERR_NOTSUPP);
                    }
                    _ => return Err(nfsstat4_NFS4ERR_INVAL),
                }
                if open.openhow.opentype == opentype4_OPEN4_CREATE
                    && claim != open_claim_type4_CLAIM_NULL
                {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let share = Share {
                    access,
                    deny: open.share_deny,
                };
                let owner = open.owner.owner;
                if owner.owner_len > NFS4_OPAQUE_LIMIT {
                    return Err(nfsstat4_NFS4ERR_BADOWNER);
                }
                let owner = if owner.owner_len == 0 {
                    &[]
                } else {
                    std::slice::from_raw_parts(owner.owner_val.cast(), owner.owner_len as usize)
                };
                let handle = current.handle()?;
                let metadata = export
                    .file(handle)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                export.ensure_open_capacity().map_err(status)?;
                let read = access & OPEN4_SHARE_ACCESS_READ != 0;
                let write = access & OPEN4_SHARE_ACCESS_WRITE != 0;
                let mut applied = [0; 3];
                let mut reclaim_history = None;
                let mut reclaimed_delegation = None;
                let (target, file) = match (open.openhow.opentype, claim) {
                    (
                        opentype4_OPEN4_NOCREATE,
                        open_claim_type4_CLAIM_FH
                        | open_claim_type4_CLAIM_PREVIOUS
                        | open_claim_type4_CLAIM_DELEG_CUR_FH,
                    ) => {
                        if claim == open_claim_type4_CLAIM_DELEG_CUR_FH {
                            let (key, seq) =
                                current.state_key(open.claim.open_claim4_u.oc_delegate_stateid)?;
                            if export
                                .delegation_file(handle, client, key, seq, write)?
                                .is_none()
                            {
                                return Err(nfsstat4_NFS4ERR_BAD_STATEID);
                            }
                        }
                        export.delegation_conflict(
                            handle,
                            client,
                            write || share.deny != 0,
                            &mut current.pending_recalls,
                        )?;
                        let file = open_regular(export, handle, read, write)?;
                        if reclaim {
                            let mode = open.claim.open_claim4_u.delegate_type;
                            if mode != open_delegation_type4_OPEN_DELEGATE_NONE {
                                let (delegated_write, timestamps) = match mode {
                                    open_delegation_type4_OPEN_DELEGATE_READ => (false, false),
                                    open_delegation_type4_OPEN_DELEGATE_WRITE => (true, false),
                                    open_delegation_type4_OPEN_DELEGATE_READ_ATTRS_DELEG
                                        if current.minor >= 2 =>
                                    {
                                        (false, true)
                                    }
                                    open_delegation_type4_OPEN_DELEGATE_WRITE_ATTRS_DELEG
                                        if current.minor >= 2 =>
                                    {
                                        (true, true)
                                    }
                                    _ => return Err(nfsstat4_NFS4ERR_RECLAIM_BAD),
                                };
                                if delegated_write != write || !read {
                                    return Err(nfsstat4_NFS4ERR_RECLAIM_BAD);
                                }
                                let previous = export
                                    .previous_delegation(
                                        client,
                                        handle,
                                        delegated_write,
                                        timestamps,
                                    )
                                    .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
                                current
                                    .recall_callback()
                                    .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?
                                    .check_reclaim()?;
                                reclaimed_delegation =
                                    Some((previous, delegated_write, timestamps));
                            }
                            match export.reclaim_share(client, handle, owner, share) {
                                Ok(history) => reclaim_history = Some(history),
                                Err(error)
                                    if error == nfsstat4_NFS4ERR_RECLAIM_BAD
                                        && (reclaimed_delegation.is_some() && share.deny == 0) => {}
                                Err(error) => return Err(error),
                            }
                        }
                        (handle, file)
                    }
                    (
                        opentype4_OPEN4_NOCREATE,
                        open_claim_type4_CLAIM_NULL | open_claim_type4_CLAIM_DELEGATE_CUR,
                    ) => {
                        let (file, delegation) =
                            if open.claim.claim == open_claim_type4_CLAIM_DELEGATE_CUR {
                                let claim = open.claim.open_claim4_u.delegate_cur_info;
                                (claim.file, Some(claim.delegate_stateid))
                            } else {
                                (open.claim.open_claim4_u.file, None)
                            };
                        let name = filename(file, op, export.enforce_utf8_validation)?;
                        let target = export.lookup(handle, name).map_err(status)?;
                        if let Some(stateid) = delegation {
                            let (key, seq) = current.state_key(stateid)?;
                            if export
                                .delegation_file(target, client, key, seq, write)?
                                .is_none()
                            {
                                return Err(nfsstat4_NFS4ERR_BAD_STATEID);
                            }
                        }
                        export.delegation_conflict(
                            target,
                            client,
                            write || share.deny != 0,
                            &mut current.pending_recalls,
                        )?;
                        (target, open_regular(export, target, read, write)?)
                    }
                    (opentype4_OPEN4_CREATE, open_claim_type4_CLAIM_NULL) => {
                        let how = open.openhow.openflag4_u.how;
                        let name = filename(
                            open.claim.open_claim4_u.file,
                            op,
                            export.enforce_utf8_validation,
                        )?;
                        let features = current.attribute_features(export);
                        let (attrs, verifier) = match how.mode {
                            createmode4_UNCHECKED4 | createmode4_GUARDED4 => (
                                SetAttrs::decode(
                                    how.createhow4_u.createattrs,
                                    settable_attrs(SETATTR_ATTRS, export.posix_acl),
                                    features,
                                )?,
                                None,
                            ),
                            createmode4_EXCLUSIVE4 => {
                                (SetAttrs::default(), Some(how.createhow4_u.createverf))
                            }
                            createmode4_EXCLUSIVE4_1 => {
                                let create = how.createhow4_u.ch_createboth;
                                let attrs = SetAttrs::decode(
                                    create.cva_attrs,
                                    settable_attrs(EXCLUSIVE_CREATE_ATTRS, export.posix_acl),
                                    features,
                                )
                                .map_err(|error| {
                                    if error == nfsstat4_NFS4ERR_ATTRNOTSUPP {
                                        nfsstat4_NFS4ERR_INVAL
                                    } else {
                                        error
                                    }
                                })?;
                                (attrs, Some(create.cva_verf))
                            }
                            _ => return Err(nfsstat4_NFS4ERR_INVAL),
                        };
                        if attrs.size.is_some() {
                            require_data_write(export)?;
                        }
                        current.recall_named(export, handle, name, false)?;
                        if let Some(verifier) = verifier {
                            let (target, file, bitmap) = export
                                .create_exclusive(
                                    handle,
                                    name,
                                    attrs.creation(0o600, export.umask),
                                    verifier.map(|byte| byte.to_ne_bytes()[0]),
                                    attrs.bitmap,
                                    &mut current.create_sync,
                                )
                                .map_err(status)?;
                            applied = bitmap;
                            let file = match file {
                                Some(file) => file,
                                None => open_regular(export, target, read, write)?,
                            };
                            (target, file)
                        } else {
                            match export.create_file(
                                handle,
                                name,
                                attrs.creation(0o600, export.umask),
                            ) {
                                Ok(created) => {
                                    applied = attrs.bitmap;
                                    created
                                }
                                Err(error)
                                    if error.raw_os_error() == Some(libc::EEXIST)
                                        && how.mode == createmode4_UNCHECKED4 =>
                                {
                                    let target = export.lookup(handle, name).map_err(status)?;
                                    let truncate = attrs.size == Some(0);
                                    if truncate {
                                        export
                                            .recall_layouts(target, &mut current.pending_recalls)?;
                                        export.check_share(
                                            target,
                                            Share {
                                                access: access | 2,
                                                ..share
                                            },
                                        )?;
                                    }
                                    let file =
                                        open_regular(export, target, read, write || truncate)?;
                                    if truncate {
                                        file.set_len(0).map_err(status)?;
                                        applied = mask([FATTR4_SIZE].into_iter());
                                    }
                                    (target, file)
                                }
                                Err(error) => return Err(status(error)),
                            }
                        }
                    }
                    _ => return Err(nfsstat4_NFS4ERR_INVAL),
                };
                if !reclaim {
                    export.check_share(target, share)?;
                }
                let identity = match current.group_owner {
                    Some(group) => OpenOwner::Group { group },
                    None => OpenOwner::Wire(owner.into()),
                };
                let (key, mut sequence) =
                    export.register_open(client, identity, target, share, file, reclaim_history)?;
                let mut flags = OPEN4_RESULT_LOCKTYPE_POSIX;
                if current.minor == 0 && !export.legacy_open_confirmed(client, owner) {
                    if reclaim {
                        // Reclaim establishes state without requiring OPEN_CONFIRM.
                        sequence = export.confirm_legacy_open(client, target, key, sequence)?;
                    } else {
                        flags |= OPEN4_RESULT_CONFIRM;
                    }
                }
                current.handle = Some(target);
                current.state = Some(key);
                encode_stateid(out, key, sequence);
                change_info(out, &metadata, export, handle)?;
                out.word(flags);
                out.bitmap(applied);
                let want = if current.minor == 0 && flags & OPEN4_RESULT_CONFIRM == 0 {
                    OPEN4_SHARE_ACCESS_WANT_ANY_DELEG
                } else {
                    open.share_access & OPEN4_SHARE_ACCESS_WANT_DELEG_MASK
                };
                let grant_write = reclaimed_delegation.is_some_and(|(_, write, _)| write)
                    || (!reclaim
                        && write
                        && matches!(
                            want,
                            OPEN4_SHARE_ACCESS_WANT_WRITE_DELEG | OPEN4_SHARE_ACCESS_WANT_ANY_DELEG
                        ));
                let grant_read = reclaimed_delegation.is_some_and(|(_, write, _)| !write)
                    || (!reclaim
                        && !write
                        && matches!(
                            want,
                            OPEN4_SHARE_ACCESS_WANT_READ_DELEG | OPEN4_SHARE_ACCESS_WANT_ANY_DELEG
                        ));
                let timestamps = reclaimed_delegation
                    .map_or(wants_timestamps && export.writable, |(_, _, times)| times);
                let delegated = if (share.deny == 0 || reclaim) && (grant_write || grant_read) {
                    current.recall_callback().and_then(|callback| {
                        export.grant_delegation(
                            target,
                            client,
                            key,
                            grant_write,
                            timestamps,
                            callback,
                        )
                    })
                } else {
                    None
                };
                if let Some(delegation) = delegated {
                    if let Some((previous, _, _)) = reclaimed_delegation {
                        export.take_previous_delegation(previous);
                    }
                    out.word(match (grant_write, timestamps) {
                        (false, false) => open_delegation_type4_OPEN_DELEGATE_READ,
                        (true, false) => open_delegation_type4_OPEN_DELEGATE_WRITE,
                        (false, true) => open_delegation_type4_OPEN_DELEGATE_READ_ATTRS_DELEG,
                        (true, true) => open_delegation_type4_OPEN_DELEGATE_WRITE_ATTRS_DELEG,
                    });
                    encode_stateid(out, delegation, 1);
                    out.word(0); // No immediate recall.
                    if grant_write {
                        out.word(limit_by4_NFS_LIMIT_SIZE);
                        out.wide(i64::MAX as u64);
                    }
                    out.word(ACE4_ACCESS_ALLOWED_ACE_TYPE);
                    out.word(0);
                    out.word(
                        ACE4_READ_DATA
                            | if grant_write {
                                ACE4_WRITE_DATA | ACE4_APPEND_DATA
                            } else {
                                0
                            },
                    );
                    out.opaque(b"OWNER@");
                } else if current.minor != 0 && want != 0 {
                    let reason = if want & OPEN4_SHARE_ACCESS_WANT_NO_DELEG != 0 {
                        why_no_delegation4_WND4_NOT_WANTED
                    } else if !export.delegation_policy.allows(write)
                        || !(grant_read || grant_write)
                    {
                        why_no_delegation4_WND4_NOT_SUPP_FTYPE
                    } else if !current
                        .recall_callback()
                        .is_some_and(|callback| callback.usable())
                    {
                        why_no_delegation4_WND4_RESOURCE
                    } else {
                        why_no_delegation4_WND4_CONTENTION
                    };
                    out.word(open_delegation_type4_OPEN_DELEGATE_NONE_EXT);
                    out.word(reason);
                    if matches!(
                        reason,
                        why_no_delegation4_WND4_CONTENTION | why_no_delegation4_WND4_RESOURCE
                    ) {
                        out.word(0); // No asynchronous delegation notification.
                    }
                } else {
                    out.word(open_delegation_type4_OPEN_DELEGATE_NONE);
                }
            }
            nfs_opnum4_NFS4_OP_OPEN_CONFIRM if current.minor == 0 => {
                let handle = state_operation_handle(current, export, op.argop)?;
                let args = op.nfs_argop4_u.opopen_confirm;
                let (key, sequence) = current.state_key(args.open_stateid)?;
                let sequence = export.confirm_legacy_open(client, handle, key, sequence)?;
                encode_stateid(out, key, sequence);
            }
            nfs_opnum4_NFS4_OP_RELEASE_LOCKOWNER if current.minor == 0 => {
                let owner = op.nfs_argop4_u.oprelease_lockowner.lock_owner;
                export.release_lock_owner(client, lock_owner(&owner)?)?;
            }
            nfs_opnum4_NFS4_OP_CLOSE => {
                let handle = state_operation_handle(current, export, op.argop)?;
                let state = op.nfs_argop4_u.opclose.open_stateid;
                let open = current.open_file_at(export, client, handle, state)?;
                let grouped = matches!(open.owner, OpenOwner::Group { .. });
                let (key, sequence) = current.state_key(state)?;
                export.close_state(handle, key)?;
                current.pending_group_recovery |= grouped;
                current.state = None;
                if current.minor == 0 {
                    encode_stateid(out, key, sequence.wrapping_add(1).max(1));
                } else {
                    encode_stateid(out, [0; 12], u32::MAX);
                }
            }
            nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE => {
                let handle = state_operation_handle(current, export, op.argop)?;
                let args = op.nfs_argop4_u.opopen_downgrade;
                current.open_file_at(export, client, handle, args.open_stateid)?;
                let (key, _) = current.state_key(args.open_stateid)?;
                if !(1..=3).contains(&args.share_access) || args.share_deny > 3 {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let sequence = export.downgrade(
                    key,
                    Share {
                        access: args.share_access,
                        deny: args.share_deny,
                    },
                )?;
                current.state = Some(key);
                encode_stateid(out, key, sequence);
            }
            nfs_opnum4_NFS4_OP_LOCK => {
                let args = op.nfs_argop4_u.oplock;
                let handle = lock_stateful_preflight(current, export, args.locktype)?;
                let reclaim = args.reclaim != 0;
                if current.minor == 0 {
                    export.check_grace(reclaim)?;
                } else {
                    export.check_locking(client, reclaim)?;
                }
                let range = lock_range(args.locktype, args.offset, args.length)?;
                let (open, owner) = if args.locker.new_lock_owner != 0 {
                    let args = args.locker.locker4_u.open_owner;
                    current.open_file(export, client, args.open_stateid)?;
                    (
                        current.state_key(args.open_stateid)?.0,
                        lock_owner(&args.lock_owner)?.to_vec(),
                    )
                } else {
                    let args = args.locker.locker4_u.lock_owner;
                    let (key, seq) = current.state_key(args.lock_stateid)?;
                    (
                        export.lock_open(client, handle, key, seq)?,
                        export.lock_owner(key).to_vec(),
                    )
                };
                let state = export
                    .state_file(client, handle, open)
                    .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
                if (range.write && state.write.is_none()) || (!range.write && state.read.is_none())
                {
                    return Err(nfsstat4_NFS4ERR_OPENMODE);
                }
                let blocking = export.blocking_locks
                    && matches!(
                        args.locktype,
                        nfs_lock_type4_READW_LT | nfs_lock_type4_WRITEW_LT
                    );
                if !blocking {
                    export.cancel_waiting_lock(open, &owner, range);
                }
                let result = if let Some(conflict) =
                    export.lock_acquisition_conflict(client, handle, open, &owner, range)
                {
                    Err(encode_lock_denied(out, conflict, read_budget + 8))
                } else {
                    match export.acquire_lock(client, handle, open, &owner, range, reclaim) {
                        Ok(lock) => Ok(lock),
                        Err(crate::export::AcquireLockError::Status(status)) => Err(status),
                        Err(crate::export::AcquireLockError::BackingConflict(range)) => {
                            let conflict = Conflict {
                                client: 0,
                                owner: b"",
                                range,
                            };
                            Err(encode_lock_denied(out, conflict, read_budget + 8))
                        }
                    }
                };
                if result == Err(nfsstat4_NFS4ERR_DENIED)
                    && blocking
                    && let Some((_, route)) = current.backchannel.as_ref()
                    && route.usable()
                {
                    export.wait_for_lock(client, handle, open, &owner, range, route.clone());
                }
                let (key, seq) = result?;
                current.state = Some(key);
                encode_stateid(out, key, seq);
            }
            nfs_opnum4_NFS4_OP_LOCKT => {
                let args = op.nfs_argop4_u.oplockt;
                let (handle, range) = lock_test_preflight(current, export, args)?;
                let owner = lock_owner(&args.owner)?;
                let metadata = export
                    .file(handle)
                    .and_then(File::metadata)
                    .map_err(status)?;
                if metadata.nlink() == 0 && !export.has_data_reference(handle) {
                    return Err(nfsstat4_NFS4ERR_STALE);
                }
                if let Some(conflict) = export
                    .test_lock(client, handle, owner, range)
                    .map_err(status)?
                {
                    return Err(encode_lock_denied(out, conflict, read_budget + 8));
                }
            }
            nfs_opnum4_NFS4_OP_LOCKU => {
                let args = op.nfs_argop4_u.oplocku;
                let handle = lock_stateful_preflight(current, export, args.locktype)?;
                let (key, seq) = current.state_key(args.lock_stateid)?;
                export.lock_open(client, handle, key, seq)?;
                let range = lock_range(args.locktype, args.offset, args.length)?;
                let seq = export.unlock(key, range)?;
                current.state = Some(key);
                encode_stateid(out, key, seq);
            }
            nfs_opnum4_NFS4_OP_GETDEVICEINFO => {
                let args = op.nfs_argop4_u.opgetdeviceinfo;
                let device = pnfs::DEVICE.get().ok_or(nfsstat4_NFS4ERR_INVAL)?;
                pnfs::check_type(args.gdia_layout_type)?;
                if device.id != args.gdia_device_id.map(|byte| byte.to_ne_bytes()[0]) {
                    return Err(nfsstat4_NFS4ERR_NOENT);
                }
                let mut address = Words::default();
                device.addresses(&mut address);
                if address.0.len() > args.gdia_maxcount as usize {
                    out.word(address.0.len() as u32);
                    return Err(nfsstat4_NFS4ERR_TOOSMALL);
                }
                out.0.extend(address.0);
            }
            nfs_opnum4_NFS4_OP_GETDEVICELIST => {
                current.handle()?;
                let device = pnfs::DEVICE.get().ok_or(nfsstat4_NFS4ERR_NOTSUPP)?;
                let args = op.nfs_argop4_u.opgetdevicelist;
                pnfs::check_type(args.gdla_layout_type)?;
                if args.gdla_cookie > 1
                    || (args.gdla_cookie == 1
                        && args.gdla_cookieverf.map(|byte| byte.to_ne_bytes()[0])
                            != device.verifier)
                {
                    return Err(nfsstat4_NFS4ERR_BAD_COOKIE);
                }
                if args.gdla_maxdevices == 0 && args.gdla_cookie == 0 {
                    return Err(nfsstat4_NFS4ERR_TOOSMALL);
                }
                out.wide(1);
                out.0.extend(device.verifier);
                out.word(u32::from(args.gdla_cookie == 0));
                if args.gdla_cookie == 0 {
                    out.0.extend(device.id);
                }
                out.word(1);
            }
            nfs_opnum4_NFS4_OP_LAYOUTGET => {
                let handle = current.handle()?;
                require_regular_file(export, handle)?;
                let device = pnfs::DEVICE
                    .get()
                    .ok_or(nfsstat4_NFS4ERR_LAYOUTUNAVAILABLE)?;
                let args = op.nfs_argop4_u.oplayoutget;
                pnfs::check_type(args.loga_layout_type)?;
                export.check_grace(false)?;
                if export.layouts.is_recalling(handle) {
                    return Err(nfsstat4_NFS4ERR_RECALLCONFLICT);
                }
                let write =
                    pnfs::check_mode(args.loga_iomode)?.ok_or(nfsstat4_NFS4ERR_BADIOMODE)?;
                if write {
                    require_writable(export)?;
                }
                if args.loga_minlength > args.loga_length {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let range = Range::new(args.loga_offset, args.loga_length, write)
                    .ok_or(nfsstat4_NFS4ERR_BAD_RANGE)?;
                let existing = export.layouts.get(client, handle);
                let (key, sequence) = if existing.is_some() {
                    current.layout_state_key(args.loga_stateid)?
                } else {
                    current.state_key(args.loga_stateid)?
                };
                if export.layouts.is_revoked(client, key) {
                    return Err(nfsstat4_NFS4ERR_ADMIN_REVOKED);
                }
                if let Some(existing) = existing {
                    if !export.allow_layout_io(client, handle, write) {
                        return Err(nfsstat4_NFS4ERR_OPENMODE);
                    }
                    // The implicit current stateid names the most recent layout state.
                    existing.check_state(
                        key,
                        if sequence == 0 {
                            existing.sequence
                        } else {
                            sequence
                        },
                    )?;
                } else {
                    current.io_data(export, client, handle, args.loga_stateid, write)?;
                }
                export.delegation_conflict(handle, client, write, &mut current.pending_recalls)?;
                let mut body = Words::default();
                device.layout(
                    &mut body,
                    &export.wire_handle(handle).map_err(status)?,
                    range,
                );
                // Return-on-close, stateid, and array length precede the segment.
                let needed = 24 + body.0.len();
                if needed > args.loga_maxcount as usize || needed > read_budget + 8 {
                    return Err(nfsstat4_NFS4ERR_TOOSMALL);
                }
                let new_key = export.next_layout_key(client, handle);
                let callback = current.recall_callback();
                let (key, sequence) = export
                    .layouts
                    .grant(client, handle, range, new_key, callback)?;
                current.state = Some(key);
                out.word(1);
                encode_stateid(out, key, sequence);
                out.word(1);
                out.0.extend(body.0);
            }
            nfs_opnum4_NFS4_OP_LAYOUTCOMMIT => {
                let handle = current.handle()?;
                require_regular_file(export, handle)?;
                let args = op.nfs_argop4_u.oplayoutcommit;
                pnfs::check_type(args.loca_layoutupdate.lou_type)?;
                if args.loca_layoutupdate.lou_body.lou_body_len != 0 {
                    return Err(nfsstat4_NFS4ERR_BADLAYOUT);
                }
                let range = Range::new(args.loca_offset, args.loca_length, true)
                    .ok_or(nfsstat4_NFS4ERR_BAD_RANGE)?;
                let (key, sequence) = if args.loca_reclaim != 0 {
                    current.state_key(args.loca_stateid)?
                } else {
                    current.layout_state_key(args.loca_stateid)?
                };
                if export.layouts.is_revoked(client, key) {
                    return Err(nfsstat4_NFS4ERR_ADMIN_REVOKED);
                }
                if args.loca_reclaim != 0 {
                    export.reclaim_layout_commit(client, handle, (key, sequence), range)?;
                } else {
                    let layout = export
                        .layouts
                        .get(client, handle)
                        .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
                    layout.check_return_state(
                        key,
                        if sequence == 0 {
                            layout.sequence
                        } else {
                            sequence
                        },
                    )?;
                    if !layout.covers(range) {
                        return Err(nfsstat4_NFS4ERR_BADLAYOUT);
                    }
                }
                // The validated layout retains access to the inode after a local unlink.
                let file = export
                    .open_pinned_data(handle, false, true)
                    .map_err(status)?;
                let metadata = file.metadata().map_err(status)?;
                let size = metadata.len();
                let new_size = if args.loca_last_write_offset.no_newoffset != 0 {
                    let last = args.loca_last_write_offset.newoffset4_u.no_offset;
                    if last < range.first || last > range.last {
                        return Err(nfsstat4_NFS4ERR_BADLAYOUT);
                    }
                    let end = last
                        .checked_add(1)
                        .filter(|&size| size <= i64::MAX as u64)
                        .ok_or(nfsstat4_NFS4ERR_FBIG)?;
                    (end > size).then_some(end)
                } else {
                    None
                };
                let time = if args.loca_time_modify.nt_timechanged != 0 {
                    let time = args.loca_time_modify.newtime4_u.nt_time;
                    if time.nseconds >= 1_000_000_000 {
                        return Err(nfsstat4_NFS4ERR_INVAL);
                    }
                    ((time.seconds, i64::from(time.nseconds))
                        > (metadata.mtime(), metadata.mtime_nsec()))
                        .then_some(libc::timespec {
                            tv_sec: time.seconds,
                            tv_nsec: time.nseconds.into(),
                        })
                } else {
                    None
                };
                if let Some(new_size) = new_size {
                    file.set_len(new_size).map_err(status)?;
                }
                if let Some(time) = time {
                    export
                        .set_times(
                            handle,
                            [
                                libc::timespec {
                                    tv_sec: 0,
                                    tv_nsec: libc::UTIME_OMIT,
                                },
                                time,
                            ],
                        )
                        .map_err(status)?;
                }
                if new_size.is_some() || time.is_some() {
                    export.refresh_attributes(handle);
                }
                file.sync_all().map_err(status)?;
                out.word(u32::from(new_size.is_some()));
                if let Some(size) = new_size {
                    out.wide(size);
                }
            }
            nfs_opnum4_NFS4_OP_LAYOUTRETURN => {
                let args = op.nfs_argop4_u.oplayoutreturn;
                let layouts_enabled = pnfs::DEVICE.get().is_some();
                let state = match args.lora_layoutreturn.lr_returntype {
                    layoutreturn_type4_LAYOUTRETURN4_FILE => {
                        let handle = current.handle()?;
                        require_regular_file(export, handle)?;
                        if !layouts_enabled && args.lora_reclaim == 0 {
                            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
                        }
                        pnfs::check_type(args.lora_layout_type)?;
                        let mode = pnfs::check_mode(args.lora_iomode)?;
                        let file = args.lora_layoutreturn.layoutreturn4_u.lr_layout;
                        if file.lrf_body.lrf_body_len != 0 {
                            return Err(nfsstat4_NFS4ERR_BADLAYOUT);
                        }
                        let range =
                            Range::new(file.lrf_offset, file.lrf_length, mode.unwrap_or(false))
                                .ok_or(nfsstat4_NFS4ERR_BAD_RANGE)?;
                        let (key, seq) = if args.lora_reclaim != 0 {
                            current.state_key(file.lrf_stateid)?
                        } else {
                            current.layout_state_key(file.lrf_stateid)?
                        };
                        if export.layouts.is_revoked(client, key) {
                            return Err(nfsstat4_NFS4ERR_ADMIN_REVOKED);
                        }
                        if args.lora_reclaim != 0 {
                            export.reclaim_layout_return(
                                client,
                                handle,
                                (key, seq),
                                range,
                                mode,
                            )?;
                            None
                        } else {
                            let seq = if seq == 0 {
                                export
                                    .layouts
                                    .get(client, handle)
                                    .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?
                                    .sequence
                            } else {
                                seq
                            };
                            export
                                .layouts
                                .return_file(client, handle, (key, seq), range, mode)?
                        }
                    }
                    layoutreturn_type4_LAYOUTRETURN4_FSID
                    | layoutreturn_type4_LAYOUTRETURN4_ALL => {
                        let filesystem = (args.lora_layoutreturn.lr_returntype
                            == layoutreturn_type4_LAYOUTRETURN4_FSID)
                            .then(|| current.handle())
                            .transpose()?;
                        // Ganesha's VFS accepts bulk returns when it has no layouts to release.
                        if layouts_enabled {
                            pnfs::check_type(args.lora_layout_type)?;
                            let mode = pnfs::check_mode(args.lora_iomode)?;
                            if args.lora_reclaim != 0 {
                                return Err(nfsstat4_NFS4ERR_INVAL);
                            }
                            export
                                .return_layouts(client, mode, filesystem)
                                .map_err(status)?;
                        }
                        None
                    }
                    _ => return Err(nfsstat4_NFS4ERR_INVAL),
                };
                out.word(u32::from(state.is_some()));
                current.state = state.map(|(key, _)| key);
                if let Some((key, sequence)) = state {
                    encode_stateid(out, key, sequence);
                }
            }
            nfs_opnum4_NFS4_OP_LAYOUTERROR | nfs_opnum4_NFS4_OP_LAYOUTSTATS => {
                let handle = current.handle()?;
                require_regular_file(export, handle)?;
                if pnfs::DEVICE.get().is_some() {
                    let (id, offset, length) = if op.argop == nfs_opnum4_NFS4_OP_LAYOUTERROR {
                        let report = op.nfs_argop4_u.oplayouterror;
                        (report.lea_stateid, report.lea_offset, report.lea_length)
                    } else {
                        let report = op.nfs_argop4_u.oplayoutstats;
                        pnfs::check_type(report.lsa_layoutupdate.lou_type)?;
                        (report.lsa_stateid, report.lsa_offset, report.lsa_length)
                    };
                    let (key, sequence) = current.layout_state_key(id)?;
                    if export.layouts.is_revoked(client, key) {
                        return Err(nfsstat4_NFS4ERR_ADMIN_REVOKED);
                    }
                    let layout = export
                        .layouts
                        .get(client, handle)
                        .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
                    layout.check_state(
                        key,
                        if sequence == 0 {
                            layout.sequence
                        } else {
                            sequence
                        },
                    )?;
                    let range =
                        Range::new(offset, length, false).ok_or(nfsstat4_NFS4ERR_BAD_RANGE)?;
                    if !layout.covers(range) {
                        return Err(nfsstat4_NFS4ERR_NOMATCHING_LAYOUT);
                    }
                }
            }
            nfs_opnum4_NFS4_OP_DELEGRETURN => {
                let handle = state_operation_handle(current, export, op.argop)?;
                let id = op.nfs_argop4_u.opdelegreturn.deleg_stateid;
                let (key, sequence) = current.state_key(id)?;
                if current.minor == 0 && sequence == 0 {
                    return Err(nfsstat4_NFS4ERR_BAD_STATEID);
                }
                match export.return_delegation(handle, client, key, sequence) {
                    Err(nfsstat4_NFS4ERR_DELEG_REVOKED) if current.minor == 0 => {
                        return Err(nfsstat4_NFS4ERR_ADMIN_REVOKED);
                    }
                    result => result?,
                }
            }
            nfs_opnum4_NFS4_OP_FREE_STATEID => {
                let id = op.nfs_argop4_u.opfree_stateid.fsa_stateid;
                let (key, seq) = current.state_key(id)?;
                // Resolving the compound's current stateid lowers its sequence to zero.
                let explicit_sequence = (seq == id.seqid).then_some(seq);
                export.free_stateid(client, key, explicit_sequence)?;
            }
            nfs_opnum4_NFS4_OP_WRITE => {
                let handle = regular_io_handle(current, export, true)?;
                let write = op.nfs_argop4_u.opwrite;
                if write.stable > stable_how4_FILE_SYNC4 {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let anonymous_file;
                let file = if anonymous(write.stateid) {
                    if write.data.data_len != 0 {
                        export.check_anonymous_io(handle, OPEN4_SHARE_ACCESS_WRITE)?;
                    }
                    anonymous_file = export.open_anonymous_data(handle, true).map_err(status)?;
                    &anonymous_file
                } else {
                    current.io_data(export, client, handle, write.stateid, true)?
                };
                check_write_offset(
                    export.max_write_offset,
                    write.offset,
                    u64::from(write.data.data_len),
                )?;
                let length = write.data.data_len.min(crate::session::MAX_IO) as usize;
                let written = if length == 0 {
                    0
                } else {
                    if write
                        .offset
                        .checked_add(length as u64)
                        .is_none_or(|end| end > i64::MAX as u64)
                    {
                        return Err(nfsstat4_NFS4ERR_FBIG);
                    }
                    let data = std::slice::from_raw_parts(write.data.data_val.cast(), length);
                    file.write_at(data, write.offset).map_err(status)?
                };
                let committed = if length == 0 {
                    stable_how4_FILE_SYNC4
                } else if export.force_sync_writes || write.stable != stable_how4_UNSTABLE4 {
                    file.sync_all().map_err(status)?;
                    stable_how4_FILE_SYNC4
                } else {
                    stable_how4_UNSTABLE4
                };
                if written != 0 {
                    if anonymous(write.stateid) {
                        export.remember_anonymous_data(handle);
                    }
                    export.refresh_attributes(handle);
                }
                out.word(written as u32);
                out.word(committed);
                out.0.extend(export.write_verifier);
            }
            nfs_opnum4_NFS4_OP_OFFLOAD_CANCEL => {
                let file = export.wire_handle(current.handle()?).map_err(status)?;
                let id = current.offload_stateid(op.nfs_argop4_u.opoffload_cancel.oca_stateid)?;
                if !inter_copy::cancel(client, current.handle()?, id) {
                    offload::cancel(client, &file, id)?;
                }
            }
            nfs_opnum4_NFS4_OP_SETXATTR | nfs_opnum4_NFS4_OP_REMOVEXATTR => {
                require_writable(export)?;
                let (handle, before, path) = xattr_target(export, current)?;
                let (name, update) = if op.argop == nfs_opnum4_NFS4_OP_SETXATTR {
                    let args = op.nfs_argop4_u.opsetxattr;
                    let flags = match args.sxa_option {
                        setxattr_option4_SETXATTR4_EITHER => 0,
                        setxattr_option4_SETXATTR4_CREATE => libc::XATTR_CREATE,
                        setxattr_option4_SETXATTR4_REPLACE => libc::XATTR_REPLACE,
                        _ => return Err(nfsstat4_NFS4ERR_INVAL),
                    };
                    let name = xattr_name(text(args.sxa_key, op))?;
                    let value = text(args.sxa_value, op);
                    if value.len() > XATTR_MAX_SIZE {
                        return Err(nfsstat4_NFS4ERR_XATTR2BIG);
                    }
                    (name, Some((value, flags)))
                } else {
                    let name = xattr_name(text(op.nfs_argop4_u.opremovexattr.rxa_name, op))?;
                    (name, None)
                };
                export.delegation_conflict(handle, client, true, &mut current.pending_recalls)?;
                let path = path.ok_or(nfsstat4_NFS4ERR_PERM)?;
                let result = match update {
                    Some((value, flags)) => libc::setxattr(
                        path.as_ptr(),
                        name.as_ptr(),
                        value.as_ptr().cast(),
                        value.len(),
                        flags,
                    ),
                    None => libc::removexattr(path.as_ptr(), name.as_ptr()),
                };
                xattr_size(result as isize)?;
                export.refresh_attributes(handle);
                change_info(out, &before, export, handle)?;
            }
            nfs_opnum4_NFS4_OP_ALLOCATE | nfs_opnum4_NFS4_OP_DEALLOCATE => {
                let handle = current.handle()?;
                require_regular_file(export, handle)?;
                require_data_write(export)?;
                export.delegation_conflict(handle, client, true, &mut current.pending_recalls)?;
                let (id, offset, length, mode) = if op.argop == nfs_opnum4_NFS4_OP_ALLOCATE {
                    let arg = op.nfs_argop4_u.opallocate;
                    (arg.aa_stateid, arg.aa_offset, arg.aa_length, 0)
                } else {
                    let arg = op.nfs_argop4_u.opdeallocate;
                    (
                        arg.da_stateid,
                        arg.da_offset,
                        arg.da_length,
                        libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    )
                };
                let anonymous_file;
                let file = if anonymous(id) {
                    if length != 0 {
                        export.check_share(
                            handle,
                            Share {
                                access: OPEN4_SHARE_ACCESS_WRITE,
                                deny: 0,
                            },
                        )?;
                    }
                    anonymous_file = export.open_anonymous_data(handle, true).map_err(status)?;
                    &anonymous_file
                } else {
                    current.io_data(export, client, handle, id, true)?
                };
                check_write_offset(export.max_write_offset, offset, length)?;
                if length == 0 {
                    return Ok(());
                }
                if offset
                    .checked_add(length)
                    .is_none_or(|end| end > i64::MAX as u64)
                {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                // SAFETY: The writable descriptor is live and the range fits in off_t.
                let result = libc::fallocate(file.as_raw_fd(), mode, offset as _, length as _);
                if result == -1 {
                    return Err(status(io::Error::last_os_error()));
                }
                if anonymous(id) {
                    export.remember_anonymous_data(handle);
                }
                export.refresh_attributes(handle);
            }
            nfs_opnum4_NFS4_OP_COMMIT => {
                let handle = current.handle()?;
                require_writable(export)?;
                require_regular_file(export, handle)?;
                let range = op.nfs_argop4_u.opcommit;
                if range.offset.checked_add(u64::from(range.count)).is_none() {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                // VFS COMMIT flushes server-side data without recalling delegations.
                export.commit(handle).map_err(status)?;
                out.0.extend(export.write_verifier);
            }
            nfs_opnum4_NFS4_OP_RECLAIM_COMPLETE => {
                let one_fs = op.nfs_argop4_u.opreclaim_complete.rca_one_fs != 0;
                if one_fs {
                    current.handle()?;
                }
                export.finish_reclaim(client, one_fs)?;
            }
            nfs_opnum4_NFS4_OP_SECINFO | nfs_opnum4_NFS4_OP_SECINFO_NO_NAME => {
                let handle = current.handle()?;
                if op.argop == nfs_opnum4_NFS4_OP_SECINFO {
                    let name = filename(
                        op.nfs_argop4_u.opsecinfo.name,
                        op,
                        export.enforce_utf8_validation,
                    )?;
                    export.lookup(handle, name).map_err(status)?;
                } else {
                    match op.nfs_argop4_u.opsecinfo_no_name {
                        secinfo_style4_SECINFO_STYLE4_CURRENT_FH => {}
                        secinfo_style4_SECINFO_STYLE4_PARENT => {
                            export.directory_parent(handle).map_err(status)?;
                        }
                        _ => return Err(nfsstat4_NFS4ERR_INVAL),
                    }
                }
                let security = crate::export_security();
                out.word((security.kerberos_services.len() + security.unix_flavors.len()) as u32);
                for &service in security.kerberos_services {
                    out.word(libntirpc_sys::RPCSEC_GSS);
                    out.opaque(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x12, 0x01, 0x02, 0x02]); // Kerberos V5 OID.
                    out.word(0); // Default QOP.
                    out.word(service);
                }
                for &flavor in security.unix_flavors {
                    out.word(flavor);
                }
                if current.minor != 0 {
                    current.handle = None;
                }
            }
            nfs_opnum4_NFS4_OP_COPY_NOTIFY => inter_copy::notify(
                export,
                current,
                client,
                op.nfs_argop4_u.opoffload_notify,
                out,
            )?,
            nfs_opnum4_NFS4_OP_CLONE | nfs_opnum4_NFS4_OP_WRITE_SAME => {
                return Err(nfsstat4_NFS4ERR_NOTSUPP);
            }
            // EXCHANGE_ID selects SP4_NONE, so clients cannot set an SSV.
            nfs_opnum4_NFS4_OP_SET_SSV => return Err(nfsstat4_NFS4ERR_INVAL),
            nfs_opnum4_NFS4_OP_CREATE => {
                require_writable(export)?;
                let create = op.nfs_argop4_u.opcreate;
                let directory = current.handle()?;
                let before = export
                    .file(directory)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                let name = filename(create.objname, op, export.enforce_utf8_validation)?;
                let mut attrs = SetAttrs::decode(
                    create.createattrs,
                    settable_attrs(NODE_CREATE_ATTRS, export.posix_acl),
                    current.attribute_features(export),
                )?;
                let kind = create.objtype.type_;
                let target = match kind {
                    nfs_ftype4_NF4DIR => export.create_directory(
                        directory,
                        name,
                        attrs.creation(0o700, export.umask),
                    ),
                    nfs_ftype4_NF4LNK => {
                        let target = text(create.objtype.createtype4_u.linkdata, op);
                        if attrs.mode.is_some_and(|mode| mode != 0o777) {
                            attrs.bitmap[FATTR4_MODE as usize / 32] &= !(1 << (FATTR4_MODE % 32));
                        }
                        export.create_symlink(
                            directory,
                            name,
                            target,
                            attrs.creation(0o777, export.umask),
                        )
                    }
                    nfs_ftype4_NF4FIFO | nfs_ftype4_NF4SOCK | nfs_ftype4_NF4BLK
                    | nfs_ftype4_NF4CHR => {
                        let (file_type, device) = match kind {
                            nfs_ftype4_NF4FIFO => (libc::S_IFIFO, 0),
                            nfs_ftype4_NF4SOCK => (libc::S_IFSOCK, 0),
                            _ => {
                                let spec = create.objtype.createtype4_u.devdata;
                                let device = libc::makedev(spec.specdata1, spec.specdata2);
                                if libc::major(device) != spec.specdata1
                                    || libc::minor(device) != spec.specdata2
                                {
                                    return Err(nfsstat4_NFS4ERR_INVAL);
                                }
                                let file_type = if kind == nfs_ftype4_NF4BLK {
                                    libc::S_IFBLK
                                } else {
                                    libc::S_IFCHR
                                };
                                (file_type, device)
                            }
                        };
                        export.create_special(
                            directory,
                            name,
                            file_type,
                            device,
                            attrs.creation(0o600, export.umask),
                        )
                    }
                    _ => return Err(nfsstat4_NFS4ERR_BADTYPE),
                }
                .map_err(status)?;
                change_info(out, &before, export, directory)?;
                out.bitmap(attrs.bitmap);
                current.set_handle(target);
            }
            nfs_opnum4_NFS4_OP_READLINK => {
                out.opaque(export.read_link(current.handle()?).map_err(status)?);
            }
            nfs_opnum4_NFS4_OP_REMOVE => {
                let directory = current.handle()?;
                require_writable(export)?;
                export.check_grace(false)?;
                let before = export
                    .file(directory)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                let name = filename(
                    op.nfs_argop4_u.opremove.target,
                    op,
                    export.enforce_utf8_validation,
                )?;
                current.recall_named(export, directory, name, true)?;
                export.remove(directory, name).map_err(status)?;
                change_info(out, &before, export, directory)?;
            }
            nfs_opnum4_NFS4_OP_RENAME | nfs_opnum4_NFS4_OP_RENAME2 => {
                if op.argop == nfs_opnum4_NFS4_OP_RENAME2 {
                    let args = op.nfs_argop4_u.oprename2;
                    if args.flags == VNFS_RENAME_PROBE_V1
                        && current.handle.is_none()
                        && current.saved.is_none()
                        && args.names.oldname.utf8string_len == 0
                        && args.names.newname.utf8string_len == 0
                        && args.expected.nfs_fh4_len == 0
                    {
                        return Err(nfsstat4_NFS4ERR_SAME);
                    }
                }
                let target = current.handle()?;
                require_writable(export)?;
                let (source, _) = current.saved.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)?;
                let (rename, flags, expected) = if op.argop == nfs_opnum4_NFS4_OP_RENAME2 {
                    let args = op.nfs_argop4_u.oprename2;
                    let check = args.flags & VNFS_RENAME_MATCH != 0;
                    let flags = match args.flags & !VNFS_RENAME_MATCH {
                        0 => 0,
                        VNFS_RENAME_NOREPLACE if !check => libc::RENAME_NOREPLACE,
                        VNFS_RENAME_EXCHANGE => libc::RENAME_EXCHANGE,
                        _ => return Err(nfsstat4_NFS4ERR_INVAL),
                    };
                    let expected = if check {
                        Some(decode_handle(args.expected)?)
                    } else if args.expected.nfs_fh4_len == 0 {
                        None
                    } else {
                        return Err(nfsstat4_NFS4ERR_INVAL);
                    };
                    (args.names, flags, expected)
                } else {
                    (op.nfs_argop4_u.oprename, 0, None)
                };
                let old = filename(rename.oldname, op, export.enforce_utf8_validation)?;
                let new = filename(rename.newname, op, export.enforce_utf8_validation)?;
                let target_dir = export.directory(target).map_err(status)?;
                if !export.file_type(source).map_err(status)?.is_dir() {
                    return Err(nfsstat4_NFS4ERR_NOTDIR);
                }
                export
                    .check_same_filesystem(source, target)
                    .map_err(status)?;
                export.check_grace(false)?;
                let source_before = export
                    .file(source)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                let target_before = target_dir.metadata().map_err(status)?;
                // Compare before recalling delegations. A mismatch must leave
                // unrelated clients alone. The export stays exclusively locked.
                if let Some(expected) = expected
                    && export.rename_destination(target, new).map_err(status)? != expected
                {
                    return Err(nfsstat4_NFS4ERR_NOT_SAME);
                }
                current.recall_named(export, source, old, false)?;
                if flags != libc::RENAME_NOREPLACE {
                    current.recall_named(export, target, new, flags != libc::RENAME_EXCHANGE)?;
                }
                export
                    .rename(source, old, target, new, flags)
                    .map_err(status)?;
                change_info(out, &source_before, export, source)?;
                change_info(out, &target_before, export, target)?;
            }
            nfs_opnum4_NFS4_OP_SETATTR => {
                let set = op.nfs_argop4_u.opsetattr;
                let (handle, attrs) = setattr_preflight(current, export, set.obj_attributes)?;
                export.delegation_conflict(handle, client, true, &mut current.pending_recalls)?;
                if attrs.size.is_some() {
                    export.recall_layouts(handle, &mut current.pending_recalls)?;
                }
                let mut applied = [0; 3];
                let mut acl_changed = false;
                let mut record = |attr: u32| applied[attr as usize / 32] |= 1 << (attr % 32);
                let result = (|| {
                    if attrs.delegated_atime.is_some() || attrs.delegated_mtime.is_some() {
                        let state = current.state_key(set.stateid)?;
                        export.set_delegation_times(
                            handle,
                            client,
                            state,
                            attrs.delegated_atime,
                            attrs.delegated_mtime,
                        )?;
                        if attrs.delegated_atime.is_some() {
                            record(FATTR4_TIME_DELEG_ACCESS);
                        }
                        if attrs.delegated_mtime.is_some() {
                            record(FATTR4_TIME_DELEG_MODIFY);
                        }
                    }
                    if let Some(size) = attrs.size {
                        if anonymous(set.stateid) {
                            export.check_anonymous_io(handle, OPEN4_SHARE_ACCESS_WRITE)?;
                            export.truncate_anonymous(handle, size).map_err(status)?;
                        } else {
                            let file =
                                current.io_data(export, client, handle, set.stateid, true)?;
                            file.set_len(size).map_err(status)?;
                        }
                        record(FATTR4_SIZE);
                    } else if attrs.uid.is_some()
                        || attrs.gid.is_some()
                        || attrs.mode.is_some()
                        || attrs.atime.is_some()
                        || attrs.mtime.is_some()
                        || attrs.acl.is_some()
                    {
                        export.validate_setattr_target(handle).map_err(status)?;
                    }
                    if attrs.uid.is_some() || attrs.gid.is_some() {
                        export
                            .set_owner(handle, attrs.uid, attrs.gid)
                            .map_err(status)?;
                        if attrs.uid.is_some() {
                            record(FATTR4_OWNER);
                        }
                        if attrs.gid.is_some() {
                            record(FATTR4_OWNER_GROUP);
                        }
                    }
                    if let Some(mode) = attrs.mode {
                        export.set_mode(handle, mode).map_err(status)?;
                        record(FATTR4_MODE);
                    }
                    if attrs.atime.is_some() || attrs.mtime.is_some() {
                        let omit = libc::timespec {
                            tv_sec: 0,
                            tv_nsec: libc::UTIME_OMIT,
                        };
                        export
                            .set_times(
                                handle,
                                [attrs.atime.unwrap_or(omit), attrs.mtime.unwrap_or(omit)],
                            )
                            .map_err(status)?;
                        if attrs.atime.is_some() {
                            record(FATTR4_TIME_ACCESS_SET);
                        }
                        if attrs.mtime.is_some() {
                            record(FATTR4_TIME_MODIFY_SET);
                        }
                    }
                    if let Some(acl) = &attrs.acl {
                        acl.apply(export.file(handle).map_err(status)?, &mut acl_changed)
                            .map_err(status)?;
                        record(FATTR4_ACL);
                    }
                    Ok::<(), nfsstat4>(())
                })();
                if acl_changed || applied != [0; 3] {
                    export.refresh_attributes(handle);
                }
                out.bitmap(applied);
                result?;
            }
            nfs_opnum4_NFS4_OP_LINK => {
                let target = current.handle()?;
                require_writable(export)?;
                let (source, _) = current.saved.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)?;
                let target_dir = export.directory(target).map_err(status)?;
                if export.file_type(source).map_err(status)?.is_dir() {
                    return Err(nfsstat4_NFS4ERR_ISDIR);
                }
                export
                    .check_same_filesystem(source, target)
                    .map_err(status)?;
                export.check_grace(false)?;
                let name = filename(
                    op.nfs_argop4_u.oplink.newname,
                    op,
                    export.enforce_utf8_validation,
                )?;
                let before = target_dir.metadata().map_err(status)?;
                export.delegation_conflict(source, client, true, &mut current.pending_recalls)?;
                export.link(source, target, name).map_err(status)?;
                change_info(out, &before, export, target)?;
            }
            _ => return execute_shared(op, export, current, out, read_budget, client),
        }
    }
    Ok(())
}

#[test]
fn read_after_truncate_marks_an_empty_reply_as_eof() {
    let path = std::env::temp_dir().join(format!("vnfs-read-{}", std::process::id()));
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(path).unwrap();
    file.set_len(32).unwrap();
    let size = file.metadata().unwrap().len();
    file.set_len(0).unwrap();

    let mut reply = Words::default();
    reply.read_data(&file, 0, size, 16).unwrap();
    assert_eq!(reply.0, [0, 0, 0, 1, 0, 0, 0, 0]);
}

#[test]
fn map_link_and_descriptor_limits_to_nfs_status() {
    for (errno, expected) in [
        (libc::EMLINK, nfsstat4_NFS4ERR_MLINK),
        (libc::EMFILE, nfsstat4_NFS4ERR_RESOURCE),
        (libc::ENFILE, nfsstat4_NFS4ERR_RESOURCE),
        (libc::EIO, nfsstat4_NFS4ERR_IO),
    ] {
        assert_eq!(status(io::Error::from_raw_os_error(errno)), expected);
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use crate::export::tests::Fixture;

    fn page(export: &mut Export, request: READDIR4args, fast: bool) -> Vec<u8> {
        let current = Current::new(2);
        let mut features = current.attribute_features(export);
        // Referral detection forces the full descriptor-based path for
        // ordinary entries too, giving a reference encoding for comparison.
        features.referrals = !fast;
        let mut out = Words::default();
        readdir(export, ROOT, request, &mut out, 4096, features).unwrap();
        out.0
    }

    fn request(map: [u32; 3]) -> READDIR4args {
        READDIR4args {
            cookie: 0,
            cookieverf: [0; 8],
            dircount: 0,
            maxcount: 4096,
            attr_request: bitmap4 {
                bitmap4_len: 3,
                map,
            },
        }
    }

    #[test]
    fn basic_readdir_matches_full_encoding_without_following_symlinks() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), b"contents").unwrap();
        std::os::unix::fs::symlink("file", fixture.0.join("link")).unwrap();
        std::fs::create_dir(fixture.0.join("dir")).unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let fields = [
            FATTR4_TYPE,
            FATTR4_SIZE,
            FATTR4_FSID,
            FATTR4_RDATTR_ERROR,
            FATTR4_FILEID,
            FATTR4_MODE,
            FATTR4_NUMLINKS,
            FATTR4_MOUNTED_ON_FILEID,
        ];
        for bits in 1..(1 << fields.len()) {
            let req = request(mask(
                fields
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, f)| (bits & (1 << i) != 0).then_some(f)),
            ));
            assert!(basic_request(req.attr_request));
            assert_eq!(
                page(&mut export, req, true),
                page(&mut export, req, false),
                "subset {bits}"
            );
        }
        for extra in [
            FATTR4_FILEHANDLE,
            FATTR4_ACL,
            FATTR4_NAMED_ATTR,
            FATTR4_CHANGE,
        ] {
            assert!(!basic_request(
                request(mask([FATTR4_TYPE, extra].into_iter())).attr_request
            ));
        }
    }

    #[test]
    fn continuation_resumes_at_first_unreturned_name_and_restats_children() {
        let fixture = Fixture::new();
        let names = ["one", "two", "three"];
        for name in names {
            std::fs::write(fixture.0.join(name), b"a").unwrap();
        }
        let mut export = Export::open(&fixture.0, true).unwrap();
        export.readdir_max_entries = 1;
        let mut req = request(mask([FATTR4_TYPE, FATTR4_SIZE, FATTR4_MODE].into_iter()));
        let mut reference_export = Export::open(&fixture.0, true).unwrap();
        reference_export.readdir_max_entries = 1;
        reference_export.readdir_verifier = crate::export::ReaddirVerifier::None;
        export.readdir_verifier = crate::export::ReaddirVerifier::None;
        for i in 0..3 {
            if i > 0 {
                assert!(export.continuation.get_mut().unwrap().is_some());
            }
            let reference = page(&mut reference_export, req, false);
            let actual = page(&mut export, req, true);
            assert_eq!(actual, reference);
            assert_eq!(actual.last(), Some(&u8::from(i == 2)));
            req.cookie = u64::from_be_bytes(actual[12..20].try_into().unwrap());
            for name in names {
                std::fs::write(fixture.0.join(name), vec![1; i + 3]).unwrap();
            }
        }
    }

    #[test]
    fn getattr_refreshes_after_an_external_write_and_a_new_lookup() {
        let fixture = Fixture::new();
        let path = fixture.0.join("file");
        std::fs::write(&path, b"a").unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let handle = export.lookup(ROOT, b"file").unwrap();
        let size = |export: &Export, after_lookup| {
            let mut current = Current::new(2);
            current.after_lookup = after_lookup;
            let mut out = Words::default();
            current
                .getattr(
                    export,
                    handle,
                    request(mask([FATTR4_SIZE].into_iter())).attr_request,
                    None,
                    &mut out,
                )
                .unwrap();
            u64::from_be_bytes(out.0[12..].try_into().unwrap())
        };
        assert_eq!(size(&export, true), 1);
        std::fs::write(&path, b"longer").unwrap();
        assert_eq!(size(&export, false), 6);
        std::fs::write(&path, b"new").unwrap();
        assert_eq!(export.lookup(ROOT, b"file").unwrap(), handle);
        assert_eq!(size(&export, true), 3);
    }
}

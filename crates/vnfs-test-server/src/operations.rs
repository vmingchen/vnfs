use std::fs::{File, Metadata};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};

use nfsv41_sys::*;

use crate::locking::{Range, StateKey};

use crate::export::{
    Conflict, DirectoryHandles, DirectoryStream, Export, Handle, OpenFile, ROOT, Share,
    WIRE_HANDLE_SIZE, WireHandle, allows_access,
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

const MAX_IO: u32 = crate::session::RECORD_BUDGET - 4096;
const SETTABLE_TIMES: [u32; 2] = [FATTR4_TIME_ACCESS_SET, FATTR4_TIME_MODIFY_SET];
const FILE_CREATE_ATTRS: &[u32] = &[FATTR4_SIZE, FATTR4_MODE];
const SETATTR_ATTRS: &[u32] = &[
    FATTR4_SIZE,
    FATTR4_MODE,
    FATTR4_OWNER,
    FATTR4_OWNER_GROUP,
    FATTR4_TIME_ACCESS_SET,
    FATTR4_TIME_MODIFY_SET,
];

const FILESYSTEM_ATTRS: [u32; 7] = [
    FATTR4_FILES_AVAIL,
    FATTR4_FILES_FREE,
    FATTR4_FILES_TOTAL,
    FATTR4_MAXNAME,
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
    FATTR4_SUPPATTR_EXCLCREAT,
];

fn mask(values: impl Iterator<Item = u32>) -> [u32; 3] {
    let mut words = [0; 3];
    for value in values {
        words[value as usize / 32] |= 1 << (value % 32);
    }
    words
}

fn change(metadata: &Metadata) -> u64 {
    (metadata.ctime() as u64)
        .wrapping_mul(1_000_000_000)
        .wrapping_add(metadata.ctime_nsec() as u64)
}

fn filesystem_attrs(file: &File, requested: bitmap4) -> Result<Option<libc::statvfs>, nfsstat4> {
    if !FILESYSTEM_ATTRS
        .into_iter()
        .any(|attr| requests(requested, attr))
    {
        return Ok(None);
    }
    let mut stats = std::mem::MaybeUninit::uninit();
    // SAFETY: The pinned descriptor is live and fstatvfs initializes stats on success.
    unsafe {
        if libc::fstatvfs(file.as_raw_fd(), stats.as_mut_ptr()) == -1 {
            return Err(status(io::Error::last_os_error()));
        }
        Ok(Some(stats.assume_init()))
    }
}

fn requests(bitmap: bitmap4, attr: u32) -> bool {
    bitmap.map[attr as usize / 32] & (1 << (attr % 32)) != 0
}

fn attrs(
    out: &mut Words,
    meta: &Metadata,
    handle: &WireHandle,
    requested: bitmap4,
    filesystem: Option<&libc::statvfs>,
) {
    let (bitmap, values) = attribute_values(meta, handle, requested, filesystem);
    out.bitmap(bitmap.map);
    out.opaque(&values.0);
}

fn attribute_values(
    meta: &Metadata,
    handle: &WireHandle,
    requested: bitmap4,
    filesystem: Option<&libc::statvfs>,
) -> (bitmap4, Words) {
    let selected = || {
        SUPPORTED
            .iter()
            .copied()
            .chain(FILESYSTEM_ATTRS)
            .filter(|&attr| requests(requested, attr))
    };
    let supported = bitmap4 {
        bitmap4_len: 3,
        map: mask(selected()),
    };
    let mut values = Words::default();
    for attr in (0..(3 * 32)).filter(|&attr| requests(supported, attr)) {
        match attr {
            FATTR4_SUPPORTED_ATTRS => values.bitmap(mask(
                SUPPORTED
                    .iter()
                    .copied()
                    .chain(FILESYSTEM_ATTRS)
                    .chain(SETTABLE_TIMES),
            )),
            FATTR4_SUPPATTR_EXCLCREAT => values.bitmap(mask(FILE_CREATE_ATTRS.iter().copied())),
            FATTR4_TYPE => values.word(match meta.mode() & libc::S_IFMT {
                libc::S_IFDIR => nfs_ftype4_NF4DIR,
                libc::S_IFLNK => nfs_ftype4_NF4LNK,
                libc::S_IFCHR => nfs_ftype4_NF4CHR,
                libc::S_IFBLK => nfs_ftype4_NF4BLK,
                libc::S_IFIFO => nfs_ftype4_NF4FIFO,
                libc::S_IFSOCK => nfs_ftype4_NF4SOCK,
                _ => nfs_ftype4_NF4REG,
            }),
            FATTR4_FH_EXPIRE_TYPE => values.word(
                if handle[24..28] == [0xff; 4] || handle[52..] == [0xff; 4] {
                    FH4_VOLATILE_ANY
                } else {
                    FH4_PERSISTENT
                },
            ),
            FATTR4_CHANGE => values.wide(change(meta)),
            FATTR4_SIZE => values.wide(meta.len()),
            FATTR4_LINK_SUPPORT
            | FATTR4_SYMLINK_SUPPORT
            | FATTR4_UNIQUE_HANDLES
            | FATTR4_CASE_PRESERVING
            | FATTR4_HOMOGENEOUS
            | FATTR4_NO_TRUNC => values.word(1),
            FATTR4_NAMED_ATTR | FATTR4_CASE_INSENSITIVE | FATTR4_RDATTR_ERROR => values.word(0),
            FATTR4_FSID => {
                values.wide(meta.dev());
                values.wide(0);
            }
            FATTR4_LEASE_TIME => values.word(crate::session::lease_seconds()),
            FATTR4_FILEHANDLE => values.opaque(handle),
            FATTR4_FILEID | FATTR4_MOUNTED_ON_FILEID => values.wide(meta.ino()),
            FATTR4_MAXFILESIZE => values.wide(i64::MAX as u64),
            FATTR4_MAXLINK => values.word(65535),
            FATTR4_FILES_AVAIL => values.wide(filesystem.unwrap().f_favail),
            FATTR4_FILES_FREE => values.wide(filesystem.unwrap().f_ffree),
            FATTR4_FILES_TOTAL => values.wide(filesystem.unwrap().f_files),
            FATTR4_MAXNAME => values.word(filesystem.unwrap().f_namemax as u32),
            FATTR4_SPACE_AVAIL | FATTR4_SPACE_FREE | FATTR4_SPACE_TOTAL => {
                let filesystem = filesystem.unwrap();
                let blocks = match attr {
                    FATTR4_SPACE_AVAIL => filesystem.f_bavail,
                    FATTR4_SPACE_FREE => filesystem.f_bfree,
                    _ => filesystem.f_blocks,
                };
                values.wide(blocks.saturating_mul(filesystem.f_frsize));
            }
            FATTR4_MAXREAD => values.wide(MAX_IO.into()),
            FATTR4_MAXWRITE => values.wide(MAX_IO.into()),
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
                values.wide(meta.atime() as u64);
                values.word(meta.atime_nsec() as u32);
            }
            FATTR4_TIME_METADATA => {
                values.wide(meta.ctime() as u64);
                values.word(meta.ctime_nsec() as u32);
            }
            FATTR4_TIME_MODIFY => {
                values.wide(meta.mtime() as u64);
                values.word(meta.mtime_nsec() as u32);
            }
            FATTR4_TIME_DELTA => {
                values.wide(0);
                values.word(1);
            }
            _ => unreachable!(),
        }
    }
    (supported, values)
}

fn readdir(
    export: &mut Export,
    handle: Handle,
    request: READDIR4args,
    out: &mut Words,
    budget: usize,
) -> Result<(), nfsstat4> {
    let file = export.directory(handle).map_err(status)?;
    let filesystem = filesystem_attrs(file, request.attr_request)?;
    let verifier = (u64::from_be_bytes(export.write_verifier)
        ^ file.metadata().map_err(status)?.ino())
    .to_be_bytes();
    let offset = match request.cookie {
        0 => 0,
        1 | 2 => return Err(nfsstat4_NFS4ERR_BAD_COOKIE),
        cookie if request.cookieverf.map(|byte| byte.to_ne_bytes()[0]) == verifier => {
            i64::try_from(cookie - 3).map_err(|_| nfsstat4_NFS4ERR_BAD_COOKIE)?
        }
        _ => return Err(nfsstat4_NFS4ERR_BAD_COOKIE),
    };
    let maxcount = (request.maxcount as usize).min(budget);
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
    let mut entries = DirectoryStream::open(file, offset).map_err(status)?;
    out.0.extend(verifier);
    let mut eof = true;
    let mut dir_bytes = 0usize;
    while let Some((offset, name)) = entries.next().map_err(status)? {
        let (metadata, wire) = match export.directory_entry(handle, name, handles) {
            Ok(entry) => entry,
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => continue,
            Err(error) => return Err(status(error)),
        };
        let mut entry = Words::default();
        entry.word(1);
        entry.wide(offset + 3);
        entry.opaque(name);
        let directory_bytes = entry.0.len();
        attrs(
            &mut entry,
            &metadata,
            &wire,
            request.attr_request,
            filesystem.as_ref(),
        );
        if out.0.len() + entry.0.len() + 8 > maxcount
            || (request.dircount != 0 && dir_bytes + directory_bytes > request.dircount as usize)
        {
            if dir_bytes == 0 {
                return Err(nfsstat4_NFS4ERR_TOOSMALL);
            }
            eof = false;
            break;
        }
        out.0.extend(entry.0);
        dir_bytes += directory_bytes;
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
        nfs_opnum4_NFS4_OP_CREATE | nfs_opnum4_NFS4_OP_COPY => 32,
        nfs_opnum4_NFS4_OP_RENAME => 40,
        nfs_opnum4_NFS4_OP_LINK | nfs_opnum4_NFS4_OP_REMOVE => 20,
        nfs_opnum4_NFS4_OP_CLOSE
        | nfs_opnum4_NFS4_OP_WRITE
        | nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE
        | nfs_opnum4_NFS4_OP_LOCK
        | nfs_opnum4_NFS4_OP_LOCKU => 16,
        nfs_opnum4_NFS4_OP_SETATTR => 12,
        nfs_opnum4_NFS4_OP_COMMIT => 8,
        nfs_opnum4_NFS4_OP_ALLOCATE => 0,
        _ => return None,
    })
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
    out.wide(change(before));
    out.wide(change(&after));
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

#[derive(Default)]
struct SetAttrs {
    mode: Option<u32>,
    size: Option<u64>,
    uid: Option<u32>,
    gid: Option<u32>,
    atime: Option<libc::timespec>,
    mtime: Option<libc::timespec>,
    bitmap: [u32; 3],
}

impl SetAttrs {
    // SAFETY: The caller owns the live decoded XDR arguments.
    unsafe fn decode(args: fattr4, allowed: &[u32]) -> Result<Self, nfsstat4> {
        let bitmap = args.attrmask.map;
        let supported = mask(allowed.iter().copied());
        if bitmap
            .into_iter()
            .zip(supported)
            .any(|(asked, valid)| asked & !valid != 0)
        {
            return Err(nfsstat4_NFS4ERR_ATTRNOTSUPP);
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
        if !bytes.is_empty() {
            return Err(nfsstat4_NFS4ERR_BADXDR);
        }
        Ok(Self {
            mode,
            size,
            uid,
            gid,
            atime,
            mtime,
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
    let length = u32::from_be_bytes(take(bytes)?) as usize;
    if length > NFS4_OPAQUE_LIMIT as usize || bytes.len() < length.next_multiple_of(4) {
        return Err(nfsstat4_NFS4ERR_BADXDR);
    }
    let (name, rest) = bytes.split_at(length.next_multiple_of(4));
    *bytes = rest;
    let name = &name[..length];
    if name.is_empty() || !name.iter().all(u8::is_ascii_digit) {
        return Err(nfsstat4_NFS4ERR_BADOWNER);
    }
    std::str::from_utf8(name)
        .ok()
        .and_then(|name| name.parse::<u32>().ok())
        .filter(|&id| id != u32::MAX)
        .ok_or(nfsstat4_NFS4ERR_BADOWNER)
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], nfsstat4> {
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
        time_how4_SET_TO_CLIENT_TIME4 => {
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
        _ => Err(nfsstat4_NFS4ERR_BADXDR),
    }
}

fn copy_extent(source: &File, destination: &File, args: COPY4args) -> Result<u64, nfsstat4> {
    let size = source.metadata().map_err(status)?.len();
    let available = size
        .checked_sub(args.ca_src_offset)
        .ok_or(nfsstat4_NFS4ERR_INVAL)?;
    let count = if args.ca_count == 0 {
        available
    } else {
        args.ca_count
    };
    if count > available {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    if args
        .ca_dst_offset
        .checked_add(count)
        .is_none_or(|end| end > i64::MAX as u64)
    {
        return Err(nfsstat4_NFS4ERR_FBIG);
    }

    // Bound one synchronous operation. COPY can acknowledge a shorter range
    // and the client can issue another request beginning at the next offset.
    let count = count.min(64 * 1024 * 1024);
    let mut buffer = vec![0; count.min(256 * 1024) as usize];
    let mut copied = 0;
    while copied < count {
        let length = (count - copied).min(buffer.len() as u64) as usize;
        let read = source
            .read_at(&mut buffer[..length], args.ca_src_offset + copied)
            .map_err(status)?;
        if read == 0 {
            break;
        }
        destination
            .write_all_at(&buffer[..read], args.ca_dst_offset + copied)
            .map_err(status)?;
        copied += read as u64;
    }
    destination.sync_all().map_err(status)?;
    Ok(copied)
}

fn status(error: io::Error) -> nfsstat4 {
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
        Some(libc::EMFILE) => nfsstat4_NFS4ERR_RESOURCE,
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
    pub handle: Option<Handle>,
    saved: Option<Handle>,
    open: Option<[u8; 12]>,
}

impl Current {
    fn state_key(&self, id: stateid4) -> Result<([u8; 12], u32), nfsstat4> {
        let key = id.other.map(|byte| byte.to_ne_bytes()[0]);
        if key == [0; 12] && id.seqid == 1 {
            return self
                .open
                .map(|key| (key, 0))
                .ok_or(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        Ok((key, id.seqid))
    }

    fn open_file<'a>(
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
        if sequence == 0 || sequence == state.sequence {
            Ok(state)
        } else if sequence < state.sequence {
            Err(nfsstat4_NFS4ERR_OLD_STATEID)
        } else {
            Err(nfsstat4_NFS4ERR_BAD_STATEID)
        }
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
            | nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE
            | nfs_opnum4_NFS4_OP_LOCK
            | nfs_opnum4_NFS4_OP_LOCKU
            | nfs_opnum4_NFS4_OP_RECLAIM_COMPLETE
    )
}

#[allow(non_upper_case_globals)]
fn needs_normal_io(operation: nfs_opnum4) -> bool {
    matches!(
        operation,
        nfs_opnum4_NFS4_OP_WRITE
            | nfs_opnum4_NFS4_OP_SETATTR
            | nfs_opnum4_NFS4_OP_REMOVE
            | nfs_opnum4_NFS4_OP_RENAME
            | nfs_opnum4_NFS4_OP_LINK
            | nfs_opnum4_NFS4_OP_COPY
            | nfs_opnum4_NFS4_OP_CREATE
            | nfs_opnum4_NFS4_OP_ALLOCATE
    )
}

fn anonymous(state: stateid4) -> bool {
    (state.seqid == 0 && state.other == [0; 12]) || read_bypass(state)
}

fn read_bypass(state: stateid4) -> bool {
    state.seqid == u32::MAX && state.other.map(|byte| byte.to_ne_bytes()[0]) == [0xff; 12]
}

fn lockable(export: &Export, handle: Handle) -> Result<(), nfsstat4> {
    let metadata = export
        .file(handle)
        .and_then(File::metadata)
        .map_err(status)?;
    if metadata.is_file() {
        Ok(())
    } else if metadata.is_dir() {
        Err(nfsstat4_NFS4ERR_ISDIR)
    } else if metadata.is_symlink() {
        Err(nfsstat4_NFS4ERR_SYMLINK)
    } else {
        Err(nfsstat4_NFS4ERR_WRONG_TYPE)
    }
}

fn lock_range(kind: nfs_lock_type4, first: u64, length: u64) -> Result<Range, nfsstat4> {
    #[allow(non_upper_case_globals)]
    let write = match kind {
        nfs_lock_type4_READ_LT | nfs_lock_type4_READW_LT => false,
        nfs_lock_type4_WRITE_LT | nfs_lock_type4_WRITEW_LT => true,
        _ => return Err(nfsstat4_NFS4ERR_INVAL),
    };
    Range::new(first, length, write).ok_or(nfsstat4_NFS4ERR_INVAL)
}

fn encode_stateid(out: &mut Words, key: StateKey, sequence: u32) {
    out.word(sequence);
    out.0.extend(key);
}

fn denied(out: &mut Words, conflict: Conflict<'_>, budget: usize) -> nfsstat4 {
    if budget < 32 + conflict.owner.len().next_multiple_of(4) {
        return nfsstat4_NFS4ERR_RESOURCE;
    }
    out.wide(conflict.range.first);
    out.wide(conflict.range.length());
    out.word(if conflict.range.write {
        nfs_lock_type4_WRITE_LT
    } else {
        nfs_lock_type4_READ_LT
    });
    out.wide(conflict.client);
    out.opaque(conflict.owner);
    nfsstat4_NFS4ERR_DENIED
}

// SAFETY: The counted owner buffer belongs to a live decoded operation.
unsafe fn lock_owner(owner: &state_owner4) -> Result<&[u8], nfsstat4> {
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
    ops.iter().all(|op| match op.argop {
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
        | nfs_opnum4_NFS4_OP_READ => true,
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
            nfs_opnum4_NFS4_OP_PUTROOTFH | nfs_opnum4_NFS4_OP_PUTPUBFH => {
                current.handle = Some(ROOT)
            }
            nfs_opnum4_NFS4_OP_PUTFH => {
                current.handle = export.cached_handle(&putfh(op)?).map_err(status)?;
                if current.handle.is_none() {
                    return Err(nfsstat4_NFS4ERR_STALE);
                }
            }
            nfs_opnum4_NFS4_OP_GETFH => {
                out.opaque(&export.wire_handle(current.handle()?).map_err(status)?)
            }
            nfs_opnum4_NFS4_OP_SAVEFH => current.saved = Some(current.handle()?),
            nfs_opnum4_NFS4_OP_RESTOREFH => {
                current.handle = Some(current.saved.ok_or(nfsstat4_NFS4ERR_RESTOREFH)?)
            }
            nfs_opnum4_NFS4_OP_GETATTR => {
                let handle = current.handle()?;
                let file = export.file(handle).map_err(status)?;
                let metadata = file.metadata().map_err(status)?;
                let requested = op.nfs_argop4_u.opgetattr.attr_request;
                let filesystem = filesystem_attrs(file, requested)?;
                attrs(
                    out,
                    &metadata,
                    &export.wire_handle(handle).map_err(status)?,
                    requested,
                    filesystem.as_ref(),
                );
            }
            nfs_opnum4_NFS4_OP_READ => {
                let read = op.nfs_argop4_u.opread;
                let handle = current.handle()?;
                let id = read.stateid;
                let anonymous_file;
                let is_anonymous = id.seqid == 0 && id.other == [0; 12];
                let file = if is_anonymous
                    || (id.seqid == u32::MAX
                        && id.other.map(|byte| byte.to_ne_bytes()[0]) == [0xff; 12])
                {
                    if is_anonymous {
                        export.check_grace(false)?;
                        export.check_anonymous_io(handle, OPEN4_SHARE_ACCESS_READ)?;
                    }
                    anonymous_file = export.open_data(handle, true, false).map_err(status)?;
                    &anonymous_file
                } else {
                    current
                        .io_file(export, client, handle, id)?
                        .read
                        .as_deref()
                        .ok_or(nfsstat4_NFS4ERR_OPENMODE)?
                };
                let size = file.metadata().map_err(status)?.len();
                let length = (read.count.min(MAX_IO) as usize).min(read_budget);
                let mut buffer = vec![0; length];
                let length = file.read_at(&mut buffer, read.offset).map_err(status)?;
                out.word(u32::from(read.offset.saturating_add(length as u64) >= size));
                out.opaque(&buffer[..length]);
            }
            _ => return Err(nfsstat4_NFS4ERR_NOTSUPP),
        }
    }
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
    // SAFETY: The discriminant and XDR argument ownership are guaranteed by the caller.
    unsafe {
        match op.argop {
            nfs_opnum4_NFS4_OP_PUTFH => {
                current.handle = Some(export.resolve_handle(putfh(op)?).map_err(status)?);
            }
            nfs_opnum4_NFS4_OP_LOOKUP => {
                let name = text(op.nfs_argop4_u.oplookup.objname, op);
                current.handle = Some(export.lookup(current.handle()?, name).map_err(status)?);
            }
            nfs_opnum4_NFS4_OP_LOOKUPP => {
                let handle = current.handle()?;
                if handle == ROOT {
                    return Err(nfsstat4_NFS4ERR_NOENT);
                }
                current.handle = Some(export.parent(handle).map_err(status)?);
            }
            nfs_opnum4_NFS4_OP_VERIFY | nfs_opnum4_NFS4_OP_NVERIFY => {
                let verify = if op.argop == nfs_opnum4_NFS4_OP_VERIFY {
                    op.nfs_argop4_u.opverify.obj_attributes
                } else {
                    op.nfs_argop4_u.opnverify.obj_attributes
                };
                if [
                    FATTR4_RDATTR_ERROR,
                    FATTR4_TIME_ACCESS_SET,
                    FATTR4_TIME_MODIFY_SET,
                ]
                .into_iter()
                .any(|attr| requests(verify.attrmask, attr))
                {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let handle = current.handle()?;
                let file = export.file(handle).map_err(status)?;
                let metadata = file.metadata().map_err(status)?;
                let filesystem = filesystem_attrs(file, verify.attrmask)?;
                let (bitmap, values) = attribute_values(
                    &metadata,
                    &export.wire_handle(handle).map_err(status)?,
                    verify.attrmask,
                    filesystem.as_ref(),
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
                let file = export.file(current.handle()?).map_err(status)?;
                let metadata = file.metadata().map_err(status)?;
                let asked = op.nfs_argop4_u.opaccess.access;
                let mut supported = 1 | 4 | 8;
                if metadata.is_dir() {
                    supported |= 2 | 16;
                } else {
                    supported |= 32;
                }
                let mut access = 0;
                if asked & 1 != 0 && allows_access(file, libc::R_OK).map_err(status)? {
                    access |= 1;
                }
                if metadata.is_dir() {
                    if asked & 2 != 0 && allows_access(file, libc::X_OK).map_err(status)? {
                        access |= 2;
                    }
                    if export.writable
                        && asked & 28 != 0
                        && allows_access(file, libc::W_OK | libc::X_OK).map_err(status)?
                    {
                        access |= 28;
                    }
                } else {
                    if asked & 32 != 0
                        && metadata.mode() & 0o111 != 0
                        && allows_access(file, libc::X_OK).map_err(status)?
                    {
                        access |= 32;
                    }
                    if export.writable
                        && asked & 12 != 0
                        && allows_access(file, libc::W_OK).map_err(status)?
                    {
                        access |= 12;
                    }
                }
                out.word(asked & supported);
                out.word(asked & access);
            }
            nfs_opnum4_NFS4_OP_READDIR => {
                readdir(
                    export,
                    current.handle()?,
                    op.nfs_argop4_u.opreaddir,
                    out,
                    read_budget,
                )?;
            }
            nfs_opnum4_NFS4_OP_OPEN => {
                let open = op.nfs_argop4_u.opopen;
                let access = open.share_access & 3;
                if !export.writable
                    && (open.openhow.opentype != opentype4_OPEN4_NOCREATE || access & 2 != 0)
                {
                    return Err(nfsstat4_NFS4ERR_ROFS);
                }
                if open.share_deny > 3 || access == 0 {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let reclaim = open.claim.claim == open_claim_type4_CLAIM_PREVIOUS;
                export.check_locking(client, reclaim)?;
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
                let (target, file) = match (open.openhow.opentype, open.claim.claim) {
                    (
                        opentype4_OPEN4_NOCREATE,
                        open_claim_type4_CLAIM_FH | open_claim_type4_CLAIM_PREVIOUS,
                    ) => {
                        let file = export.open_data(handle, read, write).map_err(status)?;
                        if reclaim {
                            if open.claim.open_claim4_u.delegate_type
                                != open_delegation_type4_OPEN_DELEGATE_NONE
                            {
                                return Err(nfsstat4_NFS4ERR_RECLAIM_BAD);
                            }
                            reclaim_history =
                                Some(export.reclaim_share(client, handle, owner, share)?);
                        }
                        (handle, file)
                    }
                    (opentype4_OPEN4_NOCREATE, open_claim_type4_CLAIM_NULL) => {
                        let name = text(open.claim.open_claim4_u.file, op);
                        let target = export.lookup(handle, name).map_err(status)?;
                        (
                            target,
                            export.open_data(target, read, write).map_err(status)?,
                        )
                    }
                    (opentype4_OPEN4_CREATE, open_claim_type4_CLAIM_NULL) => {
                        let how = open.openhow.openflag4_u.how;
                        let name = text(open.claim.open_claim4_u.file, op);
                        let (attrs, verifier) = match how.mode {
                            createmode4_UNCHECKED4 | createmode4_GUARDED4 => (
                                SetAttrs::decode(how.createhow4_u.createattrs, FILE_CREATE_ATTRS)?,
                                None,
                            ),
                            createmode4_EXCLUSIVE4 => {
                                (SetAttrs::default(), Some(how.createhow4_u.createverf))
                            }
                            createmode4_EXCLUSIVE4_1 => {
                                let create = how.createhow4_u.ch_createboth;
                                let attrs = SetAttrs::decode(create.cva_attrs, FILE_CREATE_ATTRS)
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
                        if let Some(verifier) = verifier {
                            let (target, file, bitmap) = export
                                .create_exclusive(
                                    handle,
                                    name,
                                    attrs.mode.unwrap_or(0o600),
                                    attrs.size,
                                    verifier.map(|byte| byte.to_ne_bytes()[0]),
                                    attrs.bitmap,
                                )
                                .map_err(status)?;
                            applied = bitmap;
                            let file = match file {
                                Some(file) => file,
                                None => export.open_data(target, read, write).map_err(status)?,
                            };
                            (target, file)
                        } else {
                            match export.create_file(
                                handle,
                                name,
                                attrs.mode.unwrap_or(0o644),
                                attrs.size,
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
                                        export.check_share(
                                            target,
                                            Share {
                                                access: access | 2,
                                                ..share
                                            },
                                        )?;
                                    }
                                    let file = export
                                        .open_data(target, read, write || truncate)
                                        .map_err(status)?;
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
                    _ => return Err(nfsstat4_NFS4ERR_NOTSUPP),
                };
                if !reclaim {
                    export.check_share(target, share)?;
                }
                let (key, sequence) =
                    export.register_open(client, owner, target, share, file, reclaim_history);
                current.handle = Some(target);
                current.open = Some(key);
                out.word(sequence);
                out.0.extend(key);
                change_info(out, &metadata, export, handle)?;
                out.word(OPEN4_RESULT_LOCKTYPE_POSIX);
                out.bitmap(applied);
                out.word(open_delegation_type4_OPEN_DELEGATE_NONE);
            }
            nfs_opnum4_NFS4_OP_CLOSE => {
                let state = op.nfs_argop4_u.opclose.open_stateid;
                current.open_file(export, client, state)?;
                let (key, _) = current.state_key(state)?;
                export.close_state(current.handle()?, key);
                current.open = None;
                out.word(u32::MAX);
                out.0.extend([0xff; 12]);
            }
            nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE => {
                let args = op.nfs_argop4_u.opopen_downgrade;
                current.open_file(export, client, args.open_stateid)?;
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
                current.open = Some(key);
                encode_stateid(out, key, sequence);
            }
            nfs_opnum4_NFS4_OP_LOCK => {
                let args = op.nfs_argop4_u.oplock;
                let reclaim = args.reclaim != 0;
                export.check_locking(client, reclaim)?;
                let handle = current.handle()?;
                lockable(export, handle)?;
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
                if let Some(conflict) = export.conflict(client, handle, &owner, range) {
                    return Err(denied(out, conflict, read_budget + 8));
                }
                let (key, seq) =
                    export.acquire_lock(client, handle, open, &owner, range, reclaim)?;
                current.open = Some(key);
                encode_stateid(out, key, seq);
            }
            nfs_opnum4_NFS4_OP_LOCKT => {
                let args = op.nfs_argop4_u.oplockt;
                export.check_grace(false)?;
                let handle = current.handle()?;
                lockable(export, handle)?;
                let range = lock_range(args.locktype, args.offset, args.length)?;
                let owner = lock_owner(&args.owner)?;
                if let Some(conflict) = export.conflict(client, handle, owner, range) {
                    return Err(denied(out, conflict, read_budget + 8));
                }
            }
            nfs_opnum4_NFS4_OP_LOCKU => {
                let args = op.nfs_argop4_u.oplocku;
                let handle = current.handle()?;
                let (key, seq) = current.state_key(args.lock_stateid)?;
                export.lock_open(client, handle, key, seq)?;
                let range = lock_range(args.locktype, args.offset, args.length)?;
                let seq = export.unlock(key, range)?;
                current.open = Some(key);
                encode_stateid(out, key, seq);
            }
            nfs_opnum4_NFS4_OP_FREE_STATEID => {
                let args = op.nfs_argop4_u.opfree_stateid;
                let (key, seq) = current.state_key(args.fsa_stateid)?;
                export.free_lock(client, key, seq)?;
            }
            nfs_opnum4_NFS4_OP_WRITE => {
                if !export.writable {
                    return Err(nfsstat4_NFS4ERR_ROFS);
                }
                let write = op.nfs_argop4_u.opwrite;
                if write.stable > stable_how4_FILE_SYNC4 {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let handle = current.handle()?;
                let anonymous_file;
                let file = if anonymous(write.stateid) {
                    export.check_anonymous_io(handle, OPEN4_SHARE_ACCESS_WRITE)?;
                    anonymous_file = export.open_data(handle, false, true).map_err(status)?;
                    &anonymous_file
                } else {
                    current
                        .io_file(export, client, handle, write.stateid)?
                        .write
                        .as_deref()
                        .ok_or(nfsstat4_NFS4ERR_OPENMODE)?
                };
                let length = write.data.data_len.min(MAX_IO) as usize;
                if write
                    .offset
                    .checked_add(length as u64)
                    .is_none_or(|end| end > i64::MAX as u64)
                {
                    return Err(nfsstat4_NFS4ERR_FBIG);
                }
                let written = if length == 0 {
                    0
                } else {
                    let data = std::slice::from_raw_parts(write.data.data_val.cast(), length);
                    file.write_at(data, write.offset).map_err(status)?
                };
                match write.stable {
                    stable_how4_FILE_SYNC4 => file.sync_all().map_err(status)?,
                    stable_how4_DATA_SYNC4 => file.sync_data().map_err(status)?,
                    _ => {}
                }
                out.word(written as u32);
                out.word(write.stable);
                out.0.extend(export.write_verifier);
            }
            nfs_opnum4_NFS4_OP_COPY => {
                require_writable(export)?;
                let copy = op.nfs_argop4_u.opcopy;
                if copy.ca_source_server_len != 0 {
                    return Err(nfsstat4_NFS4ERR_NOTSUPP);
                }
                let source = current.saved.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)?;
                let destination = current.handle()?;
                if source == destination {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                for handle in [source, destination] {
                    if !export
                        .file(handle)
                        .and_then(File::metadata)
                        .map_err(status)?
                        .is_file()
                    {
                        return Err(nfsstat4_NFS4ERR_WRONG_TYPE);
                    }
                }
                let reader = current
                    .open_file_at(export, client, source, copy.ca_src_stateid)?
                    .read
                    .as_deref()
                    .ok_or(nfsstat4_NFS4ERR_OPENMODE)?;
                let writer = current
                    .open_file_at(export, client, destination, copy.ca_dst_stateid)?
                    .write
                    .as_deref()
                    .ok_or(nfsstat4_NFS4ERR_OPENMODE)?;
                let count = copy_extent(reader, writer, copy)?;
                out.word(0); // No asynchronous callback stateid.
                out.wide(count);
                out.word(stable_how4_FILE_SYNC4);
                out.0.extend(export.write_verifier);
                out.word(1); // Consecutive.
                out.word(1); // Synchronous.
            }
            nfs_opnum4_NFS4_OP_ALLOCATE => {
                require_writable(export)?;
                let allocate = op.nfs_argop4_u.opallocate;
                let file = current
                    .open_file(export, client, allocate.aa_stateid)?
                    .write
                    .as_deref()
                    .ok_or(nfsstat4_NFS4ERR_OPENMODE)?;
                if allocate.aa_length == 0
                    || allocate
                        .aa_offset
                        .checked_add(allocate.aa_length)
                        .is_none_or(|end| end > i64::MAX as u64)
                {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                // SAFETY: The open state pins a writable file descriptor
                // and the validated range fits in Linux's signed off_t.
                let result = libc::fallocate(
                    file.as_raw_fd(),
                    0,
                    allocate.aa_offset as libc::off_t,
                    allocate.aa_length as libc::off_t,
                );
                if result == -1 {
                    return Err(status(io::Error::last_os_error()));
                }
            }
            nfs_opnum4_NFS4_OP_COMMIT => {
                let file = export
                    .open_data(current.handle()?, false, true)
                    .map_err(status)?;
                file.sync_all().map_err(status)?;
                out.0.extend(export.write_verifier);
            }
            nfs_opnum4_NFS4_OP_RECLAIM_COMPLETE => {
                let one_fs = op.nfs_argop4_u.opreclaim_complete.rca_one_fs != 0;
                if one_fs {
                    current.handle()?;
                }
                export.finish_reclaim(client, one_fs)?;
            }
            nfs_opnum4_NFS4_OP_SECINFO_NO_NAME => {
                current.handle()?;
                if crate::kerberos_only() {
                    out.word(3);
                    for service in 1..=3 {
                        out.word(libntirpc_sys::RPCSEC_GSS);
                        out.opaque(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x12, 0x01, 0x02, 0x02]); // Kerberos V5 OID.
                        out.word(0); // Default QOP.
                        out.word(service);
                    }
                } else {
                    out.word(1);
                    out.word(libntirpc_sys::AUTH_SYS);
                }
                current.handle = None;
            }
            nfs_opnum4_NFS4_OP_CREATE => {
                require_writable(export)?;
                let create = op.nfs_argop4_u.opcreate;
                let directory = current.handle()?;
                let before = export
                    .file(directory)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                let name = text(create.objname, op);
                let mut attrs = SetAttrs::decode(create.createattrs, &[FATTR4_MODE])?;
                let target = match create.objtype.type_ {
                    nfs_ftype4_NF4DIR => {
                        export.create_directory(directory, name, attrs.mode.unwrap_or(0o755))
                    }
                    nfs_ftype4_NF4LNK => {
                        let target = text(create.objtype.createtype4_u.linkdata, op);
                        if attrs.mode.is_some_and(|mode| mode != 0o777) {
                            attrs.bitmap[FATTR4_MODE as usize / 32] &= !(1 << (FATTR4_MODE % 32));
                        }
                        export.create_symlink(directory, name, target)
                    }
                    _ => return Err(nfsstat4_NFS4ERR_NOTSUPP),
                }
                .map_err(status)?;
                change_info(out, &before, export, directory)?;
                out.bitmap(attrs.bitmap);
                current.handle = Some(target);
            }
            nfs_opnum4_NFS4_OP_READLINK => {
                out.opaque(&export.read_link(current.handle()?).map_err(status)?);
            }
            nfs_opnum4_NFS4_OP_REMOVE => {
                require_writable(export)?;
                let directory = current.handle()?;
                let before = export
                    .file(directory)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                export
                    .remove(directory, text(op.nfs_argop4_u.opremove.target, op))
                    .map_err(status)?;
                change_info(out, &before, export, directory)?;
            }
            nfs_opnum4_NFS4_OP_RENAME => {
                require_writable(export)?;
                let source = current.saved.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)?;
                let target = current.handle()?;
                let source_before = export
                    .file(source)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                let target_before = export
                    .file(target)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                let rename = op.nfs_argop4_u.oprename;
                export
                    .rename(
                        source,
                        text(rename.oldname, op),
                        target,
                        text(rename.newname, op),
                    )
                    .map_err(status)?;
                change_info(out, &source_before, export, source)?;
                change_info(out, &target_before, export, target)?;
            }
            nfs_opnum4_NFS4_OP_SETATTR => {
                require_writable(export)?;
                let handle = current.handle()?;
                let set = op.nfs_argop4_u.opsetattr;
                let attrs = SetAttrs::decode(set.obj_attributes, SETATTR_ATTRS)?;
                let mut applied = [0; 3];
                let mut record = |attr: u32| applied[attr as usize / 32] |= 1 << (attr % 32);
                let result = (|| {
                    if let Some(size) = attrs.size {
                        if anonymous(set.stateid) {
                            export.check_anonymous_io(handle, OPEN4_SHARE_ACCESS_WRITE)?;
                            export
                                .open_data(handle, false, true)
                                .and_then(|file| file.set_len(size))
                                .map_err(status)?;
                        } else {
                            let file = current
                                .io_file(export, client, handle, set.stateid)?
                                .write
                                .as_deref()
                                .ok_or(nfsstat4_NFS4ERR_OPENMODE)?;
                            file.set_len(size).map_err(status)?;
                        }
                        record(FATTR4_SIZE);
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
                    Ok::<(), nfsstat4>(())
                })();
                out.bitmap(applied);
                result?;
            }
            nfs_opnum4_NFS4_OP_LINK => {
                require_writable(export)?;
                let source = current.saved.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)?;
                let target = current.handle()?;
                let before = export
                    .file(target)
                    .and_then(|f| f.metadata())
                    .map_err(status)?;
                export
                    .link(source, target, text(op.nfs_argop4_u.oplink.newname, op))
                    .map_err(status)?;
                change_info(out, &before, export, target)?;
            }
            _ => return execute_shared(op, export, current, out, read_budget, client),
        }
    }
    Ok(())
}

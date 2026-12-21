use std::collections::BTreeMap;
use std::ffi::CStr;
use std::fs::{File, Metadata};
use std::io;
use std::io::Result as IoResult;
use std::os::unix::fs::MetadataExt;

use nfsv41_sys::*;

use crate::export::proc_fd_path;
use crate::operations::{Words, numeric_owner, requests, take, take_opaque};

const USER_OBJ: u16 = 1;
const USER: u16 = 2;
const GROUP_OBJ: u16 = 4;
const GROUP: u16 = 8;
const MASK: u16 = 16;
const OTHER: u16 = 32;
const INHERIT: u32 = ACE4_FILE_INHERIT_ACE | ACE4_DIRECTORY_INHERIT_ACE | ACE4_INHERIT_ONLY_ACE;
const BASE: u32 = ACE4_READ_ACL | ACE4_READ_ATTRIBUTES | ACE4_SYNCHRONIZE;

struct Entry {
    tag: u16,
    perms: u16,
    id: u32,
}

fn read_xattr(path: &CStr, name: &CStr) -> IoResult<Option<Vec<Entry>>> {
    let mut bytes = vec![0; 256];
    let size = loop {
        // SAFETY: Both paths are valid C strings and bytes is writable for its length.
        let size = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if size >= 0 {
            break size as usize;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP) => return Ok(None),
            Some(libc::ERANGE) if bytes.len() < crate::export::XATTR_MAX_SIZE => {
                bytes.resize(crate::export::XATTR_MAX_SIZE, 0);
            }
            _ => return Err(error),
        }
    };
    // Linux emits a version word followed by fixed eight-byte entries.
    let Some(entries) = bytes[..size].strip_prefix(&2u32.to_le_bytes()) else {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    };
    let (entries, remainder) = entries.as_chunks::<8>();
    if !remainder.is_empty() {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    let entries = entries.iter().map(|entry| Entry {
        tag: u16::from_le_bytes(entry[0..2].try_into().unwrap()),
        perms: u16::from_le_bytes(entry[2..4].try_into().unwrap()),
        id: u32::from_le_bytes(entry[4..8].try_into().unwrap()),
    });
    Ok(Some(entries.collect()))
}

fn mask_for(perms: u16, owner: bool, directory: bool) -> u32 {
    let mut mask = 0;
    if perms & 4 != 0 {
        mask |= ACE4_READ_DATA;
    }
    if perms & 2 != 0 {
        mask |= ACE4_WRITE_DATA | ACE4_APPEND_DATA;
        if owner {
            mask |= ACE4_WRITE_ACL | ACE4_WRITE_ATTRIBUTES;
        }
        if directory {
            mask |= ACE4_DELETE_CHILD;
        }
    }
    if perms & 1 != 0 {
        mask |= ACE4_EXECUTE;
    }
    mask
}

fn encode_ace(out: &mut Words, kind: u32, flags: u32, permissions: u32, who: &[u8]) {
    out.word(kind);
    out.word(flags);
    out.word(permissions);
    out.opaque(who);
}

fn mode_acl(mode: u32) -> Vec<u8> {
    let mut out = Words::default();
    out.word(6);
    for (who, shift) in [(b"OWNER@".as_slice(), 6), (b"GROUP@", 3), (b"EVERYONE@", 0)] {
        let perms = ((mode >> shift) & 7) as u16;
        let mut allow = mask_for(perms, false, false) | ACE4_READ_ACL | ACE4_READ_ATTRIBUTES;
        if shift == 6 {
            allow |= ACE4_WRITE_ATTRIBUTES | ACE4_WRITE_ACL | ACE4_WRITE_OWNER;
        }
        encode_ace(
            &mut out,
            ACE4_ACCESS_DENIED_ACE_TYPE,
            0,
            mask_for(!perms, false, false),
            who,
        );
        encode_ace(&mut out, ACE4_ACCESS_ALLOWED_ACE_TYPE, 0, allow, who);
    }
    out.0
}

fn encode_entries(out: &mut Words, entries: &[Entry], directory: bool, inheritance: u32) -> u32 {
    let permissions = |tag| {
        entries
            .iter()
            .filter(|entry| entry.tag == tag)
            .fold(0, |bits, entry| bits | entry.perms)
    };
    let everyone = permissions(OTHER);
    let group_class = permissions(GROUP_OBJ) | permissions(GROUP) | everyone;
    let others = group_class | permissions(USER);
    let limit = entries
        .iter()
        .find(|entry| entry.tag == MASK)
        .map_or(7, |entry| entry.perms);
    let mut count = 0;
    let mut group_denies = Words::default();
    for entry in entries {
        // A user can belong to multiple groups. Emit all group allows
        // before group denies, with EVERYONE@ last in POSIX tag order.
        if entry.tag == OTHER {
            out.0.append(&mut group_denies.0);
        }
        let principal;
        let who = match entry.tag {
            USER_OBJ => b"OWNER@".as_slice(),
            GROUP_OBJ => b"GROUP@".as_slice(),
            OTHER => b"EVERYONE@".as_slice(),
            USER | GROUP => {
                principal = entry.id.to_string();
                principal.as_bytes()
            }
            _ => continue,
        };
        let owner = entry.tag == USER_OBJ;
        let flags = inheritance
            | if entry.tag == GROUP {
                ACE4_IDENTIFIER_GROUP
            } else {
                0
            };
        let later = match entry.tag {
            USER_OBJ => others,
            USER => group_class,
            GROUP_OBJ | GROUP => everyone,
            _ => 0,
        };
        let access = if matches!(entry.tag, USER | GROUP_OBJ | GROUP) {
            entry.perms & limit
        } else {
            entry.perms
        };
        // A later EVERYONE@ allow must not restore permissions removed by the mask.
        let deny = mask_for(later & !access, owner, directory);
        if deny != 0 {
            let target = if matches!(entry.tag, GROUP_OBJ | GROUP) {
                &mut group_denies
            } else {
                &mut *out
            };
            encode_ace(target, ACE4_ACCESS_DENIED_ACE_TYPE, flags, deny, who);
            count += 1;
        }
        let allow = mask_for(access, owner, directory) | BASE;
        encode_ace(out, ACE4_ACCESS_ALLOWED_ACE_TYPE, flags, allow, who);
        count += 1;
    }
    count
}

pub fn read_requested(
    file: &File,
    metadata: &Metadata,
    requested: bitmap4,
    map_posix: bool,
) -> IoResult<Option<Vec<u8>>> {
    if !requests(requested, FATTR4_ACL) {
        return Ok(None);
    }
    let kind = metadata.mode() & libc::S_IFMT;
    if !map_posix || !matches!(kind, libc::S_IFREG | libc::S_IFDIR | libc::S_IFIFO) {
        return Ok(Some(mode_acl(metadata.mode())));
    }
    let path = proc_fd_path(file);
    let directory = metadata.is_dir();
    let access = read_xattr(&path, c"system.posix_acl_access")?;
    let mode_entries = [USER_OBJ, GROUP_OBJ, OTHER].map(|tag| {
        let shift = match tag {
            USER_OBJ => 6,
            GROUP_OBJ => 3,
            _ => 0,
        };
        Entry {
            tag,
            perms: ((metadata.mode() >> shift) & 7) as u16,
            id: 0,
        }
    });
    let mut out = Words::default();
    out.word(0);
    let mut count = encode_entries(
        &mut out,
        access.as_deref().unwrap_or(&mode_entries),
        directory,
        0,
    );
    if directory && let Some(default) = read_xattr(&path, c"system.posix_acl_default")? {
        count += encode_entries(&mut out, &default, true, INHERIT);
    }
    out.0[..4].copy_from_slice(&count.to_be_bytes());
    Ok(Some(out.0))
}

#[derive(Clone, Copy)]
struct Ace {
    tag: u16,
    id: u32,
    kind: u32,
    flags: u32,
    perms: u16,
}

impl Ace {
    fn is_effective(self) -> bool {
        self.flags & (INHERIT | ACE4_NO_PROPAGATE_INHERIT_ACE) == 0
            || (self.is_inherited() && self.flags & ACE4_INHERIT_ONLY_ACE == 0)
    }

    fn is_inherited(self) -> bool {
        self.flags & (ACE4_FILE_INHERIT_ACE | ACE4_DIRECTORY_INHERIT_ACE) != 0
    }
}

pub(crate) struct Acl(Vec<Ace>);

impl Acl {
    pub fn decode(bytes: &mut &[u8]) -> Result<Self, nfsstat4> {
        let count = u32::from_be_bytes(take(bytes)?) as usize;
        if count > 4096 || count > bytes.len() / 16 {
            return Err(nfsstat4_NFS4ERR_BADXDR);
        }
        let mut aces = Vec::with_capacity(count);
        for _ in 0..count {
            let kind = u32::from_be_bytes(take(bytes)?);
            if kind > ACE4_ACCESS_DENIED_ACE_TYPE {
                return Err(nfsstat4_NFS4ERR_ATTRNOTSUPP);
            }
            let flags = u32::from_be_bytes(take(bytes)?);
            let mask = u32::from_be_bytes(take(bytes)?);
            let name = take_opaque(bytes, libc::NAME_MAX as usize)?;
            let (tag, id) = match name {
                b"OWNER@" => (USER_OBJ, u32::MAX),
                b"GROUP@" => (GROUP_OBJ, u32::MAX),
                b"EVERYONE@" => (OTHER, u32::MAX),
                _ => {
                    let id = numeric_owner(name).ok_or(nfsstat4_NFS4ERR_BADXDR)?;
                    if id == u32::MAX {
                        return Err(nfsstat4_NFS4ERR_BADOWNER);
                    }
                    let tag = if flags & ACE4_IDENTIFIER_GROUP == 0 {
                        USER
                    } else {
                        GROUP
                    };
                    (tag, id)
                }
            };
            let perms = (u16::from(mask & ACE4_READ_DATA != 0) << 2)
                | (u16::from(mask & ACE4_WRITE_DATA != 0) << 1)
                | u16::from(mask & ACE4_EXECUTE != 0);
            aces.push(Ace {
                tag,
                id,
                kind,
                flags,
                perms,
            });
        }
        Ok(Self(aces))
    }

    fn to_xattr(aces: impl Iterator<Item = Ace>) -> Vec<u8> {
        let mut entries = BTreeMap::from([
            ((USER_OBJ, u32::MAX), (0u16, 0u16)),
            ((GROUP_OBJ, u32::MAX), (0, 0)),
            ((OTHER, u32::MAX), (0, 0)),
        ]);
        let mut named = false;
        for ace in aces {
            // As in nfsd, the first matching allow or deny decides each bit.
            let apply = |(allowed, denied): &mut (u16, u16)| match ace.kind {
                ACE4_ACCESS_ALLOWED_ACE_TYPE => *allowed |= ace.perms & !*denied,
                ACE4_ACCESS_DENIED_ACE_TYPE => *denied |= ace.perms & !*allowed,
                _ => {}
            };
            if ace.tag == OTHER {
                entries.values_mut().for_each(apply);
            } else {
                named |= matches!(ace.tag, USER | GROUP);
                // A newly encountered principal has already matched earlier EVERYONE@ entries.
                let everyone = entries[&(OTHER, u32::MAX)];
                apply(entries.entry((ace.tag, ace.id)).or_insert(everyone));
            }
        }
        if named {
            let mask = entries
                .iter()
                .filter(|((tag, _), _)| matches!(*tag, USER | GROUP_OBJ | GROUP))
                .fold(0, |mask, (_, (allowed, _))| mask | allowed);
            entries.insert((MASK, u32::MAX), (mask, 0));
        }
        let mut bytes = Vec::with_capacity(4 + entries.len() * 8);
        bytes.extend(2u32.to_le_bytes());
        for ((tag, id), (allowed, _)) in entries {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(allowed.to_le_bytes());
            bytes.extend(id.to_le_bytes());
        }
        bytes
    }

    pub fn apply(&self, file: &File, changed: &mut bool) -> IoResult<()> {
        if self.0.is_empty() {
            return Ok(());
        }
        let metadata = file.metadata()?;
        if !matches!(
            metadata.mode() & libc::S_IFMT,
            libc::S_IFREG | libc::S_IFDIR | libc::S_IFIFO
        ) {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let path = proc_fd_path(file);
        let set = |name: &CStr, bytes: &[u8]| {
            // SAFETY: The path and name are terminated and the buffer is live.
            let result = unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                    0,
                )
            };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        let effective = self.0.iter().copied().filter(|ace| ace.is_effective());
        set(c"system.posix_acl_access", &Self::to_xattr(effective))?;
        *changed = true;
        if metadata.is_dir() && self.0.iter().any(|ace| ace.is_inherited()) {
            let inherited = self.0.iter().copied().filter(|ace| ace.is_inherited());
            set(c"system.posix_acl_default", &Self::to_xattr(inherited))?;
        }
        Ok(())
    }
}

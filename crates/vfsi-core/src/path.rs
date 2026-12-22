//! Byte-preserving path helpers for Unix-native `Path`/`OsStr` types.
//!
//! Unix filenames are byte strings. `PathBuf`/`OsStr` store them losslessly,
//! but NFS component operations and caches are easier with byte slices.

use crate::IoResult;
use std::path::Path;
#[cfg(unix)]
use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
};

/// Validate a direct child with the same component semantics as Path::parent
/// and Path::file_name, without scanning the final component twice.
#[doc(hidden)]
#[inline]
pub fn is_child_of(path: &Path, parent: &Path) -> bool {
    // A listing normally appends one name to the exact parent spelling.
    // Check that common case without normalizing either path. Unusual
    // separators and dot components still use Path's comparison below.
    #[cfg(unix)]
    {
        let dir = path_bytes(parent);
        if let Some(suffix) = path_bytes(path).strip_prefix(dir) {
            let name = if dir.is_empty() || dir.ends_with(b"/") {
                suffix
            } else {
                suffix.strip_prefix(b"/").unwrap_or_default()
            };
            if !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/') {
                return true;
            }
        }
    }
    let mut components = path.components();
    if !matches!(
        components.next_back(),
        Some(std::path::Component::Normal(_))
    ) {
        return false;
    }
    let actual = components.as_path();
    // Skip component normalization for byte-identical parents.
    actual.as_os_str() == parent.as_os_str() || actual == parent
}

/// View a native Unix path as its raw bytes.
#[cfg(unix)]
pub fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

/// Validate rename and removal operands before resolving relative paths.
/// An empty spelling must not select the working directory.
#[doc(hidden)]
pub fn validate_entry_operand(file: &crate::FileOperand) -> IoResult<()> {
    if let Some(path) = file.path() {
        if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        if terminal_dot(path) {
            return Err(crate::internal::errors::from_errno(libc::EBUSY));
        }
    }
    Ok(())
}

/// Check the original entry spelling before lexical normalization erases
/// a final dot or resolves a parent component.
#[doc(hidden)]
pub fn terminal_dot(path: &Path) -> bool {
    let raw = path.as_os_str().as_encoded_bytes();
    raw.rsplit(|&b| std::path::is_separator(b as char))
        .find(|s| !s.is_empty())
        .is_some_and(|name| matches!(name, b"." | b".."))
}

/// A regular file cannot satisfy these terminal path components.
#[doc(hidden)]
pub fn requires_directory(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .last()
        .is_some_and(|&b| std::path::is_separator(b as char))
        || terminal_dot(path)
}

/// Reconstruct a native Unix path from raw bytes.
#[cfg(unix)]
pub fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

/// Split a slash-delimited byte path into `(parent, final component)`.
#[cfg(unix)]
#[doc(hidden)]
#[allow(clippy::result_unit_err)]
pub fn split_path_bytes(path: &[u8]) -> Result<(&[u8], &[u8]), ()> {
    let trimmed = trim_slashes(path);
    if trimmed.is_empty() {
        return Err(());
    }
    // Borrow both components from the input. Preserve interior
    // separators while dropping those immediately before the final component.
    let (dir, name) = match trimmed.iter().rposition(|&b| b == b'/') {
        Some(split) => (&trimmed[..split], &trimmed[split + 1..]),
        None => (&b""[..], trimmed),
    };
    Ok((trim_slashes(dir), name))
}

/// Join a directory path and a component name.
#[cfg(unix)]
pub fn join_path_bytes(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        return name.to_vec();
    }
    let separator = dir.last() != Some(&b'/');
    let mut out = Vec::with_capacity(dir.len() + usize::from(separator) + name.len());
    out.extend_from_slice(dir);
    if separator {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

/// Lexically normalize a root-relative byte path.
///
/// A component containing NUL remains invalid even when followed by
/// `..`. Preserve it so backends reject the path before dispatch.
pub fn normalize_bytes(path: &[u8]) -> Vec<u8> {
    let parts = || {
        let mut parents = 0usize;
        path.rsplit(|&byte| byte == b'/')
            .filter(move |&part| match part {
                [] | b"." => false,
                b".." => {
                    parents += 1;
                    false
                }
                _ if parents != 0 => {
                    parents -= 1;
                    part.contains(&0)
                }
                _ => true,
            })
    };
    // Visit surviving components from right to left. This avoids a stack of
    // component slices and lets us allocate just the final path.
    let (bytes, components) = parts().fold((0, 0usize), |(bytes, count), part| {
        (bytes + part.len(), count + 1)
    });
    let length = bytes + components.saturating_sub(1);
    let mut out = vec![0; length];
    let mut end = length;
    for part in parts() {
        end -= part.len();
        out[end..end + part.len()].copy_from_slice(part);
        if end != 0 {
            end -= 1;
            out[end] = b'/';
        }
    }
    out
}

/// Split a path into non-empty byte components.
#[cfg(unix)]
pub fn components_bytes(path: &[u8]) -> Vec<Vec<u8>> {
    trim_slashes(path)
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

/// Build a C string from raw bytes; NUL is the only rejected byte.
#[cfg(unix)]
pub fn cstring_from_bytes(bytes: &[u8]) -> Option<std::ffi::CString> {
    std::ffi::CString::new(bytes).ok()
}

#[cfg(unix)]
fn trim_slashes(path: &[u8]) -> &[u8] {
    let start = path.iter().position(|&b| b != b'/').unwrap_or(path.len());
    let end = path
        .iter()
        .rposition(|&b| b != b'/')
        .map(|i| i + 1)
        .unwrap_or(start);
    &path[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn direct_child_matches_component_semantics() {
        let paths: &[&[u8]] = &[
            b"", b"/", b"//", b".", b"..", b"./", b"../", b"a", b"a/", b"/a", b"/ab", b"a//",
            b"a/.", b"a/..", b"./a", b"/a//b", b"a/./b", b"a/../b", b"a/b/", b"a/b/.", b"a/\xff",
            b"\xff",
        ];
        for &parent in paths {
            let parent = Path::new(std::ffi::OsStr::from_bytes(parent));
            for &child in paths {
                let path = Path::new(std::ffi::OsStr::from_bytes(child));
                assert_eq!(
                    is_child_of(path, parent),
                    path.file_name().is_some() && path.parent() == Some(parent),
                    "{path:?} under {parent:?}"
                );
            }
        }
    }

    #[test]
    fn fixed_bytes_normalization_preserves_component_and_parent_rules() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"", b""),
            (b"////", b""),
            (b"./../..", b""),
            (b"../../a", b"a"),
            (b"/a//b/./../c///", b"a/c"),
            (b"a/b/../../c/..", b""),
            (b"a/\xff/../\xfe", b"a/\xfe"),
            (b"a/\x00/b", b"a/\x00/b"),
            (b"bad\0/../file", b"bad\0/file"),
            (b"/a/bad\0/../../file", b"bad\0/file"),
        ];
        for &(input, expected) in cases {
            assert_eq!(normalize_bytes(input), expected, "input={input:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn allocation_path_split_preserves_separators_and_arbitrary_bytes() {
        let cases: &[(&[u8], &[u8], &[u8])] = &[
            (b"leaf", b"", b"leaf"),
            (b"///leaf///", b"", b"leaf"),
            (b"/a///b", b"a", b"b"),
            (b"a//b///c/", b"a//b", b"c"),
            (b"a/./../b", b"a/./..", b"b"),
            (b"a/\xff//\x00/\xfe", b"a/\xff//\x00", b"\xfe"),
        ];
        for &(input, expected_dir, expected_name) in cases {
            let (dir, name) = split_path_bytes(input).unwrap();
            assert_eq!(dir, expected_dir, "input={input:?}");
            assert_eq!(name, expected_name, "input={input:?}");
        }
        assert!(split_path_bytes(b"").is_err());
        assert!(split_path_bytes(b"////").is_err());
        for &(dir, name, expected) in &[
            (&b""[..], &b"leaf"[..], &b"leaf"[..]),
            (&b"a"[..], &b""[..], &b"a/"[..]),
            (&b"a//"[..], &b"\xff"[..], &b"a//\xff"[..]),
            (&b"a\x00"[..], &b"\xfe"[..], &b"a\x00/\xfe"[..]),
        ] {
            assert_eq!(join_path_bytes(dir, name), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_components_roundtrip() {
        let (dir, name) = split_path_bytes(b"/a/b\xff/c").unwrap();
        assert_eq!(dir, b"a/b\xff");
        assert_eq!(name, b"c");
        assert_eq!(join_path_bytes(dir, name), b"a/b\xff/c");
        assert_eq!(normalize_bytes(b"a/./b/../c\xff"), b"a/c\xff");
    }

    #[cfg(unix)]
    #[test]
    fn native_path_roundtrip() {
        let p = path_from_bytes(b"a\xffb/c");
        assert_eq!(path_bytes(&p), b"a\xffb/c");
    }
}

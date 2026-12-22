#![cfg(windows)]
#![doc = include_str!("../README.md")]
#![doc = r#"
## API reference

- [local] creates a [Local] client. [vread] and [vwrite] are one-shot helpers.
- [rooted_client] anchors path lookup to a directory.
- [VfsiExt] provides batch helpers, [ScalarExt] provides single-file methods and [Vfsi] exposes per-input operations.
- [WindowsBackend] manages paths and open handles. [WindowsIo] implements [DescriptorIo] for direct file access.
"#]
#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod native;
mod standalone;
pub use standalone::*;

mod backend;
mod copy;
mod directory;
mod removal;
mod root;
pub use backend::{DescriptorIo, Read, ReadInto, WindowsBackend, WindowsIo, Write};
pub use root::{backend, open_rooted_path, rooted_client};
pub use vfsi_core::{native_status, transport_kind};
pub use vfsi_sync::{FsClient, ScalarExt, Vfsi, VfsiExt, api};
/// Reusable client returned by [local] and [rooted_client].
pub type Local = FsClient<WindowsBackend<WindowsIo>>;
/// Create a client that accepts Windows process paths.
///
/// Keep this client for the lifetime of its handles. For one batch, use [vread] or [vwrite].
pub fn local() -> Local {
    FsClient::new(WindowsBackend::process(WindowsIo))
}

use std::fs::{self, File, Metadata};
use std::io;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};

impl WindowsIo {
    /// Read each process path independently into a new byte vector.
    pub fn vread_each(&self, paths: &[impl AsRef<Path>]) -> Vec<io::Result<Vec<u8>>> {
        paths.iter().map(fs::read).collect()
    }

    /// Create or overwrite each file independently. This does not flush to disk.
    pub fn vwrite_each(
        &self,
        entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
    ) -> Vec<io::Result<()>> {
        entries.iter().map(|(p, data)| fs::write(p, data)).collect()
    }

    /// Open one independent Windows handle per path for random access.
    pub fn vopen_each(&self, paths: &[impl AsRef<Path>]) -> Vec<io::Result<File>> {
        paths.iter().map(File::open).collect()
    }

    /// One positioned read per request. Short reads are valid. Windows updates
    /// the handle cursor, so do not interleave with sequential reads.
    pub fn vread_at_each(
        &self,
        requests: &mut [(&File, u64, &mut [u8])],
    ) -> Vec<io::Result<usize>> {
        requests
            .iter_mut()
            .map(|(f, offset, buf)| f.seek_read(buf, *offset))
            .collect()
    }

    /// Return metadata for each process path, following symbolic links.
    pub fn vattrs_each(&self, paths: &[impl AsRef<Path>]) -> Vec<io::Result<Metadata>> {
        paths.iter().map(fs::metadata).collect()
    }

    /// Return full entry paths in the order supplied by Windows.
    pub fn vlist_each(&self, dirs: &[impl AsRef<Path>]) -> Vec<io::Result<Vec<PathBuf>>> {
        dirs.iter()
            .map(|dir| {
                fs::read_dir(dir)?
                    .map(|e| e.map(|entry| entry.path()))
                    .collect()
            })
            .collect()
    }

    /// Remove files by process path and return one result per input.
    pub fn vremove_files_each(&self, paths: &[impl AsRef<Path>]) -> Vec<io::Result<()>> {
        paths.iter().map(fs::remove_file).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_and_positioned_reads() -> io::Result<()> {
        use vfsi_sync::{
            ReadOp, VfOffset,
            backend::{HandleBackend, VectorBackend},
        };
        let mut backend = WindowsBackend::process(WindowsIo);
        let file = backend.open_raw_impl(Path::new("Cargo.toml"), libc::O_RDONLY, 0)?;
        let read = |offset| ReadOp::new(file.clone(), offset, 2);
        let reads = [
            read(VfOffset::Cur),
            read(VfOffset::At(0)),
            read(VfOffset::Cur),
        ];
        let results = backend.vread_impl(&reads)?;
        assert_eq!(
            results
                .iter()
                .map(|r| r.as_ref().unwrap().offset)
                .collect::<Vec<_>>(),
            [0, 0, 2]
        );
        backend.close_impl(&file)?;
        assert!(backend.read_impl(&reads[0]).is_err());
        Ok(())
    }

    #[test]
    fn windows_contracts() {
        use vfsi_core::{FileOperand, VfPathBase, path};
        assert!(matches!(
            FileOperand::from_path(r"C:\folder"),
            FileOperand::Path {
                base: VfPathBase::Abs,
                ..
            }
        ));
        assert!(path::terminal_dot(Path::new(r"folder\..\")));
        assert!(path::requires_directory(Path::new(r"folder\")));
        let error = vfsi_core::internal::errors::file_too_large();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(vfsi_core::internal::errors::to_errno(&error), libc::EFBIG);
        assert!(api::AttrsOptions::new().follow_final_symlink());
    }

    #[test]
    fn ordered_native_io() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!(
            "vfsi-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root)?;
        let a = root.join("data-\u{6587}.txt");
        let b = root.join("empty");
        let client = local();
        client.vwrite(&[(&a, "abcdef"), (&b, "")]).unwrap();
        assert_eq!(
            client.vread(&[&a, &b]).unwrap(),
            [b"abcdef".to_vec(), vec![]]
        );
        let mixed = client.vread_each(&[&a, &root.join("missing"), &b]).unwrap();
        assert!(mixed[0].is_ok() && mixed[1].is_err() && mixed[2].is_ok());
        let backend = WindowsIo;
        for result in backend.vwrite_each(&[(&a, "abcdef"), (&b, "")]) {
            result?;
        }
        let reads = backend.vread_each(&[&a, &root.join("missing"), &b]);
        assert_eq!(reads.len(), 3);
        assert_eq!(reads[0].as_ref().unwrap(), b"abcdef");
        assert_eq!(
            reads[1].as_ref().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(reads[2].as_ref().unwrap().is_empty());
        let f = backend.vopen_each(&[&a]).pop().unwrap()?;
        let mut data = [0; 4];
        assert_eq!(
            backend
                .vread_at_each(&mut [(&f, 4, &mut data)])
                .pop()
                .unwrap()?,
            2
        );
        assert_eq!(&data[..2], b"ef");
        drop(f);
        assert_eq!(backend.vattrs_each(&[&a]).pop().unwrap()?.len(), 6);
        assert_eq!(backend.vlist_each(&[&root]).pop().unwrap()?.len(), 2);
        for result in backend.vremove_files_each(&[a, b]) {
            result?;
        }
        fs::remove_dir(root)
    }
}

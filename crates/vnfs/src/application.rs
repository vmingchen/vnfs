//! Concrete client implementations of the portable VFSI contracts.
use crate::{
    Attrs, DirectoryListing, IoResult, OpenOp, OpenedFile, ResourceLimits, Vfsi, WriteOutput,
};
use std::path::Path;
macro_rules! forward_native_operations {
    () => {
        fn vobject_handles_each(
            &self,
            targets: &[impl vfsi_core::AsTarget<Self::File>],
        ) -> vfsi_core::EachResult<vfsi_core::FsObjHandle> {
            self.inner
                .vobject_handles_projected_native(targets, Self::native_target)
        }
        fn vopen_handles_each_with(
            &self,
            handles: &[vfsi_core::FsObjHandle],
            options: vfsi_core::api::OpenOptions,
        ) -> vfsi_core::EachResult<Self::File> {
            self.reopen_objects(handles, options)
        }
        fn strict_child_attrs(
            &self,
            parent: &Path,
            name: &std::ffi::OsStr,
            fields: vfsi_core::api::Attributes,
        ) -> Option<IoResult<Attrs>> {
            self.inner.strict_child_attrs(parent, name, fields)
        }
    };
}

macro_rules! client_methods {
    ($client:ty, $receiver:path) => {
        client_methods!($client, $receiver, <$client>::vread_impl, $receiver);
    };
    ($client:ty, $receiver:path, $read:expr, $read_receiver:path) => {
        client_methods!(
            $client,
            $receiver,
            $read,
            $read_receiver,
            <$client>::write_partial_native,
            <$client>::write_complete,
            <$client>::vgetattrs_impl,
            $receiver
        );
    };
    ($client:ty, $receiver:path, $read:expr, $read_receiver:path,
     $partial:expr, $complete:expr, $attrs:expr, $write_receiver:path) => {
        vfsi_sync::__vfsi_client_methods!(
            $client,
            $receiver,
            $read,
            $read_receiver,
            $partial,
            $complete,
            $attrs,
            $write_receiver,
            <$client>::directory_page_batch_size;
            vrename_impl, vsymlink_impl, vreadlink_impl, vhardlink_impl,
            vstatfs_impl, vsetattrs_impl, limits_impl, vopen_impl,
            vclose_impl, vmkdir_impl, vcopy_impl, capabilities_impl
        );
    };
}

#[cfg(feature = "nfs")]
impl OpenedFile for crate::NfsFile {
    vfsi_sync::__vfsi_file_methods!(crate::NfsFile);
}
#[cfg(feature = "nfs")]
impl Vfsi for crate::NfsClient {
    fn rename_guard(&self, path: impl AsRef<Path>) -> IoResult<vfsi_core::api::RenameGuard> {
        self.inner.rename_guard(path)
    }

    forward_native_operations!();

    type File = crate::NfsFile;
    type Dir = crate::NfsDir;
    fn normalizes_symlink_targets_lexically(&self) -> bool {
        self.inner.normalizes_symlink_targets_lexically()
    }

    client_methods!(crate::NfsClient, std::convert::identity);
}

#[cfg(all(feature = "uring", target_os = "linux"))]
impl OpenedFile for crate::uring::UringFile {
    vfsi_sync::__vfsi_file_methods!(crate::uring::UringFile);
}
#[cfg(all(feature = "uring", target_os = "linux"))]
impl crate::OpenedDir for crate::uring::UringDir {
    vfsi_sync::__vfsi_file_methods!(crate::uring::UringDir);
}
#[cfg(all(feature = "uring", target_os = "linux"))]
impl Vfsi for crate::Uring {
    forward_native_operations!();

    fn check_transfer_mounts(
        &self,
        roots: &[vfsi_core::internal::TransferRoot<'_>],
        max_path_bytes: usize,
    ) -> vfsi_core::VResult<()> {
        self.inner.check_transfer_mounts(roots, max_path_bytes)
    }

    type File = crate::uring::UringFile;
    type Dir = crate::uring::UringDir;
    client_methods!(crate::Uring, std::convert::identity);
}

#[cfg(all(feature = "auto", target_os = "linux"))]
mod routed {
    use super::*;
    use vfsi_core::internal::ObservedObject;
    impl OpenedFile for crate::AutoFile {
        vfsi_sync::__vfsi_file_methods!(crate::AutoFile);
    }
    impl Vfsi for crate::Auto {
        fn vobject_handles_each(
            &self,
            targets: &[impl vfsi_core::AsTarget<Self::File>],
        ) -> vfsi_core::EachResult<vfsi_core::FsObjHandle> {
            self.capture_objects(targets)
        }
        fn vopen_handles_each_with(
            &self,
            handles: &[vfsi_core::FsObjHandle],
            options: vfsi_core::api::OpenOptions,
        ) -> vfsi_core::EachResult<Self::File> {
            self.reopen_objects(handles, options)
        }
        fn strict_child_attrs(
            &self,
            parent: &Path,
            name: &std::ffi::OsStr,
            fields: vfsi_core::api::Attributes,
        ) -> Option<IoResult<Attrs>> {
            self.strict_child_attrs_impl(parent, name, fields)
        }

        fn check_transfer_mounts(
            &self,
            roots: &[vfsi_core::internal::TransferRoot<'_>],
            max_path_bytes: usize,
        ) -> vfsi_core::VResult<()> {
            self.check_transfer_mounts_impl(roots, max_path_bytes)
        }

        fn same_object_namespace(&self, left: &Path, right: &Path) -> bool {
            self.same_object_namespace_impl(left, right)
        }

        fn compare_routed_objects(
            &self,
            pairs: &[(ObservedObject<'_>, ObservedObject<'_>)],
        ) -> Vec<IoResult<Option<bool>>> {
            self.compare_routed_objects_impl(pairs)
        }

        fn supports_regular_path_copies(&self, pairs: &[(&Path, &Path)]) -> Vec<bool> {
            self.supports_regular_path_copies_impl(pairs)
        }

        type File = crate::AutoFile;
        type Dir = crate::AutoDir;
        client_methods!(crate::Auto, std::convert::identity);
    }
}

#[cfg(all(feature = "posix", unix))]
impl Vfsi for crate::Posix {
    forward_native_operations!();

    fn check_transfer_mounts(
        &self,
        roots: &[vfsi_core::internal::TransferRoot<'_>],
        max_path_bytes: usize,
    ) -> vfsi_core::VResult<()> {
        self.inner.check_transfer_mounts(roots, max_path_bytes)
    }

    type File = crate::PosixFile;
    type Dir = crate::PosixDir;
    client_methods!(crate::Posix, std::convert::identity);
}
#[cfg(all(feature = "posix", unix))]
impl OpenedFile for crate::PosixFile {
    vfsi_sync::__vfsi_file_methods!(crate::PosixFile);
}

#[cfg(all(test, feature = "auto", target_os = "linux"))]
mod extension_tests;

#[cfg(feature = "nfs")]
impl crate::OpenedDir for crate::NfsDir {
    vfsi_sync::__vfsi_file_methods!(crate::NfsDir);
}
#[cfg(all(feature = "posix", unix))]
impl crate::OpenedDir for crate::PosixDir {
    vfsi_sync::__vfsi_file_methods!(crate::PosixDir);
}
#[cfg(all(feature = "auto", target_os = "linux"))]
impl crate::OpenedDir for crate::AutoDir {
    vfsi_sync::__vfsi_file_methods!(crate::AutoDir);
}

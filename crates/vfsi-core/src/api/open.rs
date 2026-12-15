use super::{OpenFlags, OpenOp};
use std::path::Path;

/// Reusable access flags and creation permissions for one or more files.
///
/// Use [`VfsiExt::open_with_options`](super::VfsiExt::open_with_options) for one
/// path or [`VfsiExt::open_files_with_options`](super::VfsiExt::open_files_with_options)
/// to apply the same settings to several paths. Each `with_` method returns a
/// copy, so options can be reused across calls and clients.
///
/// Select at least one of read, write or append before opening a file.
/// To start from existing flags, use [`Self::from_flags`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "configuration has no effect until used to open files"]
pub struct OpenOptions {
    flags: OpenFlags,
    mode: u32,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl From<OpenFlags> for OpenOptions {
    fn from(flags: OpenFlags) -> Self {
        Self::from_flags(flags)
    }
}

impl OpenOptions {
    /// Start with no access flags and creation mode `0o666`.
    pub const fn new() -> Self {
        Self::from_flags(OpenFlags::empty())
    }

    /// Use the supplied flags and the default creation mode.
    pub const fn from_flags(flags: OpenFlags) -> Self {
        Self { flags, mode: 0o666 }
    }

    /// The combined access and creation flags.
    pub const fn flags(self) -> OpenFlags {
        self.flags
    }

    /// Allow reading.
    pub fn with_read(mut self, enabled: bool) -> Self {
        self.flags.set(OpenFlags::READ, enabled);
        self
    }

    /// Whether [`OpenFlags::READ`] is set.
    pub const fn read(self) -> bool {
        self.flags.contains(OpenFlags::READ)
    }

    /// Allow writing without implicitly truncating the file.
    pub fn with_write(mut self, enabled: bool) -> Self {
        self.flags.set(OpenFlags::WRITE, enabled);
        self
    }

    /// Whether [`OpenFlags::WRITE`] is set.
    pub const fn write(self) -> bool {
        self.flags.contains(OpenFlags::WRITE)
    }

    /// Append writes at the end of the file.
    pub fn with_append(mut self, enabled: bool) -> Self {
        self.flags.set(OpenFlags::APPEND, enabled);
        self
    }

    /// Whether [`OpenFlags::APPEND`] is set.
    pub const fn append(self) -> bool {
        self.flags.contains(OpenFlags::APPEND)
    }

    /// Truncate an existing file when opening it for writing.
    pub fn with_truncate(mut self, enabled: bool) -> Self {
        self.flags.set(OpenFlags::TRUNCATE, enabled);
        self
    }

    /// Whether [`OpenFlags::TRUNCATE`] is set.
    pub const fn truncate(self) -> bool {
        self.flags.contains(OpenFlags::TRUNCATE)
    }

    /// Create the file if it is missing. Requires write or append access.
    pub fn with_create(mut self, enabled: bool) -> Self {
        self.flags.set(OpenFlags::CREATE, enabled);
        self
    }

    /// Whether [`OpenFlags::CREATE`] is set.
    pub const fn create(self) -> bool {
        self.flags.contains(OpenFlags::CREATE)
    }

    /// Require exclusive creation. Fails if the path already exists.
    pub fn with_create_new(mut self, enabled: bool) -> Self {
        self.flags.set(OpenFlags::CREATE_NEW, enabled);
        self
    }

    /// Whether [`OpenFlags::CREATE_NEW`] is set.
    pub const fn create_new(self) -> bool {
        self.flags.contains(OpenFlags::CREATE_NEW)
    }

    /// Request these Unix permission bits when creating a file, subject to the backend's umask.
    pub const fn with_mode(mut self, mode: u32) -> Self {
        self.mode = mode;
        self
    }

    /// Requested creation permissions.
    pub const fn mode(self) -> u32 {
        self.mode
    }

    pub(super) fn request(self, path: &Path) -> OpenOp<'_> {
        OpenOp::new(path, self.flags).mode(self.mode)
    }

    pub(super) fn create_or_truncate() -> Self {
        Self::from_flags(OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_reuse_preserves_flags_and_permissions() {
        let base = OpenOptions::default();
        assert_eq!(base.flags(), OpenFlags::empty());
        assert_eq!(base.mode(), 0o666);
        for bits in 0..=OpenFlags::all().bits() {
            let flags = OpenFlags::from_bits(bits).unwrap();
            let options = OpenOptions::from(flags).with_mode(0o640);
            assert_eq!(options.flags(), flags);
            assert_eq!(options.read(), flags.contains(OpenFlags::READ));
            assert_eq!(options.write(), flags.contains(OpenFlags::WRITE));
            assert_eq!(options.append(), flags.contains(OpenFlags::APPEND));
            assert_eq!(options.create(), flags.contains(OpenFlags::CREATE));
            assert_eq!(options.create_new(), flags.contains(OpenFlags::CREATE_NEW));
            assert_eq!(options.truncate(), flags.contains(OpenFlags::TRUNCATE));
            let reset = options
                .with_read(false)
                .with_write(false)
                .with_append(false)
                .with_create(false)
                .with_create_new(false)
                .with_truncate(false);
            assert_eq!(reset, base.with_mode(0o640));
            let request = options.request(Path::new("/path"));
            assert_eq!(request.flags(), flags);
            assert_eq!(request.creation_mode(), 0o640);
        }
    }
}

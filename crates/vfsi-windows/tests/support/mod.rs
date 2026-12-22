use std::{fs, io, path::PathBuf};
pub struct TempDir(pub PathBuf);
impl TempDir {
    pub fn new() -> io::Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "vfsi-list-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap()
        ));
        fs::create_dir(&dir)?;
        Ok(Self(dir))
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

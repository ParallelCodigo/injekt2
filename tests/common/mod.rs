use std::{
    fs,
    hash::{BuildHasher, RandomState},
    path::PathBuf,
};
pub struct Temp(pub PathBuf);
impl Temp {
    pub fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "injekt-{}-{:016x}",
            std::process::id(),
            RandomState::new().hash_one(0u8)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
    pub fn path(&self) -> PathBuf {
        self.0.join("store.dat")
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

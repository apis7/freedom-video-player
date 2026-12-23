//! Profile files on disk: `<PROFILE_DIR>/<sha256>.free`, content-addressed and
//! immutable. Writes go to a temp file in the same directory, then rename.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rand::RngCore;

/// Lock stripes for [`ProfileStore::lock`]: picked by the sha's first two hex digits.
const LOCK_STRIPES: usize = 256;

#[derive(Clone)]
pub struct ProfileStore {
    dir: PathBuf,
    locks: Arc<[tokio::sync::Mutex<()>]>,
}

/// A stored file's name is exactly 64 lower-case hex digits.
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl ProfileStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let locks = (0..LOCK_STRIPES).map(|_| tokio::sync::Mutex::new(())).collect();
        ProfileStore { dir: dir.into(), locks }
    }

    /// Process-wide lock for one file hash. Hold it around "write the file,
    /// then commit the row that uses it" (upload) and around "is any live row
    /// using it? then delete the file" (removal), so a removal can't delete a
    /// file that an upload of the same content found already there and is
    /// about to commit. Not re-entrant: never call a locking helper while holding it.
    pub async fn lock(&self, sha: &str) -> tokio::sync::MutexGuard<'_, ()> {
        let i = sha.get(..2).and_then(|p| usize::from_str_radix(p, 16).ok()).unwrap_or(0);
        self.locks[i % LOCK_STRIPES].lock().await
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, sha: &str) -> std::io::Result<PathBuf> {
        if !is_sha256_hex(sha) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a sha256"));
        }
        Ok(self.dir.join(format!("{sha}.free")))
    }

    /// Create the directory if needed and prove we can write to it. Called at start-up.
    pub fn ensure_writable(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let probe = self.dir.join(format!(".write-test-{}", rand::random::<u64>()));
        std::fs::write(&probe, b"ok")?;
        std::fs::remove_file(&probe)
    }

    /// Store `bytes` under `sha`. A file already there has the same content
    /// (same hash), so it's left alone.
    pub async fn put(&self, sha: &str, bytes: &[u8]) -> std::io::Result<()> {
        let path = self.path(sha)?;
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Ok(());
        }
        let mut rnd = [0u8; 8];
        rand::rngs::OsRng.fill_bytes(&mut rnd);
        let tmp = self.dir.join(format!(".{sha}.{}.tmp", hex::encode(rnd)));
        let res = async {
            tokio::fs::write(&tmp, bytes).await?;
            tokio::fs::rename(&tmp, &path).await
        }
        .await;
        if res.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        res
    }

    pub async fn get(&self, sha: &str) -> std::io::Result<Vec<u8>> {
        tokio::fs::read(self.path(sha)?).await
    }

    /// Delete a stored file. Missing is fine.
    pub async fn remove(&self, sha: &str) -> std::io::Result<()> {
        match tokio::fs::remove_file(self.path(sha)?).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_names() {
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(!is_sha256_hex(&"A".repeat(64)));
        assert!(!is_sha256_hex(&"a".repeat(63)));
        assert!(!is_sha256_hex(&format!("../{}", "a".repeat(61))));
    }

    #[tokio::test]
    async fn put_get_remove() {
        let dir = std::env::temp_dir().join(format!("fvp-hub-store-{}", rand::random::<u64>()));
        let s = ProfileStore::new(&dir);
        s.ensure_writable().unwrap();
        let sha = "0".repeat(64);
        s.put(&sha, b"hello").await.unwrap();
        s.put(&sha, b"hello").await.unwrap();
        assert_eq!(s.get(&sha).await.unwrap(), b"hello");
        // no temp files left behind
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        s.remove(&sha).await.unwrap();
        s.remove(&sha).await.unwrap();
        assert!(s.get(&sha).await.is_err());
        assert!(s.get("../etc/passwd").await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn lock_serialises_the_same_sha_only() {
        let s = ProfileStore::new(std::env::temp_dir());
        let a = "ab".repeat(32);
        let b = "cd".repeat(32);
        let held = s.lock(&a).await;
        // Same sha (and so same stripe): has to wait.
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), s.lock(&a)).await.is_err());
        // Another sha on another stripe: free.
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), s.lock(&b)).await.is_ok());
        drop(held);
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), s.lock(&a)).await.is_ok());
        // Clones share the locks.
        let c = s.clone();
        let _held = s.lock(&a).await;
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), c.lock(&a)).await.is_err());
    }
}

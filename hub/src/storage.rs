//! Profile files on disk: `<PROFILE_DIR>/<sha256>.free`, content-addressed and
//! immutable. Writes go to a temp file in the same directory, then rename.

use std::path::{Path, PathBuf};

use rand::RngCore;

#[derive(Clone)]
pub struct ProfileStore {
    dir: PathBuf,
}

/// A stored file's name is exactly 64 lower-case hex digits.
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl ProfileStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        ProfileStore { dir: dir.into() }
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
}

//! Named server secrets, one owner-only file each under the state directory.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub struct SecretStore {
    directory: PathBuf,
}

impl SecretStore {
    pub fn open(directory: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        Ok(Self { directory })
    }

    fn path(&self, name: &str) -> io::Result<PathBuf> {
        if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a secret name cannot contain a path separator",
            ));
        }
        Ok(self.directory.join(format!("{name}.bin")))
    }

    /// Returns the secret, creating it from the system's random source on first
    /// use. Two processes racing to create it both end up with the same bytes.
    pub fn get_or_create_random(&self, name: &str, length: usize) -> io::Result<Vec<u8>> {
        let path = self.path(name)?;
        if let Some(existing) = read_if_present(&path)? {
            return Ok(existing);
        }

        let mut bytes = vec![0u8; length];
        getrandom::fill(&mut bytes).map_err(io::Error::other)?;
        let temporary = self
            .directory
            .join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);

        // A hard link fails if the name exists, so the first writer wins and
        // nobody overwrites a key that tokens were already signed with.
        let linked = fs::hard_link(&temporary, &path);
        let _ = fs::remove_file(&temporary);
        match linked {
            Ok(()) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_if_present(&path)?
                .ok_or_else(|| io::Error::other("secret vanished while it was being created")),
            Err(error) => Err(error),
        }
    }
}

fn read_if_present(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_is_created_once_and_kept_private() {
        let home = tempfile::tempdir().unwrap();
        let store = SecretStore::open(home.path().join("secrets")).unwrap();

        let first = store
            .get_or_create_random("server-signing-key", 32)
            .unwrap();
        let second = store
            .get_or_create_random("server-signing-key", 32)
            .unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(first, second);
        assert_ne!(first, vec![0u8; 32]);

        let file = home.path().join("secrets/server-signing-key.bin");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let directory = fs::metadata(home.path().join("secrets")).unwrap();
        assert_eq!(directory.permissions().mode() & 0o777, 0o700);
        assert_eq!(
            fs::read_dir(home.path().join("secrets")).unwrap().count(),
            1
        );

        assert!(store.get_or_create_random("../escape", 32).is_err());
    }
}

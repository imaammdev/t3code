//! Named server secrets, one owner-only file each under the state directory.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
        if name.is_empty() || name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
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
        match self.create(name, &bytes) {
            Ok(()) => Ok(bytes),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_if_present(&path)?
                .ok_or_else(|| io::Error::other("secret vanished while it was being created")),
            Err(error) => Err(error),
        }
    }

    pub fn get(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        read_if_present(&self.path(name)?)
    }

    /// Writes a secret, replacing the one of that name.
    pub fn set(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.path(name)?;
        let temporary = self
            .directory
            .join(format!("{name}.bin.{}.tmp", uuid::Uuid::new_v4()));
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| file.write_all(bytes))
            .and_then(|()| fs::rename(&temporary, &path));
        let _ = fs::remove_file(&temporary);
        written
    }

    pub fn remove(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.path(name)?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Writes a secret that must not exist yet. Of several writers one wins,
    /// and the rest get `AlreadyExists`.
    pub fn create(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.path(name)?;
        let temporary = self
            .directory
            .join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| {
                file.write_all(bytes)?;
                file.sync_all()
            })
            // A hard link fails if the name exists, so nobody overwrites a key
            // that tokens were already signed with.
            .and_then(|()| fs::hard_link(&temporary, &path));
        let _ = fs::remove_file(&temporary);
        written
    }

    /// Removes secrets whose name starts with one of `prefixes` and that were
    /// written before `cutoff`.
    pub fn prune(&self, prefixes: &[String], cutoff: SystemTime) -> io::Result<()> {
        let mut outcome = Ok(());
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let listed =
                name.ends_with(".bin") && prefixes.iter().any(|prefix| name.starts_with(&**prefix));
            let written = entry.metadata().and_then(|file| file.modified());
            if listed && written.is_ok_and(|written| written < cutoff) {
                match fs::remove_file(entry.path()) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => outcome = Err(error),
                    _ => {}
                }
            }
        }
        outcome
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

    #[test]
    fn only_old_markers_are_pruned() {
        let home = tempfile::tempdir().unwrap();
        let store = SecretStore::open(home.path().to_owned()).unwrap();
        for name in ["marker-1", "marker-2", "key"] {
            store.create(name, b"x").unwrap();
        }
        let error = store.create("key", b"y").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        let old = SystemTime::now() - std::time::Duration::from_secs(60);
        for name in ["marker-1", "key"] {
            let file = fs::File::options()
                .write(true)
                .open(home.path().join(format!("{name}.bin")));
            file.unwrap().set_modified(old).unwrap();
        }
        let cutoff = SystemTime::now() - std::time::Duration::from_secs(30);
        store.prune(&["marker-".into()], cutoff).unwrap();
        let mut left: Vec<_> = fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["key.bin", "marker-2.bin"]);
    }
}

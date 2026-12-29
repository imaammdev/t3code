//! Replaces a file whole: a reader sees the old text or the new one, and a
//! crash leaves one of them.

use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const MOST_LINKS: usize = 40;

/// The file that `path` stands for once its links are followed, so that a write
/// keeps the links. It need not exist.
pub fn resolve_links(path: &Path) -> io::Result<PathBuf> {
    let mut current = std::path::absolute(path)?;
    for _ in 0..=MOST_LINKS {
        let link = match fs::read_link(&current) {
            Ok(link) => link,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                ) =>
            {
                return Ok(current);
            }
            Err(error) => return Err(error),
        };
        // `..` leaves the folder the link really is in, not the one it is named by.
        let folder = current.parent().unwrap_or(Path::new("/"));
        let folder = match fs::canonicalize(folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => folder.to_owned(),
            folder => folder?,
        };
        current = folder;
        for part in link.components() {
            match part {
                Component::ParentDir => {
                    current = fs::canonicalize(&current)?;
                    current.pop();
                }
                Component::CurDir => {}
                part => current.push(part),
            }
        }
    }
    Err(io::Error::other("Too many levels of symbolic links"))
}

/// Writes `contents`, keeping the mode of the file replaced; a new one is for
/// its owner only.
pub fn write(path: &Path, contents: &str) -> io::Result<()> {
    let target = resolve_links(path)?;
    let folder = target.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(folder)?;
    let own = folder.join(format!("t3-write-{}", uuid::Uuid::new_v4().simple()));
    fs::DirBuilder::new().mode(0o700).create(&own)?;
    let written = (|| {
        let temporary = own.join("contents.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(contents.as_bytes())?;
        let mode = match fs::metadata(&target) {
            Ok(replaced) => replaced.permissions().mode() & 0o777,
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0o600,
            Err(error) => return Err(error),
        };
        // Not when it is opened, because the umask would narrow it.
        file.set_permissions(Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&temporary, &target)
    })();
    if let Err(error) = fs::remove_dir_all(&own) {
        eprintln!("{}: {error}", own.display());
    }
    written?;
    // The file is replaced already, so a failure here must not undo what goes with it.
    if let Err(error) = File::open(folder).and_then(|folder| folder.sync_all()) {
        eprintln!("{}: {error}", folder.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_write_keeps_the_mode_and_the_link() {
        let home = tempfile::tempdir().unwrap();
        let linked = home.path().join("dotfiles/settings.json");
        let path = home.path().join("settings.json");
        fs::create_dir(home.path().join("dotfiles")).unwrap();
        std::os::unix::fs::symlink("dotfiles/settings.json", &path).unwrap();
        write(&path, "one").unwrap();
        assert_eq!(mode(&linked), 0o600);
        fs::set_permissions(&linked, Permissions::from_mode(0o644)).unwrap();
        write(&path, "two").unwrap();
        assert_eq!(fs::read_to_string(&linked).unwrap(), "two");
        assert_eq!(mode(&linked), 0o644);
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
        assert_eq!(
            fs::read_dir(home.path().join("dotfiles")).unwrap().count(),
            1
        );
    }

    #[test]
    fn links_in_a_circle_are_refused() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("a");
        std::os::unix::fs::symlink("b", &path).unwrap();
        std::os::unix::fs::symlink("a", home.path().join("b")).unwrap();
        assert!(write(&path, "x").is_err());
    }
}

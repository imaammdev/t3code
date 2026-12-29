//! Notices edits to a file made outside the server.
//!
//! The file is looked at, not subscribed to. One look costs a few microseconds
//! and works alike for links, replaced folders and files written in place.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const EVERY: Duration = Duration::from_millis(200);
/// An editor may write a file in steps, so it is read once it has settled.
const SETTLE: Duration = Duration::from_millis(100);

/// What changes whenever the file does; `None` while there is none.
type Look = Option<(u64, u64, u64, i64, i64)>;

pub fn look(path: &Path) -> Look {
    let file = std::fs::metadata(path).ok()?;
    Some((
        file.dev(),
        file.ino(),
        file.size(),
        file.ctime(),
        file.ctime_nsec(),
    ))
}

/// Runs `changed` after each change to `path` since it looked as `seen`.
pub async fn forever(path: PathBuf, mut seen: Look, changed: Arc<dyn Fn() + Send + Sync>) {
    loop {
        tokio::time::sleep(EVERY).await;
        let mut now = look(&path);
        if now == seen {
            continue;
        }
        while now != seen {
            seen = now;
            tokio::time::sleep(SETTLE).await;
            now = look(&path);
        }
        let changed = changed.clone();
        if let Err(panic) = tokio::task::spawn_blocking(move || changed()).await {
            eprintln!("{}: {panic}", path.display());
        }
    }
}

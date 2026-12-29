//! One server writes to a state directory at a time, shown by a lock that lasts
//! as long as the server. The original takes the same one.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use rusqlite::Connection;

pub struct Ownership {
    path: PathBuf,
    held: Mutex<Option<Connection>>,
}

#[derive(Debug)]
pub enum NotOwned {
    AnotherServer,
    Database(rusqlite::Error),
}

impl std::fmt::Display for NotOwned {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AnotherServer => out.write_str(
                "Another T3 Code server is using this data directory, so this one cannot save changes.",
            ),
            Self::Database(error) => error.fmt(out),
        }
    }
}

impl From<rusqlite::Error> for NotOwned {
    fn from(error: rusqlite::Error) -> Self {
        match error.sqlite_error_code() {
            Some(rusqlite::ErrorCode::DatabaseBusy) => Self::AnotherServer,
            _ => Self::Database(error),
        }
    }
}

impl Ownership {
    pub fn of(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("server-owner.sqlite"),
            held: Mutex::new(None),
        }
    }

    /// Takes the directory, if this server has not already. Before every write.
    pub fn take(&self) -> Result<(), NotOwned> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if held.is_none() {
            let lock = Connection::open(&self.path)?;
            // The original's own wait, for a launcher that looks at the lock.
            lock.busy_timeout(Duration::from_millis(250))?;
            lock.execute_batch("BEGIN EXCLUSIVE")?;
            *held = Some(lock);
        }
        Ok(())
    }
}

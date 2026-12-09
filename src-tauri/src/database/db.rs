use crate::database::{import, repo};
use anyhow::{anyhow, bail, Context, Result};
use log::{info, warn};
use rusqlite::{Connection, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The app's single database connection.
pub struct Db(Mutex<Connection>);

impl Db {
    /// Opens the database in the app data directory, creating or upgrading it,
    /// and brings in data from the old JSON files the first time.
    pub fn open() -> Result<Self> {
        let dir = data_dir()?;
        std::fs::create_dir_all(&dir).context("Failed to create data directory")?;
        restrict(&dir, 0o700)?;

        let path = dir.join("mailfleet.db");
        let mut conn = open(&path)?;
        restrict(&path, 0o600)?;

        if let Some(report) = import::import_legacy_json(&mut conn, &dir)? {
            info!("Imported legacy JSON data: {report:?}");
        }
        if let Err(e) = import::archive_legacy_json(&dir) {
            warn!("Could not archive legacy JSON files: {e:#}");
        }
        // Nothing is sending at startup, so a campaign still marked Sending
        // was interrupted. Pause it; the user decides when to resume.
        let interrupted = repo::pause_interrupted_sends(&conn)?;
        if interrupted > 0 {
            warn!("Paused {interrupted} campaign(s) interrupted mid-send");
        }
        Ok(Self(Mutex::new(conn)))
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        setup(&mut conn)?;
        Ok(Self(Mutex::new(conn)))
    }

    /// Runs `f` in a transaction that commits if it returns `Ok`. `f` is
    /// synchronous, so the connection is never held across an await.
    pub fn with<R>(&self, f: impl FnOnce(&Connection) -> Result<R>) -> Result<R> {
        let mut conn = self
            .0
            .lock()
            .map_err(|_| anyhow!("Database lock poisoned"))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }
}

fn data_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("MAILFLEET_DATA_DIR") {
        return Ok(PathBuf::from(dir));
    }
    Ok(dirs::data_dir()
        .context("Could not find data directory")?
        .join("mailfleet")
        .join("data"))
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("Failed to set permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

const MIGRATIONS: &[&str] = &[
    include_str!("migrations/0001_initial.sql"),
    include_str!("migrations/0002_remove_agent.sql"),
    include_str!("migrations/0003_send_queue.sql"),
];

pub fn open(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)
        .with_context(|| format!("Failed to open database at {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    setup(&mut conn)?;
    Ok(conn)
}

pub fn setup(conn: &mut Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate(conn)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let current: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let latest = MIGRATIONS.len() as u32;
    if current > latest {
        bail!("Database schema version {current} is newer than this build supports ({latest})");
    }

    for (index, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let version = index as u32 + 1;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(sql)
            .with_context(|| format!("Migration {version} failed"))?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_version(conn: &Connection) -> u32 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn migrates_a_fresh_database_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        setup(&mut conn).unwrap();
        assert_eq!(user_version(&conn), MIGRATIONS.len() as u32);

        setup(&mut conn).unwrap();
        assert_eq!(user_version(&conn), MIGRATIONS.len() as u32);

        let violations: u32 = conn
            .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(violations, 0);
    }

    #[test]
    fn refuses_a_database_from_a_newer_build() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", MIGRATIONS.len() as u32 + 1)
            .unwrap();
        assert!(setup(&mut conn).is_err());
    }

    #[test]
    fn enforces_foreign_keys() {
        let mut conn = Connection::open_in_memory().unwrap();
        setup(&mut conn).unwrap();
        let result = conn.execute(
            "INSERT INTO list_memberships (list_id, contact_id, added_at) VALUES ('x', 'y', 'z')",
            [],
        );
        assert!(result.is_err());
    }

    #[test]
    fn opens_a_file_database_in_wal_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailfleet.db");
        let conn = open(&path).unwrap();
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        drop(conn);

        let conn = open(&path).unwrap();
        assert_eq!(user_version(&conn), MIGRATIONS.len() as u32);
    }
}

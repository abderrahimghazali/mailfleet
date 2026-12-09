use anyhow::{bail, Context, Result};
use rusqlite::{Connection, TransactionBehavior};
use std::path::Path;

const MIGRATIONS: &[&str] = &[include_str!("migrations/0001_initial.sql")];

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

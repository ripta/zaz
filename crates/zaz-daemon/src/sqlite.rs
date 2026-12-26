//! SQLite steps shared by the daemon's on-disk databases.
//!
//! Each database words its own errors, so these return [`rusqlite::Error`] as it came.

use std::time::{Duration, Instant};

use rusqlite::{Connection, Transaction, TransactionBehavior};

/// Switch `conn` to WAL and return the journal mode now in effect.
///
/// Switching a rollback-mode file to WAL rewrites the version bytes in the database header. The
/// switch first opens a read transaction, then upgrades it to a write transaction. When another
/// connection holds the write lock at that upgrade, SQLite returns `SQLITE_BUSY` at once and
/// never calls the busy handler, because waiting while holding a read transaction could deadlock.
/// The busy timeout therefore does not cover this call. Only the first opener of a fresh file
/// does the switch, since WAL persists in the file. A loser retries until `budget` passes and
/// rereads the mode each time, so it stops as soon as the winner's switch is visible.
pub(crate) fn switch_to_wal(conn: &Connection, budget: Duration) -> rusqlite::Result<String> {
    const RETRY_PAUSE: Duration = Duration::from_millis(2);

    let deadline = Instant::now() + budget;
    loop {
        let attempt = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get::<_, String>(0));
        match attempt {
            Err(e) if is_busy(&e) && Instant::now() < deadline => {
                std::thread::sleep(RETRY_PAUSE);
            }
            other => return other,
        }
    }
}

pub(crate) fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(f, _)
            if f.code == rusqlite::ErrorCode::DatabaseBusy
                || f.code == rusqlite::ErrorCode::DatabaseLocked
    )
}

pub(crate) fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map((), |row| row.get::<_, String>(1))?;

    for name in names {
        if name? == column {
            return Ok(true);
        }
    }

    Ok(false)
}

/// Take the write lock of `conn` for a transaction.
pub(crate) fn begin_immediate(conn: &Connection) -> rusqlite::Result<Transaction<'_>> {
    Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
}

pub(crate) fn read_user_version(conn: &Connection) -> rusqlite::Result<i32> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
}

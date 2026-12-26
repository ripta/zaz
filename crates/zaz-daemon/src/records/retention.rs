//! What bounds a store, and what removes the stores of configs that are gone.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use super::store::{config_path_of, lock_file, lock_path, Hold, CURRENT_VERSION};
use super::Limits;
use crate::sqlite;
use crate::time::EpochMillis;

/// The kinds a count bound applies to. A newer build's kind is bounded by size alone, so that an
/// older build never evicts it to bound rows it cannot read.
const COUNTED_KINDS: &str = "('task', 'group', 'service')";

/// Whether a row is a service's crash restart. Those have a bound of their own, so a service that
/// crashes in a loop does not push out the lifetimes someone asked for.
const CRASH_RESTART: &str = "(kind = 'service' AND ifnull(trigger_kind, '') = 'crash_restart')";

/// Roughly what a row takes in the file beyond its text.
const ROW_OVERHEAD: u64 = 64;

/// The bytes a row holds, as eviction weighs it.
const ROW_BYTES: &str = "(64
    + length(CAST(group_name AS BLOB))
    + length(CAST(name AS BLOB))
    + ifnull(length(CAST(command AS BLOB)), 0)
    + ifnull(length(CAST(end_text AS BLOB)), 0)
    + ifnull(length(CAST(spawned AS BLOB)), 0))";

/// Delete one batch of what is over the bounds. `true` means that something was deleted, so there
/// may be more.
///
/// One batch is one short write transaction, well under another writer's busy timeout.
pub(super) fn trim_step(conn: &Connection, limits: &Limits) -> rusqlite::Result<bool> {
    Ok(trim_count(conn, limits)? || trim_size(conn, limits)?)
}

fn trim_count(conn: &Connection, limits: &Limits) -> rusqlite::Result<bool> {
    let over = conn
        .query_row(
            &format!(
                "SELECT kind, group_name, name, {CRASH_RESTART} AS crashed, COUNT(*) FROM records
                 WHERE kind IN {COUNTED_KINDS}
                 GROUP BY kind, group_name, name, crashed
                 HAVING COUNT(*) > CASE WHEN crashed THEN ?2 ELSE ?1 END LIMIT 1"
            ),
            [
                limits.records_per_process,
                limits.crash_restarts_per_process,
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, u64>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((kind, group, name, crashed, count)) = over else {
        return Ok(false);
    };

    let bound = if crashed {
        limits.crash_restarts_per_process
    } else {
        limits.records_per_process
    };
    let excess = (count - bound).min(limits.delete_batch as u64);
    let deleted = conn.execute(
        &format!(
            "DELETE FROM records WHERE id IN (SELECT id FROM records
                 WHERE kind = ?1 AND group_name = ?2 AND name = ?3 AND {CRASH_RESTART} = ?4
                 ORDER BY id LIMIT ?5)"
        ),
        params![kind, group, name, crashed, excess],
    )?;

    Ok(deleted > 0)
}

/// The bytes of the pages in use. Deleting rows frees pages for reuse and leaves the file as long.
pub(super) fn used_bytes(conn: &Connection) -> rusqlite::Result<u64> {
    let pragma = |name: &str| conn.pragma_query_value(None, name, |row| row.get::<_, u64>(0));

    Ok(pragma("page_count")?.saturating_sub(pragma("freelist_count")?) * pragma("page_size")?)
}

/// Evict the oldest records of the process that holds the most bytes, so that what a busy process
/// leaves behind never pushes out a rarely run one.
fn trim_size(conn: &Connection, limits: &Limits) -> rusqlite::Result<bool> {
    let used = used_bytes(conn)?;
    if used <= limits.max_bytes {
        return Ok(false);
    }

    let mut heaviest = conn.prepare_cached(&format!(
        "SELECT kind, group_name, name, SUM({ROW_BYTES}) AS total FROM records
         GROUP BY kind, group_name, name ORDER BY total DESC LIMIT 2"
    ))?;
    let mut totals = heaviest
        .query_map((), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, u64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter();
    let Some((kind, group, name, total)) = totals.next() else {
        return Ok(false);
    };
    let next = totals.next().map_or(0, |(_, _, _, total)| total);

    // Down to the next heaviest, but never past the overshoot. Processes of about one weight would
    // otherwise trade places a row at a time, so a small share of the heaviest is the least taken.
    let least = (total / 8).min(limits.max_bytes / 64);
    let wanted = (used - limits.max_bytes).min((total - next).max(least));

    let mut oldest = conn.prepare_cached(&format!(
        "SELECT id, {ROW_BYTES} FROM records
         WHERE kind = ?1 AND group_name = ?2 AND name = ?3 ORDER BY id LIMIT ?4"
    ))?;
    let mut rows = oldest.query(params![kind, group, name, limits.delete_batch as u64])?;
    let mut taken = 0;
    let mut last = None;

    while let Some(row) = rows.next()? {
        last = Some(row.get::<_, i64>(0)?);
        taken += row.get::<_, u64>(1)?.max(ROW_OVERHEAD);
        if taken >= wanted {
            break;
        }
    }

    let Some(last) = last else {
        return Ok(false);
    };
    let deleted = conn.execute(
        "DELETE FROM records WHERE kind = ?1 AND group_name = ?2 AND name = ?3 AND id <= ?4",
        params![kind, group, name, last],
    )?;

    Ok(deleted > 0)
}

/// The stores beside `own`.
pub(super) fn siblings(own: &Path) -> Vec<PathBuf> {
    let Some(entries) = own.parent().and_then(|dir| std::fs::read_dir(dir).ok()) else {
        return Vec::new();
    };

    entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "db") && path != own)
        .collect()
}

/// Delete the store at `path` when the config it belongs to is gone and it has not been written to
/// for `age`. Anything that leaves that in doubt keeps the store.
pub(super) fn sweep(path: &Path, now: EpochMillis, age: Duration) {
    // The exclusive lock means no process has the store open, and keeps any from opening it until
    // its files are gone.
    let Ok(_lock) = lock_file(&lock_path(path), Hold::Exclusive, false, Duration::ZERO) else {
        return;
    };

    if !is_abandoned(path, now, age) {
        return;
    }

    let with_suffix = |suffix: &str| {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };

    // The lock file goes last, so a sweep that is cut off is finished by a later one.
    for file in [
        with_suffix("-wal"),
        with_suffix("-shm"),
        path.to_path_buf(),
        lock_path(path),
    ] {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::debug!(path = %file.display(), error = %e, "cannot remove an old record store");
                return;
            }
        }
    }
}

fn is_abandoned(path: &Path, now: EpochMillis, age: Duration) -> bool {
    let Ok(conn) = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE) else {
        return false;
    };
    // A database that some other program holds is left for a later sweep, rather than waited for.
    if conn.busy_timeout(Duration::ZERO).is_err() {
        return false;
    }
    if !matches!(sqlite::read_user_version(&conn), Ok(version) if version <= CURRENT_VERSION) {
        return false;
    }

    let Some(config) = config_path_of(&conn) else {
        return false;
    };
    let gone =
        matches!(std::fs::metadata(config), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if !gone {
        return false;
    }

    let newest = conn.query_row("SELECT MAX(finished_ms) FROM records", (), |row| {
        row.get::<_, Option<i64>>(0)
    });
    let age_ms = u64::try_from(age.as_millis()).unwrap_or(u64::MAX);

    match newest {
        Ok(None) => true,
        // A finish in the future has no age, so it never counts as old.
        Ok(Some(finished)) => {
            let finished = EpochMillis::from_millis(u64::try_from(finished).unwrap_or(0));
            finished.age_ms_at(now) > age_ms
        }
        Err(_) => false,
    }
}

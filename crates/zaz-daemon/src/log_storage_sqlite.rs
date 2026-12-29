//! SQLite-backed log storage.
//!
//! This module owns the persistent backend's open / pragma / migrate
//! lifecycle plus the data-plane operations the daemon's API surface
//! already speaks: batched inserts as one SQLite transaction, paged
//! queries that mirror the in-memory store's filter and pagination
//! semantics, aggregate stats, clear / clear-process, and a `flush_now`
//! that issues `PRAGMA wal_checkpoint(TRUNCATE)` so cold open stays
//! fast and the `.sqlite3` file is copy-safe after a clean shutdown.
//!
//! The hybrid hot-buffer / SQLite runtime composes this backend with
//! the in-memory [`LogStore`]; see [`db_path_for_config`] for the
//! XDG-state path the daemon resolves at startup.
//!
//! [`LogStorage`]: crate::log_storage::LogStorage
//! [`LogStore`]: crate::log_store::LogStore

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::types::Value;
use rusqlite::Connection;

use crate::api::{LogLine, LogSource, NumberedLine, OutputKind};
use crate::error::LogStorageError;
use crate::log_storage::{
    page_anchors_at_before, LogQuery, LogQueryResult, LogStorage, LogStorageStats, NumberedPage,
    NumberedRead,
};
use crate::sqlite;
use crate::state_dir::state_dir_base;

/// Latest schema version this build understands.
///
/// `user_version` counts only the changes an older build must refuse, such as a rewrite of a
/// table or a column an older INSERT would break. A column with a default that older builds may
/// ignore does not bump it. [`migrate`] adds such a column at open, by detection, so a database a
/// newer build has touched stays open to an older daemon and an older `zaz task`.
pub const CURRENT_SCHEMA_VERSION: i32 = 1;

/// Busy-timeout applied to every connection. Tolerates short read
/// contention from the API path while keeping shutdown responsive.
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Maximum rows deleted per pass when pruning for the size budget.
/// The size sweep loops until the logical data size is under the
/// configured limit; chunking keeps any single statement's lock
/// window bounded so concurrent reads stay responsive.
const RETENTION_CHUNK: i64 = 1_000;

/// Persistent retention limits applied by `enforce_retention`.
///
/// Both limits are enforced together: the per-process sweep deletes
/// oldest rows for any process whose persisted row count exceeds
/// `max_lines_per_process`, then the size sweep deletes oldest rows
/// globally until the logical data size (excluding freelist pages)
/// is under `max_size_bytes`. The sweep never issues `VACUUM` or
/// `wal_checkpoint`, so the on-disk file settles near the budget
/// while subsequent inserts reuse freed pages.
#[derive(Debug, Clone, Copy)]
pub struct RetentionPolicy {
    /// Maximum logical data bytes the persisted log set may occupy.
    /// Computed as `(page_count - freelist_count) * page_size`.
    pub max_size_bytes: usize,
    /// Maximum rows retained per process.
    pub max_lines_per_process: usize,
}

/// SQLite-backed log storage.
///
/// Owns the open / migrate lifecycle, the data-plane methods that mirror the
/// in-memory store's filter and pagination semantics, and the shutdown
/// checkpoint. The hybrid runtime in [`crate::log_store::LogStore`] composes
/// this backend with the in-memory hot buffer.
pub struct SqliteLogStorage {
    conn: Connection,
    policy: Option<RetentionPolicy>,

    /// Runs between the count and the select of a follow read, so a test can commit a write there.
    #[cfg(test)]
    between_reads: Option<Box<dyn Fn() + Send>>,
}

impl SqliteLogStorage {
    /// Open or create a SQLite log database at `path`.
    ///
    /// Creates the parent directory if it does not yet exist, applies
    /// the WAL / `synchronous = NORMAL` / busy-timeout pragmas, and
    /// dispatches forward `user_version` migrations.
    pub fn open(path: &Path) -> Result<Self, LogStorageError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    LogStorageError::Open(format!("create parent {}: {e}", parent.display()))
                })?;
            }
        }
        let conn = Connection::open(path)
            .map_err(|e| LogStorageError::Open(format!("open {}: {e}", path.display())))?;
        apply_pragmas(&conn)?;
        migrate(&conn, path)?;
        Ok(Self {
            conn,
            policy: None,
            #[cfg(test)]
            between_reads: None,
        })
    }

    /// Open an in-memory SQLite database with the same lifecycle as
    /// [`open`](Self::open). Useful for tests; WAL does not stick on
    /// `:memory:` so the journal-mode check tolerates `memory` here.
    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, LogStorageError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| LogStorageError::Open(format!("open in-memory: {e}")))?;
        apply_pragmas(&conn)?;
        migrate(&conn, Path::new(":memory:"))?;
        Ok(Self {
            conn,
            policy: None,
            #[cfg(test)]
            between_reads: None,
        })
    }

    /// Attach a retention policy. Without a policy, `enforce_retention`
    /// is a no-op so the SQLite backend keeps the original "seam wired,
    /// no behavior" contract from phase 27.
    pub fn with_retention(mut self, policy: RetentionPolicy) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Insert a batch of log lines inside a single SQLite transaction.
    ///
    /// Empty batches return without touching the database. Any error
    /// during prepare, execute, or commit rolls the transaction back
    /// atomically; partial writes never leak.
    pub fn push_batch(&mut self, logs: Vec<LogLine>) -> Result<(), LogStorageError> {
        self.insert_lines(&logs).map_err(|failure| failure.error)
    }

    /// Insert `logs` in one transaction, and say which line made it fail when the line is at
    /// fault.
    ///
    /// A constraint or size failure on one insert belongs to that line, so `bad_line` names it.
    /// Every other failure, such as a busy or read-only database, belongs to the database.
    pub(crate) fn insert_lines(&mut self, logs: &[LogLine]) -> Result<(), BatchFailure> {
        if logs.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction()
            .map_err(|e| BatchFailure::database(format!("begin transaction: {e}")))?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO log_entries
                        (timestamp_ms, process, group_name, source, output_kind, content, silenced,
                         continued)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )
                .map_err(|e| BatchFailure::database(format!("prepare insert: {e}")))?;
            for (index, log) in logs.iter().enumerate() {
                stmt.execute(rusqlite::params![
                    log.timestamp as i64,
                    log.process,
                    log.group,
                    source_to_str(log.source),
                    output_kind_to_str(log.output_kind),
                    log.content,
                    log.silenced,
                    log.continued,
                ])
                .map_err(|e| BatchFailure {
                    error: LogStorageError::Write(format!("insert log: {e}")),
                    bad_line: is_line_fault(&e).then_some(index),
                })?;
            }
        }
        tx.commit()
            .map_err(|e| BatchFailure::database(format!("commit transaction: {e}")))?;
        Ok(())
    }

    /// Change how long a statement waits on a lock held by another connection.
    pub(crate) fn set_busy_timeout(&self, timeout: Duration) -> Result<(), LogStorageError> {
        self.conn
            .busy_timeout(timeout)
            .map_err(|e| LogStorageError::Open(format!("busy_timeout: {e}")))
    }

    /// Read lines by their `id`.
    ///
    /// The count and the lines come from one read transaction, so they agree under concurrent
    /// writers and retention.
    pub(crate) fn read_numbered(
        &self,
        read: &NumberedRead,
    ) -> Result<NumberedPage, LogStorageError> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| LogStorageError::Query(format!("begin read: {e}")))?;
        let page = match read {
            NumberedRead::Follow {
                after,
                limit,
                exclude_silenced,
            } => {
                let after = after.unwrap_or(0);
                let clause = if *exclude_silenced {
                    "id > ?1 AND silenced = 0"
                } else {
                    "id > ?1"
                };
                let newer = count_rows(&tx, clause, &[Value::Integer(bind_number(after))])?;
                #[cfg(test)]
                if let Some(hook) = &self.between_reads {
                    hook();
                }
                let lines = select_numbered(
                    &tx,
                    clause,
                    vec![Value::Integer(bind_number(after))],
                    true,
                    *limit,
                )?;

                // The highest id sits in the same read transaction as the count and the lines,
                // so no row can fall between them.
                let scanned_to = if *exclude_silenced {
                    let top: Option<i64> = tx
                        .query_row("SELECT MAX(id) FROM log_entries", (), |row| row.get(0))
                        .map_err(|e| LogStorageError::Query(format!("read highest id: {e}")))?;
                    let reached = lines.last().map_or(after, |last| last.number);
                    top.map(|top| top.max(0) as u64)
                        .filter(|top| *top > reached)
                } else {
                    None
                };

                let skipped = newer.saturating_sub(lines.len());
                NumberedPage {
                    lines,
                    count: skipped,
                    scanned_to,
                }
            }
            NumberedRead::Page {
                process,
                after,
                before,
                limit,
                exclude_silenced,
            } => {
                let mut clauses: Vec<String> = Vec::new();
                let mut params: Vec<Value> = Vec::new();
                if let Some(process) = process {
                    params.push(Value::Text(process.clone()));
                    clauses.push(format!("process = ?{}", params.len()));
                }
                if *exclude_silenced {
                    clauses.push("silenced = 0".to_string());
                }
                let filter_len = clauses.len();
                if let Some(after) = after {
                    params.push(Value::Integer(bind_number(*after)));
                    clauses.push(format!("id > ?{}", params.len()));
                }
                if let Some(before) = before {
                    params.push(Value::Integer(bind_number(*before)));
                    clauses.push(format!("id < ?{}", params.len()));
                }
                let newest = page_anchors_at_before(*after, *before);
                let lines =
                    select_numbered(&tx, &clauses.join(" AND "), params.clone(), newest, *limit)?;

                // Rows before the page: those below its first line, or at or below `after` for
                // an empty page. The process and silence filters are the first clauses, so the
                // count covers only the lines the read could return.
                let mut before_clauses: Vec<String> = clauses[..filter_len].to_vec();
                let before_filter_params = usize::from(process.is_some());
                let mut before_params: Vec<Value> = params[..before_filter_params].to_vec();
                match lines.first() {
                    Some(first) => {
                        before_params.push(Value::Integer(bind_number(first.number)));
                        before_clauses.push(format!("id < ?{}", before_params.len()));
                    }
                    None => {
                        before_params.push(Value::Integer(bind_number(after.unwrap_or(0))));
                        before_clauses.push(format!("id <= ?{}", before_params.len()));
                    }
                }
                let rows_before = count_rows(&tx, &before_clauses.join(" AND "), &before_params)?;
                NumberedPage {
                    lines,
                    count: rows_before,
                    scanned_to: None,
                }
            }
        };
        tx.commit()
            .map_err(|e| LogStorageError::Query(format!("end read: {e}")))?;
        Ok(page)
    }

    /// Run a query against the persisted log set.
    ///
    /// Filter ordering matches the in-memory store: process, then
    /// group, then since / until, then case-insensitive substring
    /// search on `content`. Pagination is offset / limit with the same
    /// `has_more = offset + page.len() < total_count` contract.
    pub fn query(&self, query: LogQuery) -> Result<LogQueryResult, LogStorageError> {
        let (where_clause, params) = build_where(&query);

        let count_sql = format!("SELECT COUNT(*) FROM log_entries {where_clause}");
        let total_count: i64 = self
            .conn
            .query_row(
                &count_sql,
                rusqlite::params_from_iter(params.iter()),
                |row| row.get(0),
            )
            .map_err(|e| LogStorageError::Query(format!("count rows: {e}")))?;
        let total_count = total_count.max(0) as usize;

        let offset = query.offset.unwrap_or(0);
        let limit_value: i64 = match query.limit {
            Some(n) => n as i64,
            None => -1,
        };

        let select_sql = format!(
            "SELECT timestamp_ms, process, group_name, source, output_kind, content, silenced,
                    continued
             FROM log_entries {where_clause}
             ORDER BY timestamp_ms ASC, id ASC
             LIMIT ?{limit_idx} OFFSET ?{offset_idx}",
            limit_idx = params.len() + 1,
            offset_idx = params.len() + 2,
        );

        let mut all_params: Vec<Value> = params;
        all_params.push(Value::Integer(limit_value));
        all_params.push(Value::Integer(offset as i64));

        let mut stmt = self
            .conn
            .prepare(&select_sql)
            .map_err(|e| LogStorageError::Query(format!("prepare select: {e}")))?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(all_params.iter()),
                row_to_log_line,
            )
            .map_err(|e| LogStorageError::Query(format!("execute select: {e}")))?;
        let mut logs = Vec::new();
        for row in rows {
            logs.push(row.map_err(|e| LogStorageError::Query(format!("decode row: {e}")))?);
        }

        let has_more = offset + logs.len() < total_count;
        Ok(LogQueryResult {
            logs,
            total_count,
            has_more,
            offset,
        })
    }

    /// Aggregate stats over the persisted log set.
    ///
    /// Hot-buffer concepts (`memory_bytes`, `memory_limit`,
    /// `max_lines_per_process`) are returned as their zero / `None`
    /// defaults here; the hybrid wrapper that combines this backend
    /// with the in-memory hot buffer is the right place to populate
    /// them.
    pub fn stats(&self) -> Result<LogStorageStats, LogStorageError> {
        let (total_lines, process_count, oldest, newest): (i64, i64, Option<i64>, Option<i64>) =
            self.conn
                .query_row(
                    "SELECT COUNT(*),
                        COUNT(DISTINCT process),
                        MIN(timestamp_ms),
                        MAX(timestamp_ms)
                 FROM log_entries",
                    (),
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .map_err(|e| LogStorageError::Query(format!("aggregate stats: {e}")))?;

        Ok(LogStorageStats {
            total_lines: total_lines.max(0) as usize,
            process_count: process_count.max(0) as usize,
            memory_bytes: 0,
            oldest_timestamp: oldest.map(|t| t as u64),
            newest_timestamp: newest.map(|t| t as u64),
            memory_limit: None,
            max_lines_per_process: 0,
        })
    }

    /// Remove every row from `log_entries`.
    pub fn clear(&mut self) -> Result<(), LogStorageError> {
        self.conn
            .execute("DELETE FROM log_entries", ())
            .map_err(|e| LogStorageError::Write(format!("clear log_entries: {e}")))?;
        Ok(())
    }

    /// Remove every row for `name` from `log_entries`.
    pub fn clear_process(&mut self, name: &str) -> Result<(), LogStorageError> {
        self.conn
            .execute("DELETE FROM log_entries WHERE process = ?1", (name,))
            .map_err(|e| LogStorageError::Write(format!("clear process {name}: {e}")))?;
        Ok(())
    }

    /// Shutdown hook. Issues `PRAGMA wal_checkpoint(TRUNCATE)` so the
    /// WAL sibling shrinks to zero before exit, keeping cold open fast
    /// and the `.sqlite3` file copy-safe without `-wal` / `-shm`
    /// siblings dangling.
    ///
    /// In-memory databases keep `journal_mode = memory`, where
    /// checkpointing is meaningless; this call is a no-op there.
    pub fn flush_now(&mut self) -> Result<(), LogStorageError> {
        let mode: String = self
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(|e| LogStorageError::Write(format!("read journal_mode: {e}")))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Ok(());
        }
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", (), |_| Ok(()))
            .map_err(|e| LogStorageError::Write(format!("wal_checkpoint: {e}")))?;
        Ok(())
    }

    /// Run the persistent retention sweep.
    ///
    /// With no policy attached, this returns `Ok(())` without touching
    /// the database. With a policy attached, two passes run:
    ///
    /// 1. **Per-process pass.** For each process whose row count exceeds
    ///    `max_lines_per_process`, the oldest `count - max` rows are
    ///    deleted by ascending `id` (which equals insertion order).
    /// 2. **Size pass.** While the logical data size
    ///    `(page_count - freelist_count) * page_size` exceeds
    ///    `max_size_bytes`, the oldest [`RETENTION_CHUNK`] rows are
    ///    deleted in a loop. The loop bails out when no rows remain
    ///    or when a pass deletes nothing, so a degenerate budget can
    ///    never spin forever.
    ///
    /// No `VACUUM` or `wal_checkpoint` runs here; freed pages stay on
    /// the freelist and get reused by subsequent inserts.
    pub fn enforce_retention(&mut self) -> Result<(), LogStorageError> {
        let Some(policy) = self.policy else {
            return Ok(());
        };

        self.prune_per_process(policy.max_lines_per_process)?;
        self.prune_to_size(policy.max_size_bytes)?;
        Ok(())
    }

    fn prune_per_process(&self, max: usize) -> Result<(), LogStorageError> {
        let max_i64 = max as i64;
        let over: Vec<(String, i64)> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT process, COUNT(*) AS row_count
                     FROM log_entries
                     GROUP BY process
                     HAVING row_count > ?1",
                )
                .map_err(|e| {
                    LogStorageError::Retention(format!("prepare per-process scan: {e}"))
                })?;
            let rows = stmt
                .query_map(rusqlite::params![max_i64], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(|e| {
                    LogStorageError::Retention(format!("execute per-process scan: {e}"))
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| {
                    LogStorageError::Retention(format!("decode per-process row: {e}"))
                })?);
            }
            out
        };

        for (process, count) in over {
            let excess = count - max_i64;
            if excess <= 0 {
                continue;
            }
            self.conn
                .execute(
                    "DELETE FROM log_entries
                     WHERE id IN (
                         SELECT id FROM log_entries
                         WHERE process = ?1
                         ORDER BY id ASC
                         LIMIT ?2
                     )",
                    rusqlite::params![process, excess],
                )
                .map_err(|e| {
                    LogStorageError::Retention(format!("delete excess for {process}: {e}"))
                })?;
        }
        Ok(())
    }

    fn prune_to_size(&self, max_bytes: usize) -> Result<(), LogStorageError> {
        let page_size = self.read_pragma_int("page_size")?;
        if page_size <= 0 {
            return Ok(());
        }

        loop {
            let logical = self.logical_data_bytes(page_size)?;
            if logical <= max_bytes as i64 {
                return Ok(());
            }

            let deleted = self
                .conn
                .execute(
                    "DELETE FROM log_entries
                     WHERE id IN (
                         SELECT id FROM log_entries
                         ORDER BY id ASC
                         LIMIT ?1
                     )",
                    rusqlite::params![RETENTION_CHUNK],
                )
                .map_err(|e| LogStorageError::Retention(format!("delete oldest chunk: {e}")))?;

            if deleted == 0 {
                return Ok(());
            }
        }
    }

    fn logical_data_bytes(&self, page_size: i64) -> Result<i64, LogStorageError> {
        let page_count = self.read_pragma_int("page_count")?;
        let freelist = self.read_pragma_int("freelist_count")?;
        let used_pages = (page_count - freelist).max(0);
        Ok(used_pages.saturating_mul(page_size))
    }

    fn read_pragma_int(&self, name: &str) -> Result<i64, LogStorageError> {
        self.conn
            .pragma_query_value(None, name, |row| row.get::<_, i64>(0))
            .map_err(|e| LogStorageError::Retention(format!("read pragma {name}: {e}")))
    }

    /// Read up to `limit` rows for `name`, ordered ascending by
    /// `(timestamp_ms, id)`. `name == "*"` returns rows across every
    /// process. Matches the in-memory store's "most recent `limit`
    /// rows, in ascending order" contract — implemented as a DESC
    /// inner query that takes the last N rows, then re-ordered ASC.
    fn get_internal(
        &self,
        name: &str,
        limit: Option<usize>,
    ) -> Result<Vec<LogLine>, LogStorageError> {
        let limit_value: i64 = match limit {
            Some(n) => n as i64,
            None => -1,
        };

        let collected = if name == "*" {
            let sql = "SELECT timestamp_ms, process, group_name, source, output_kind, content, silenced,
                              continued
                       FROM (
                           SELECT id, timestamp_ms, process, group_name, source, output_kind, content,
                                  silenced, continued
                           FROM log_entries
                           ORDER BY timestamp_ms DESC, id DESC
                           LIMIT ?1
                       )
                       ORDER BY timestamp_ms ASC, id ASC";
            let mut stmt = self
                .conn
                .prepare(sql)
                .map_err(|e| LogStorageError::Query(format!("prepare get: {e}")))?;
            let rows = stmt
                .query_map(rusqlite::params![limit_value], row_to_log_line)
                .map_err(|e| LogStorageError::Query(format!("execute get: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| LogStorageError::Query(format!("decode row: {e}")))?);
            }
            out
        } else {
            let sql = "SELECT timestamp_ms, process, group_name, source, output_kind, content, silenced,
                              continued
                       FROM (
                           SELECT id, timestamp_ms, process, group_name, source, output_kind, content,
                                  silenced, continued
                           FROM log_entries
                           WHERE process = ?1
                           ORDER BY timestamp_ms DESC, id DESC
                           LIMIT ?2
                       )
                       ORDER BY timestamp_ms ASC, id ASC";
            let mut stmt = self
                .conn
                .prepare(sql)
                .map_err(|e| LogStorageError::Query(format!("prepare get: {e}")))?;
            let rows = stmt
                .query_map(rusqlite::params![name, limit_value], row_to_log_line)
                .map_err(|e| LogStorageError::Query(format!("execute get: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| LogStorageError::Query(format!("decode row: {e}")))?);
            }
            out
        };

        Ok(collected)
    }
}

impl LogStorage for SqliteLogStorage {
    fn push(&mut self, log: LogLine) -> Result<(), LogStorageError> {
        self.push_batch(vec![log])
    }

    fn push_batch(&mut self, logs: Vec<LogLine>) -> Result<(), LogStorageError> {
        SqliteLogStorage::push_batch(self, logs)
    }

    fn get(&self, name: &str, limit: Option<usize>) -> Result<Vec<LogLine>, LogStorageError> {
        self.get_internal(name, limit)
    }

    fn query(&self, query: LogQuery) -> Result<LogQueryResult, LogStorageError> {
        SqliteLogStorage::query(self, query)
    }

    fn stats(&self) -> Result<LogStorageStats, LogStorageError> {
        SqliteLogStorage::stats(self)
    }

    fn clear(&mut self) -> Result<(), LogStorageError> {
        SqliteLogStorage::clear(self)
    }

    fn clear_process(&mut self, name: &str) -> Result<(), LogStorageError> {
        SqliteLogStorage::clear_process(self, name)
    }

    fn flush(&mut self) -> Result<(), LogStorageError> {
        // The inherent `flush_now` is the meaningful durability boundary;
        // between-batch flush is a no-op against WAL-mode SQLite.
        Ok(())
    }

    fn flush_now(&mut self) -> Result<(), LogStorageError> {
        SqliteLogStorage::flush_now(self)
    }

    fn enforce_retention(&mut self) -> Result<(), LogStorageError> {
        SqliteLogStorage::enforce_retention(self)
    }

    fn memory_limit(&self) -> Option<usize> {
        // Hot-buffer concept; the hybrid runtime answers it from the
        // in-memory side. SQLite has no equivalent.
        None
    }

    fn set_memory_limit(&mut self, _bytes: usize) -> Option<usize> {
        None
    }

    fn max_lines_per_process(&self) -> usize {
        0
    }

    fn set_max_lines_per_process(&mut self, _max: usize) -> usize {
        0
    }
}

/// A line number as a SQLite integer. No row has an `id` above `i64::MAX`, so a bigger number
/// from a client binds as `i64::MAX`, which sits above every row, as it does in the memory backend.
fn bind_number(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}

/// Why a batch insert failed, and which line caused it when the line is at fault.
pub(crate) struct BatchFailure {
    pub(crate) error: LogStorageError,
    /// The index of the line whose insert the database rejected for its own content.
    pub(crate) bad_line: Option<usize>,
}

impl BatchFailure {
    fn database(message: String) -> Self {
        Self {
            error: LogStorageError::Write(message),
            bad_line: None,
        }
    }
}

/// Whether an insert error is the line's own, as opposed to the database's.
fn is_line_fault(error: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode;

    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::ConstraintViolation | ErrorCode::TooBig)
    )
}

/// Count the rows that match `clause`, which is a bare condition such as `id > ?1`.
fn count_rows(conn: &Connection, clause: &str, params: &[Value]) -> Result<usize, LogStorageError> {
    let where_clause = if clause.is_empty() {
        String::new()
    } else {
        format!("WHERE {clause}")
    };
    let count: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM log_entries {where_clause}"),
            rusqlite::params_from_iter(params.iter()),
            |row| row.get(0),
        )
        .map_err(|e| LogStorageError::Query(format!("count rows: {e}")))?;
    Ok(count.max(0) as usize)
}

/// Select up to `limit` rows that match `clause`, lowest `id` first. With `newest`, the rows are
/// the highest-numbered ones that match.
fn select_numbered(
    conn: &Connection,
    clause: &str,
    mut params: Vec<Value>,
    newest: bool,
    limit: usize,
) -> Result<Vec<NumberedLine>, LogStorageError> {
    let where_clause = if clause.is_empty() {
        String::new()
    } else {
        format!("WHERE {clause}")
    };
    let direction = if newest { "DESC" } else { "ASC" };
    params.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
    let sql = format!(
        "SELECT timestamp_ms, process, group_name, source, output_kind, content, silenced,
                continued, id
         FROM log_entries {where_clause}
         ORDER BY id {direction}
         LIMIT ?{}",
        params.len()
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| LogStorageError::Query(format!("prepare select: {e}")))?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(NumberedLine {
                line: row_to_log_line(row)?,
                number: row.get::<_, i64>(8)?.max(0) as u64,
            })
        })
        .map_err(|e| LogStorageError::Query(format!("execute select: {e}")))?;
    let mut lines = Vec::new();
    for row in rows {
        lines.push(row.map_err(|e| LogStorageError::Query(format!("decode row: {e}")))?);
    }
    if newest {
        lines.reverse();
    }
    Ok(lines)
}

/// Resolve the persistent log database path for `config_path`.
///
/// Always lands under `$XDG_STATE_HOME/zaz/logs/<hash>.sqlite3`, falling
/// back to `~/.local/state/zaz/logs/<hash>.sqlite3`. The proposal pins
/// this layout against the existing daemon debug-log precedent and
/// explicitly does *not* fork into `<project>/.zaz/` even when the
/// socket does, so SQLite WAL / SHM siblings cannot leak into project
/// trees or network mounts.
///
/// `None` when the user has no state directory. There is then nowhere outside the project to
/// keep the database, and the caller keeps its logs in memory.
///
/// Identity is keyed by the canonicalized config path so unrelated
/// projects do not share log history. The directory tree is created
/// with `0o700` permissions on first use.
pub fn db_path_for_config(config_path: &Path) -> Option<PathBuf> {
    let base = state_dir_base()?;

    Some(db_path_in_base(&base, config_path))
}

#[cfg(test)]
impl SqliteLogStorage {
    /// Test-only access to the underlying connection so sibling-module
    /// tests can install poison triggers or read pragmas directly.
    pub(crate) fn conn_for_test(&self) -> &Connection {
        &self.conn
    }
}

fn db_path_in_base(base: &Path, config_path: &Path) -> PathBuf {
    let canonical = config_path
        .canonicalize()
        .unwrap_or_else(|_| config_path.to_path_buf());
    let hash = {
        let mut hasher = DefaultHasher::new();
        canonical.hash(&mut hasher);
        hasher.finish()
    };
    let dir = base.join("zaz").join("logs");
    if !dir.exists() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir.join(format!("{:016x}.sqlite3", hash))
}

fn source_to_str(s: LogSource) -> &'static str {
    match s {
        LogSource::Process => "process",
        LogSource::Daemon => "daemon",
    }
}

fn output_kind_to_str(k: OutputKind) -> &'static str {
    match k {
        OutputKind::Stdout => "stdout",
        OutputKind::Stderr => "stderr",
        OutputKind::Combined => "combined",
    }
}

fn parse_source(s: &str) -> Result<LogSource, String> {
    match s {
        "process" => Ok(LogSource::Process),
        "daemon" => Ok(LogSource::Daemon),
        other => Err(format!("unknown log source: {other}")),
    }
}

fn parse_output_kind(s: &str) -> Result<OutputKind, String> {
    match s {
        "stdout" => Ok(OutputKind::Stdout),
        "stderr" => Ok(OutputKind::Stderr),
        "combined" => Ok(OutputKind::Combined),
        other => Err(format!("unknown output kind: {other}")),
    }
}

fn row_to_log_line(row: &rusqlite::Row<'_>) -> rusqlite::Result<LogLine> {
    let timestamp_ms: i64 = row.get(0)?;
    let process: String = row.get(1)?;
    let group: Option<String> = row.get(2)?;
    let source_str: String = row.get(3)?;
    let output_kind_str: String = row.get(4)?;
    let content: String = row.get(5)?;
    let silenced: bool = row.get(6)?;
    let continued: bool = row.get(7)?;

    let source = parse_source(&source_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::<dyn std::error::Error + Send + Sync>::from(e),
        )
    })?;
    let output_kind = parse_output_kind(&output_kind_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::<dyn std::error::Error + Send + Sync>::from(e),
        )
    })?;

    Ok(LogLine {
        timestamp: timestamp_ms as u64,
        process,
        group,
        content,
        source,
        output_kind,
        silenced,
        continued,
        split: None,
    })
}

/// Build the shared WHERE clause and positional parameter list used by
/// both the COUNT and the paginated SELECT.
fn build_where(query: &LogQuery) -> (String, Vec<Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();

    if !query.is_all_processes() {
        if let Some(name) = &query.process {
            clauses.push(format!("process = ?{}", params.len() + 1));
            params.push(Value::Text(name.clone()));
        }
    }
    if let Some(group) = &query.group {
        clauses.push(format!("group_name = ?{}", params.len() + 1));
        params.push(Value::Text(group.clone()));
    }
    if let Some(since) = query.since {
        clauses.push(format!("timestamp_ms >= ?{}", params.len() + 1));
        params.push(Value::Integer(since as i64));
    }
    if let Some(until) = query.until {
        clauses.push(format!("timestamp_ms <= ?{}", params.len() + 1));
        params.push(Value::Integer(until as i64));
    }
    if query.exclude_silenced {
        clauses.push("silenced = 0".to_string());
    }
    if let Some(search) = &query.search {
        clauses.push(format!(
            "instr(LOWER(content), LOWER(?{})) > 0",
            params.len() + 1
        ));
        params.push(Value::Text(search.clone()));
    }

    let where_clause = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    (where_clause, params)
}

/// Apply the daemon-standard SQLite pragmas to `conn`.
fn apply_pragmas(conn: &Connection) -> Result<(), LogStorageError> {
    let mode = sqlite::switch_to_wal(conn, BUSY_TIMEOUT)
        .map_err(|e| LogStorageError::Open(format!("pragma journal_mode: {e}")))?;
    let normalized = mode.to_ascii_lowercase();
    if normalized != "wal" && normalized != "memory" {
        return Err(LogStorageError::Open(format!(
            "journal_mode did not switch to wal, got {mode}"
        )));
    }

    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| LogStorageError::Open(format!("pragma synchronous: {e}")))?;

    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| LogStorageError::Open(format!("busy_timeout: {e}")))?;

    Ok(())
}

/// Bring the file at `path` up to what this build writes.
///
/// First the versioned migrations run against `PRAGMA user_version`. A version above the build's
/// `CURRENT_SCHEMA_VERSION` is rejected so a downgrade does not silently truncate or rewrite
/// history. Then each column that older builds may ignore is added by detection.
///
/// `user_version` counts only the changes an older build must refuse. A column with a default
/// that an older build's INSERT and SELECT can ignore is added by detection instead, so older
/// daemons and older `zaz task` runs keep using a file this build opened. A later migration that
/// rebuilds the table must carry every such column with it.
///
/// This function writes nothing to a newer or up-to-date file. The pragmas applied before it may
/// still switch a file that is not in WAL mode.
///
/// Each step that does write runs in one immediate transaction. The transaction rereads what it is
/// about to change under the write lock, since another opener may have done the work between the
/// first read and the lock. A wait for that lock that outlasts the busy timeout fails with an error
/// that names `path`.
fn migrate(conn: &Connection, path: &Path) -> Result<(), LogStorageError> {
    migrate_versions(conn, path)?;
    ensure_flag_column(conn, path, "silenced")?;
    ensure_flag_column(conn, path, "continued")
}

fn migrate_versions(conn: &Connection, path: &Path) -> Result<(), LogStorageError> {
    let first = read_user_version(conn)?;
    reject_newer(first)?;
    if first == CURRENT_SCHEMA_VERSION {
        return Ok(());
    }

    let tx = begin_immediate(conn, path, "migration")?;
    let current = read_user_version(&tx)?;

    reject_newer(current)?;

    for next in (current + 1)..=CURRENT_SCHEMA_VERSION {
        match next {
            1 => migrate_to_v1(&tx)?,
            other => {
                return Err(LogStorageError::SchemaInit(format!(
                    "missing migration for schema version {other}"
                )));
            }
        }
    }

    tx.commit()
        .map_err(|e| LogStorageError::SchemaInit(format!("commit migration: {e}")))
}

/// Add the yes-or-no column `name` to `log_entries` when the table lacks it.
///
/// The check before the lock keeps an up-to-date file from taking the write lock on every open.
/// The check under the lock covers two openers that both saw the column missing. The default
/// stores 0 for an INSERT that does not name the column, which is what an older build sends.
fn ensure_flag_column(conn: &Connection, path: &Path, name: &str) -> Result<(), LogStorageError> {
    if has_column(conn, "log_entries", name)? {
        return Ok(());
    }

    let tx = begin_immediate(conn, path, &format!("{name} column"))?;
    if !has_column(&tx, "log_entries", name)? {
        tx.execute_batch(&format!(
            "ALTER TABLE log_entries ADD COLUMN {name} INTEGER NOT NULL DEFAULT 0"
        ))
        .map_err(|e| LogStorageError::SchemaInit(format!("add {name} column: {e}")))?;
    }

    tx.commit()
        .map_err(|e| LogStorageError::SchemaInit(format!("commit {name} column: {e}")))
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, LogStorageError> {
    sqlite::has_column(conn, table, column)
        .map_err(|e| LogStorageError::SchemaInit(format!("read columns of {table}: {e}")))
}

/// Take the write lock for a schema step. A lock that stays held past the busy timeout is
/// reported as a lock timeout for `path`, not as a failure of the step.
fn begin_immediate<'c>(
    conn: &'c Connection,
    path: &Path,
    step: &str,
) -> Result<rusqlite::Transaction<'c>, LogStorageError> {
    sqlite::begin_immediate(conn).map_err(|e| {
        if sqlite::is_busy(&e) {
            LogStorageError::LockTimeout {
                path: path.to_path_buf(),
            }
        } else {
            LogStorageError::SchemaInit(format!("begin {step}: {e}"))
        }
    })
}

/// Refuse a file written by a newer build. The check runs before the write lock, so a file this
/// build cannot write to still gets this message, and again under the lock, since the version
/// can change in between.
fn reject_newer(current: i32) -> Result<(), LogStorageError> {
    if current > CURRENT_SCHEMA_VERSION {
        return Err(LogStorageError::SchemaInit(format!(
            "database created by a newer zaz (schema version {current}, this build understands up to {CURRENT_SCHEMA_VERSION})"
        )));
    }
    Ok(())
}

fn read_user_version(conn: &Connection) -> Result<i32, LogStorageError> {
    sqlite::read_user_version(conn)
        .map_err(|e| LogStorageError::SchemaInit(format!("read user_version: {e}")))
}

/// Initial schema. Creates `log_entries` plus the three indexes the
/// query patterns named in ZAZ-012 will rely on, then stamps
/// `user_version = 1`. The caller holds the transaction.
fn migrate_to_v1(conn: &Connection) -> Result<(), LogStorageError> {
    conn.execute_batch(
        "CREATE TABLE log_entries (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             timestamp_ms INTEGER NOT NULL,
             process TEXT NOT NULL,
             group_name TEXT,
             source TEXT NOT NULL,
             output_kind TEXT NOT NULL,
             content TEXT NOT NULL
         );
         CREATE INDEX log_entries_process_id_idx ON log_entries(process, id);
         CREATE INDEX log_entries_time_id_idx ON log_entries(timestamp_ms, id);
         CREATE INDEX log_entries_group_id_idx ON log_entries(group_name, id);
         PRAGMA user_version = 1;",
    )
    .map_err(|e| LogStorageError::SchemaInit(format!("apply v1 schema: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn user_version(conn: &Connection) -> i32 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version")
    }

    fn journal_mode(conn: &Connection) -> String {
        conn.pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("read journal_mode")
    }

    fn synchronous(conn: &Connection) -> i32 {
        conn.pragma_query_value(None, "synchronous", |row| row.get(0))
            .expect("read synchronous")
    }

    fn count_schema_objects(conn: &Connection, kind: &str, name: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
            (kind, name),
            |row| row.get(0),
        )
        .expect("query sqlite_master")
    }

    #[test]
    fn open_initializes_schema_at_current_version() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");

        let storage = SqliteLogStorage::open(&path).expect("open");

        assert_eq!(user_version(&storage.conn), CURRENT_SCHEMA_VERSION);
        assert_eq!(journal_mode(&storage.conn).to_ascii_lowercase(), "wal");
        // synchronous = NORMAL is the integer 1 in SQLite.
        assert_eq!(synchronous(&storage.conn), 1);
        assert_eq!(
            count_schema_objects(&storage.conn, "table", "log_entries"),
            1
        );
        assert_eq!(
            count_schema_objects(&storage.conn, "index", "log_entries_process_id_idx"),
            1
        );
        assert_eq!(
            count_schema_objects(&storage.conn, "index", "log_entries_time_id_idx"),
            1
        );
        assert_eq!(
            count_schema_objects(&storage.conn, "index", "log_entries_group_id_idx"),
            1
        );
    }

    #[test]
    fn open_is_idempotent() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");

        let first = SqliteLogStorage::open(&path).expect("open first");
        // Seed a row so we can confirm re-open does not drop or rewrite.
        first
            .conn
            .execute(
                "INSERT INTO log_entries
                    (timestamp_ms, process, group_name, source, output_kind, content)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    1_000_i64,
                    "task1",
                    Option::<&str>::None,
                    "process",
                    "combined",
                    "hello",
                ),
            )
            .expect("insert seed row");
        drop(first);

        let second = SqliteLogStorage::open(&path).expect("open second");
        assert_eq!(user_version(&second.conn), CURRENT_SCHEMA_VERSION);
        let row_count: i64 = second
            .conn
            .query_row("SELECT COUNT(*) FROM log_entries", (), |row| row.get(0))
            .expect("count rows");
        assert_eq!(row_count, 1);
    }

    #[test]
    fn migrate_rejects_future_user_version() {
        let conn = Connection::open_in_memory().expect("in-memory conn");
        conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 5)
            .expect("seed future version");

        let err =
            migrate(&conn, Path::new(":memory:")).expect_err("expected future-version rejection");
        match err {
            LogStorageError::SchemaInit(msg) => {
                assert!(msg.contains("newer zaz"), "message was: {msg}");
            }
            other => panic!("expected SchemaInit, got {other:?}"),
        }
    }

    #[test]
    fn a_newer_file_is_refused_without_taking_the_write_lock() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        let holder = Connection::open(&path).expect("open holder");
        apply_pragmas(&holder).expect("pragmas");
        holder
            .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 5)
            .expect("seed future version");
        holder
            .execute_batch("BEGIN IMMEDIATE")
            .expect("hold the write lock");

        let conn = Connection::open(&path).expect("open second");
        conn.busy_timeout(Duration::ZERO).expect("no wait");
        let err =
            migrate(&conn, Path::new(":memory:")).expect_err("expected future-version rejection");

        match err {
            LogStorageError::SchemaInit(msg) => {
                assert!(msg.contains("newer zaz"), "message was: {msg}");
            }
            other => panic!("expected SchemaInit, got {other:?}"),
        }
    }

    #[test]
    fn migrate_runs_from_version_zero() {
        let conn = Connection::open_in_memory().expect("in-memory conn");
        assert_eq!(user_version(&conn), 0);

        migrate(&conn, Path::new(":memory:")).expect("migrate");

        assert_eq!(user_version(&conn), CURRENT_SCHEMA_VERSION);
        assert_eq!(count_schema_objects(&conn, "table", "log_entries"), 1);
    }

    /// Opens one fresh file from several threads released together, many times over. It catches
    /// openers that both read `user_version` 0 and then both create the schema, and openers that
    /// collide while switching the journal to WAL. It cannot prove the absence of a rarer
    /// interleaving.
    #[test]
    fn concurrent_first_opens_all_succeed() {
        const OPENERS: usize = 6;
        const ROUNDS: usize = 25;

        let dir = tempdir().expect("tempdir");
        for round in 0..ROUNDS {
            let path = dir.path().join(format!("logs-{round}.sqlite3"));
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(OPENERS));
            let handles: Vec<_> = (0..OPENERS)
                .map(|_| {
                    let path = path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        SqliteLogStorage::open(&path).map(|s| user_version(&s.conn))
                    })
                })
                .collect();

            for handle in handles {
                let version = handle
                    .join()
                    .expect("opener thread panicked")
                    .unwrap_or_else(|e| panic!("round {round}: open failed: {e}"));
                assert_eq!(version, CURRENT_SCHEMA_VERSION, "round {round}");
            }
        }
    }

    #[test]
    fn open_in_memory_succeeds_without_wal() {
        let storage = SqliteLogStorage::open_in_memory().expect("open in-memory");
        // :memory: silently keeps journal_mode = memory; the soft-accept
        // path in apply_pragmas should not have errored out.
        assert_eq!(journal_mode(&storage.conn).to_ascii_lowercase(), "memory");
        assert_eq!(user_version(&storage.conn), CURRENT_SCHEMA_VERSION);
    }

    fn line(timestamp: u64, process: &str, group: Option<&str>, content: &str) -> LogLine {
        LogLine {
            timestamp,
            process: process.to_string(),
            group: group.map(|g| g.to_string()),
            content: content.to_string(),
            source: LogSource::Process,
            output_kind: OutputKind::Combined,
            silenced: false,
            continued: false,
            split: None,
        }
    }

    fn row_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM log_entries", (), |row| row.get(0))
            .expect("count rows")
    }

    /// Install a BEFORE INSERT trigger that aborts when content matches
    /// the sentinel, so the atomicity test can force a mid-batch failure
    /// without monkey-patching the schema.
    fn install_poison_trigger(conn: &Connection, sentinel: &str) {
        conn.execute(
            &format!(
                "CREATE TRIGGER abort_on_poison
                 BEFORE INSERT ON log_entries
                 FOR EACH ROW WHEN NEW.content = '{sentinel}'
                 BEGIN
                     SELECT RAISE(ABORT, 'poison row rejected');
                 END",
            ),
            (),
        )
        .expect("install trigger");
    }

    #[test]
    fn push_batch_inserts_rows_and_round_trips_columns() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        let batch = vec![
            LogLine {
                timestamp: 100,
                process: "web".into(),
                group: Some("backend".into()),
                content: "first".into(),
                source: LogSource::Process,
                output_kind: OutputKind::Stdout,
                silenced: false,
                continued: false,
                split: None,
            },
            LogLine {
                timestamp: 200,
                process: "web".into(),
                group: None,
                content: "second".into(),
                source: LogSource::Daemon,
                output_kind: OutputKind::Combined,
                silenced: false,
                continued: false,
                split: None,
            },
            LogLine {
                timestamp: 300,
                process: "worker".into(),
                group: Some("queue".into()),
                content: "third".into(),
                source: LogSource::Process,
                output_kind: OutputKind::Stderr,
                silenced: false,
                continued: false,
                split: None,
            },
        ];
        storage.push_batch(batch).expect("push_batch");

        assert_eq!(row_count(&storage.conn), 3);

        let result = storage.query(LogQuery::all()).expect("query");
        assert_eq!(result.logs.len(), 3);
        assert_eq!(result.total_count, 3);
        assert!(!result.has_more);
        assert_eq!(result.offset, 0);

        // Ordering by (timestamp ASC, id ASC) places insertion order.
        assert_eq!(result.logs[0].timestamp, 100);
        assert_eq!(result.logs[0].process, "web");
        assert_eq!(result.logs[0].group.as_deref(), Some("backend"));
        assert_eq!(result.logs[0].source, LogSource::Process);
        assert_eq!(result.logs[0].output_kind, OutputKind::Stdout);
        assert_eq!(result.logs[0].content, "first");

        assert_eq!(result.logs[1].source, LogSource::Daemon);
        assert_eq!(result.logs[1].group, None);

        assert_eq!(result.logs[2].process, "worker");
        assert_eq!(result.logs[2].output_kind, OutputKind::Stderr);
    }

    #[test]
    fn a_line_the_database_rejects_on_its_own_is_named_and_a_database_fault_is_not() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        install_poison_trigger(&storage.conn, "bad");
        let batch = [
            line(100, "web", None, "fine"),
            line(200, "web", None, "bad"),
            line(300, "web", None, "also fine"),
        ];

        let failure = storage
            .insert_lines(&batch)
            .expect_err("the trigger aborts");
        assert_eq!(failure.bad_line, Some(1));
        assert_eq!(row_count(&storage.conn), 0, "the batch rolled back");

        storage
            .conn
            .pragma_update(None, "query_only", "ON")
            .expect("turn on query_only");
        let failure = storage
            .insert_lines(&batch[..1])
            .expect_err("the database is read-only");
        assert_eq!(failure.bad_line, None);
    }

    #[test]
    fn a_follow_read_counts_and_selects_from_one_snapshot() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        let mut storage = SqliteLogStorage::open(&path).expect("open");
        storage
            .push_batch(vec![
                line(100, "web", None, "a"),
                line(100, "web", None, "b"),
                line(100, "web", None, "c"),
            ])
            .expect("seed");

        // Another writer commits a fourth row after the read counted the new lines and before it
        // selects them. One snapshot hides the row from both halves, so the lines and the skipped
        // count agree. Two snapshots would count three rows and select the newest two of four.
        let writer = Connection::open(&path).expect("second connection");
        storage.between_reads = Some(Box::new(move || {
            writer
                .execute(
                    "INSERT INTO log_entries
                        (timestamp_ms, process, group_name, source, output_kind, content)
                     VALUES (100, 'web', NULL, 'process', 'combined', 'late')",
                    (),
                )
                .expect("concurrent insert");
        }));

        let page = storage
            .read_numbered(&NumberedRead::Follow {
                after: None,
                limit: 2,
                exclude_silenced: false,
            })
            .expect("follow");

        let numbers: Vec<u64> = page.lines.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![2, 3]);
        assert_eq!(page.count, 1);
        assert_eq!(row_count(&storage.conn), 4, "the concurrent row did commit");
    }

    /// A row another connection commits after the count must not move `scanned_to` past it. The
    /// highest id is read in the same snapshot as the count and the lines, so the next read still
    /// returns the row. Catches a `MAX(id)` read outside the transaction, which would advance the
    /// cursor over a row nobody returned.
    #[test]
    fn a_filtered_follow_never_scans_past_a_row_committed_between_its_reads() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        let mut storage = SqliteLogStorage::open(&path).expect("open");
        let mut hidden = line(100, "web", None, "hidden");
        hidden.silenced = true;
        storage
            .push_batch(vec![line(100, "web", None, "shown"), hidden])
            .expect("seed");

        let writer = Connection::open(&path).expect("second connection");
        storage.between_reads = Some(Box::new(move || {
            writer
                .execute(
                    "INSERT INTO log_entries
                        (timestamp_ms, process, group_name, source, output_kind, content)
                     VALUES (100, 'web', NULL, 'process', 'combined', 'late')",
                    (),
                )
                .expect("concurrent insert");
        }));

        let follow = |after| NumberedRead::Follow {
            after,
            limit: 10,
            exclude_silenced: true,
        };
        let page = storage.read_numbered(&follow(None)).expect("follow");

        let numbers: Vec<u64> = page.lines.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![1]);
        assert_eq!(
            page.scanned_to,
            Some(2),
            "the late row 3 stays out of the cursor"
        );
        assert_eq!(row_count(&storage.conn), 3, "the concurrent row did commit");

        storage.between_reads = None;
        let next = storage
            .read_numbered(&follow(page.scanned_to))
            .expect("next");
        let numbers: Vec<u64> = next.lines.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![3]);
        assert_eq!(next.scanned_to, None);
    }

    #[test]
    fn a_page_read_filters_one_process_and_counts_its_own_rows_before() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![
                line(100, "web", None, "a"),
                line(100, "api", None, "b"),
                line(100, "web", None, "c"),
            ])
            .expect("seed");

        let page = storage
            .read_numbered(&NumberedRead::Page {
                process: Some("web".to_string()),
                after: Some(1),
                before: None,
                limit: 10,
                exclude_silenced: false,
            })
            .expect("page");

        let numbers: Vec<u64> = page.lines.iter().map(|l| l.number).collect();
        assert_eq!(numbers, vec![3]);
        assert_eq!(page.count, 1);
    }

    #[test]
    fn push_batch_empty_is_noop() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage.push_batch(Vec::new()).expect("empty batch");
        assert_eq!(row_count(&storage.conn), 0);
    }

    #[test]
    fn push_batch_rolls_back_on_failure() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        // Seed a row directly so we can confirm pre-existing state survives.
        storage
            .conn
            .execute(
                "INSERT INTO log_entries
                    (timestamp_ms, process, group_name, source, output_kind, content)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    50_i64,
                    "seed",
                    Option::<&str>::None,
                    "process",
                    "combined",
                    "pre-existing",
                ),
            )
            .expect("seed row");
        install_poison_trigger(&storage.conn, "__POISON__");

        let batch = vec![
            line(100, "web", None, "ok-1"),
            line(200, "web", None, "__POISON__"),
            line(300, "web", None, "ok-3"),
        ];
        let err = storage
            .push_batch(batch)
            .expect_err("expected write failure");
        match err {
            LogStorageError::Write(msg) => {
                assert!(msg.contains("poison"), "unexpected message: {msg}");
            }
            other => panic!("expected Write, got {other:?}"),
        }

        // The seed row survives; none of the three batch rows landed.
        assert_eq!(row_count(&storage.conn), 1);
        let content: String = storage
            .conn
            .query_row("SELECT content FROM log_entries", (), |row| row.get(0))
            .expect("read seed content");
        assert_eq!(content, "pre-existing");
    }

    #[test]
    fn query_pagination_matches_memory_semantics() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        let batch: Vec<LogLine> = (0..20)
            .map(|i| line(i as u64 * 100, "task1", None, &format!("line {i}")))
            .collect();
        storage.push_batch(batch).expect("push_batch");

        let all = storage.query(LogQuery::process("task1")).expect("query");
        assert_eq!(all.logs.len(), 20);
        assert_eq!(all.total_count, 20);
        assert!(!all.has_more);
        assert_eq!(all.offset, 0);

        let first_page = storage
            .query(LogQuery::process("task1").with_limit(5))
            .expect("query");
        assert_eq!(first_page.logs.len(), 5);
        assert_eq!(first_page.total_count, 20);
        assert!(first_page.has_more);
        assert_eq!(first_page.logs[0].content, "line 0");
        assert_eq!(first_page.logs[4].content, "line 4");

        let middle_page = storage
            .query(LogQuery::process("task1").with_offset(10).with_limit(5))
            .expect("query");
        assert_eq!(middle_page.logs.len(), 5);
        assert_eq!(middle_page.total_count, 20);
        assert!(middle_page.has_more);
        assert_eq!(middle_page.offset, 10);
        assert_eq!(middle_page.logs[0].content, "line 10");

        let tail_page = storage
            .query(LogQuery::process("task1").with_offset(15).with_limit(10))
            .expect("query");
        assert_eq!(tail_page.logs.len(), 5);
        assert_eq!(tail_page.total_count, 20);
        assert!(!tail_page.has_more);
        assert_eq!(tail_page.offset, 15);
        assert_eq!(tail_page.logs[0].content, "line 15");
        assert_eq!(tail_page.logs[4].content, "line 19");
    }

    #[test]
    fn query_filters_process_and_group() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![
                line(100, "web", Some("backend"), "a"),
                line(200, "web", None, "b"),
                line(300, "worker", Some("queue"), "c"),
                line(400, "worker", Some("backend"), "d"),
            ])
            .expect("push_batch");

        let web = storage.query(LogQuery::process("web")).expect("query");
        assert_eq!(web.total_count, 2);
        assert!(web.logs.iter().all(|l| l.process == "web"));

        let backend = storage
            .query(LogQuery::all().with_group("backend"))
            .expect("query");
        assert_eq!(backend.total_count, 2);
        assert!(backend
            .logs
            .iter()
            .all(|l| l.group.as_deref() == Some("backend")));

        // Group filter with no match returns an empty page (NULL groups
        // are excluded, matching the in-memory `Option::as_ref()` semantics).
        let missing = storage
            .query(LogQuery::all().with_group("nope"))
            .expect("query");
        assert_eq!(missing.total_count, 0);
        assert!(missing.logs.is_empty());
    }

    #[test]
    fn query_search_is_case_insensitive() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![
                line(100, "web", None, "INFO: started"),
                line(200, "web", None, "ERROR: something failed"),
                line(300, "web", None, "INFO: processing"),
                line(400, "web", None, "ERROR: another Failure"),
                line(500, "web", None, "INFO: done"),
            ])
            .expect("push_batch");

        for needle in ["error", "ERROR", "Error"] {
            let result = storage
                .query(LogQuery::all().with_search(needle))
                .expect("query");
            assert_eq!(result.total_count, 2, "needle {needle}");
            assert!(result
                .logs
                .iter()
                .all(|l| l.content.to_lowercase().contains("error")));
        }

        let info = storage
            .query(LogQuery::all().with_search("INFO").with_limit(2))
            .expect("query");
        assert_eq!(info.total_count, 3);
        assert_eq!(info.logs.len(), 2);
        assert!(info.has_more);

        let empty = storage
            .query(LogQuery::all().with_search("not-present"))
            .expect("query");
        assert_eq!(empty.total_count, 0);
        assert!(empty.logs.is_empty());
    }

    #[test]
    fn query_since_until_are_inclusive() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![
                line(100, "web", None, "a"),
                line(200, "web", None, "b"),
                line(300, "web", None, "c"),
                line(400, "web", None, "d"),
                line(500, "web", None, "e"),
            ])
            .expect("push_batch");

        let since = storage
            .query(LogQuery::all().with_since(200))
            .expect("query");
        assert_eq!(since.total_count, 4);
        assert_eq!(since.logs.first().map(|l| l.timestamp), Some(200));

        let until = storage
            .query(LogQuery::all().with_until(300))
            .expect("query");
        assert_eq!(until.total_count, 3);
        assert_eq!(until.logs.last().map(|l| l.timestamp), Some(300));

        let window = storage
            .query(LogQuery::all().with_since(200).with_until(400))
            .expect("query");
        assert_eq!(window.total_count, 3);
        assert_eq!(window.logs.first().map(|l| l.timestamp), Some(200));
        assert_eq!(window.logs.last().map(|l| l.timestamp), Some(400));
    }

    #[test]
    fn stats_reports_persistent_aggregates() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");

        let empty = storage.stats().expect("stats");
        assert_eq!(empty.total_lines, 0);
        assert_eq!(empty.process_count, 0);
        assert_eq!(empty.oldest_timestamp, None);
        assert_eq!(empty.newest_timestamp, None);
        assert_eq!(empty.memory_bytes, 0);
        assert_eq!(empty.memory_limit, None);
        assert_eq!(empty.max_lines_per_process, 0);

        storage
            .push_batch(vec![
                line(100, "web", None, "a"),
                line(250, "web", None, "b"),
                line(50, "worker", None, "c"),
                line(900, "worker", None, "d"),
            ])
            .expect("push_batch");

        let stats = storage.stats().expect("stats");
        assert_eq!(stats.total_lines, 4);
        assert_eq!(stats.process_count, 2);
        assert_eq!(stats.oldest_timestamp, Some(50));
        assert_eq!(stats.newest_timestamp, Some(900));
    }

    #[test]
    fn clear_removes_all_rows() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![
                line(100, "web", None, "a"),
                line(200, "worker", None, "b"),
            ])
            .expect("push_batch");
        assert_eq!(row_count(&storage.conn), 2);

        storage.clear().expect("clear");
        assert_eq!(row_count(&storage.conn), 0);
    }

    #[test]
    fn clear_process_removes_only_named_rows() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![
                line(100, "web", None, "a"),
                line(200, "worker", None, "b"),
                line(300, "web", None, "c"),
            ])
            .expect("push_batch");

        storage.clear_process("web").expect("clear_process");

        let remaining = storage.query(LogQuery::all()).expect("query");
        assert_eq!(remaining.total_count, 1);
        assert_eq!(remaining.logs[0].process, "worker");
        assert_eq!(remaining.logs[0].content, "b");
    }

    #[test]
    fn flush_now_truncates_wal_and_preserves_rows() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        let wal_path = dir.path().join("logs.sqlite3-wal");

        let mut storage = SqliteLogStorage::open(&path).expect("open");
        let batch: Vec<LogLine> = (0..200)
            .map(|i| line(i as u64, "web", None, &format!("payload {i}")))
            .collect();
        storage.push_batch(batch).expect("push_batch");

        let wal_size_before = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert!(
            wal_size_before > 0,
            "WAL sibling should exist and be non-empty"
        );

        storage.flush_now().expect("flush_now");

        let wal_size_after = std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(
            wal_size_after, 0,
            "wal_checkpoint(TRUNCATE) should reduce the WAL file to zero",
        );

        drop(storage);
        let reopened = SqliteLogStorage::open(&path).expect("reopen");
        let result = reopened.query(LogQuery::all()).expect("query");
        assert_eq!(result.total_count, 200);
    }

    #[test]
    fn flush_now_is_noop_on_in_memory() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![line(100, "web", None, "a")])
            .expect("push_batch");
        storage.flush_now().expect("flush_now no-op");
    }

    // ---------- LogStorage trait impl ----------

    #[test]
    fn trait_push_round_trips_single_line() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        let log = line(100, "web", Some("backend"), "single");
        LogStorage::push(&mut storage, log).expect("push");

        let logs = LogStorage::get(&storage, "web", None).expect("get");
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].content, "single");
        assert_eq!(logs[0].group.as_deref(), Some("backend"));
    }

    #[test]
    fn trait_push_batch_round_trips() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        let batch = vec![
            line(100, "web", None, "one"),
            line(200, "web", None, "two"),
            line(300, "web", None, "three"),
        ];
        LogStorage::push_batch(&mut storage, batch).expect("push_batch");

        let logs = LogStorage::get(&storage, "web", None).expect("get");
        assert_eq!(logs.len(), 3);
        assert_eq!(logs[0].content, "one");
        assert_eq!(logs[2].content, "three");
    }

    #[test]
    fn trait_get_returns_most_recent_when_limited() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        for i in 0..10 {
            LogStorage::push(
                &mut storage,
                line(i as u64 * 100, "web", None, &format!("l{i}")),
            )
            .expect("push");
        }
        let last_three = LogStorage::get(&storage, "web", Some(3)).expect("get");
        assert_eq!(last_three.len(), 3);
        assert_eq!(last_three[0].content, "l7");
        assert_eq!(last_three[2].content, "l9");
    }

    #[test]
    fn trait_get_all_processes() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        LogStorage::push(&mut storage, line(100, "web", None, "a")).expect("push");
        LogStorage::push(&mut storage, line(200, "worker", None, "b")).expect("push");
        LogStorage::push(&mut storage, line(300, "web", None, "c")).expect("push");

        let all = LogStorage::get(&storage, "*", None).expect("get");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].timestamp, 100);
        assert_eq!(all[2].timestamp, 300);
    }

    #[test]
    fn trait_clear_removes_all() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        LogStorage::push(&mut storage, line(100, "web", None, "a")).expect("push");
        LogStorage::clear(&mut storage).expect("clear");
        assert!(LogStorage::get(&storage, "*", None)
            .expect("get")
            .is_empty());
    }

    #[test]
    fn trait_lifecycle_hooks_are_noop() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        // flush / enforce_retention always succeed against the SQLite backend
        // even when no rows exist.
        LogStorage::flush(&mut storage).expect("flush");
        LogStorage::enforce_retention(&mut storage).expect("retention");
        // memory_limit / max_lines_per_process are hot-buffer concepts; the
        // hybrid wrapper answers them, so the SQLite-side trait impl returns
        // neutral values.
        assert!(LogStorage::memory_limit(&storage).is_none());
        assert_eq!(LogStorage::max_lines_per_process(&storage), 0);
        assert!(storage.set_memory_limit(123).is_none());
        assert_eq!(storage.set_max_lines_per_process(456), 0);
    }

    // ---------- enforce_retention ----------

    fn process_row_count(conn: &Connection, process: &str) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM log_entries WHERE process = ?1",
            (process,),
            |row| row.get(0),
        )
        .expect("count rows for process")
    }

    fn ids_for_process(conn: &Connection, process: &str) -> Vec<i64> {
        let mut stmt = conn
            .prepare("SELECT id FROM log_entries WHERE process = ?1 ORDER BY id ASC")
            .expect("prepare id select");
        let rows = stmt
            .query_map((process,), |row| row.get::<_, i64>(0))
            .expect("query ids");
        rows.map(|r| r.expect("decode id")).collect()
    }

    #[test]
    fn enforce_retention_noop_without_policy() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![
                line(100, "web", None, "a"),
                line(200, "web", None, "b"),
            ])
            .expect("push_batch");

        storage.enforce_retention().expect("retention");

        assert_eq!(row_count(&storage.conn), 2);
    }

    #[test]
    fn enforce_retention_noop_when_under_limits() {
        let mut storage = SqliteLogStorage::open_in_memory()
            .expect("open")
            .with_retention(RetentionPolicy {
                max_size_bytes: 100 * 1024 * 1024,
                max_lines_per_process: 1_000,
            });
        let batch: Vec<LogLine> = (0..50)
            .map(|i| line(i as u64 * 10, "web", None, &format!("line {i}")))
            .collect();
        storage.push_batch(batch).expect("push_batch");

        storage.enforce_retention().expect("retention");

        assert_eq!(row_count(&storage.conn), 50);
    }

    #[test]
    fn enforce_retention_trims_per_process_to_limit() {
        let mut storage = SqliteLogStorage::open_in_memory()
            .expect("open")
            .with_retention(RetentionPolicy {
                max_size_bytes: 100 * 1024 * 1024,
                max_lines_per_process: 10,
            });
        let batch: Vec<LogLine> = (0..30)
            .map(|i| line(i as u64 * 10, "web", None, &format!("line {i}")))
            .collect();
        storage.push_batch(batch).expect("push_batch");
        assert_eq!(process_row_count(&storage.conn, "web"), 30);

        storage.enforce_retention().expect("retention");

        assert_eq!(process_row_count(&storage.conn, "web"), 10);
        let logs = storage.get_internal("web", None).expect("get");
        // The ten most recent rows survive; ascending-order contract holds.
        assert_eq!(logs.len(), 10);
        assert_eq!(logs[0].content, "line 20");
        assert_eq!(logs[9].content, "line 29");
    }

    #[test]
    fn enforce_retention_per_process_independent() {
        let mut storage = SqliteLogStorage::open_in_memory()
            .expect("open")
            .with_retention(RetentionPolicy {
                max_size_bytes: 100 * 1024 * 1024,
                max_lines_per_process: 5,
            });
        let mut batch = Vec::new();
        for i in 0..20 {
            batch.push(line(i as u64 * 10, "web", None, &format!("w{i}")));
        }
        for i in 0..3 {
            batch.push(line(
                2_000 + i as u64 * 10,
                "worker",
                None,
                &format!("k{i}"),
            ));
        }
        storage.push_batch(batch).expect("push_batch");

        storage.enforce_retention().expect("retention");

        assert_eq!(process_row_count(&storage.conn, "web"), 5);
        // Worker stayed under the limit and is untouched.
        assert_eq!(process_row_count(&storage.conn, "worker"), 3);
    }

    #[test]
    fn enforce_retention_handles_stale_process() {
        let mut storage = SqliteLogStorage::open_in_memory()
            .expect("open")
            .with_retention(RetentionPolicy {
                max_size_bytes: 100 * 1024 * 1024,
                max_lines_per_process: 4,
            });
        // The stale process emitted in the past and has not written
        // since; the per-process pass should still trim it.
        let batch: Vec<LogLine> = (0..20)
            .map(|i| line(i as u64 * 10, "stale", None, &format!("s{i}")))
            .collect();
        storage.push_batch(batch).expect("push_batch");

        storage.enforce_retention().expect("retention");

        assert_eq!(process_row_count(&storage.conn, "stale"), 4);
    }

    #[test]
    fn enforce_retention_trims_oldest_for_size_budget() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        // Push enough rows that the size sweep must iterate the chunked
        // delete loop at least twice. A single chunk deletes
        // `RETENTION_CHUNK` rows, so a smaller dataset would either be
        // wiped in one pass or not need pruning at all.
        let payload = "x".repeat(1_024);
        let total_rows = (RETENTION_CHUNK as usize) * 5;
        let batch: Vec<LogLine> = (0..total_rows)
            .map(|i| line(i as u64, "web", None, &payload))
            .collect();
        storage.push_batch(batch).expect("push_batch");

        let page_size = storage.read_pragma_int("page_size").expect("page_size");
        let before = storage.logical_data_bytes(page_size).expect("logical");
        assert!(before > 1_000_000, "expected sizeable DB, got {before}");

        // Half-of-original budget should leave the loop with rows remaining
        // because each chunked pass removes ~1/5 of the data.
        let budget = (before as usize) / 2;
        storage = storage.with_retention(RetentionPolicy {
            max_size_bytes: budget,
            max_lines_per_process: 1_000_000,
        });
        storage.enforce_retention().expect("retention");

        let after = storage.logical_data_bytes(page_size).expect("logical");
        assert!(
            after <= budget as i64,
            "logical size {after} should be at or under budget {budget}",
        );

        let remaining = row_count(&storage.conn);
        assert!(
            remaining > 0 && (remaining as usize) < total_rows,
            "expected partial trim, got {remaining} of {total_rows}",
        );

        // Surviving rows are the most recent ones: their ids are larger
        // than any deleted row, and ascending-order id is the insert order.
        let ids = ids_for_process(&storage.conn, "web");
        let first_id = *ids.first().expect("at least one surviving row");
        assert!(
            first_id > 1,
            "oldest surviving id {first_id} should be past the deleted prefix",
        );
    }

    #[test]
    fn enforce_retention_size_sweep_bails_when_empty() {
        let mut storage = SqliteLogStorage::open_in_memory()
            .expect("open")
            .with_retention(RetentionPolicy {
                max_size_bytes: 1,
                max_lines_per_process: 1_000,
            });
        // No rows: nothing to delete, so the loop must terminate cleanly
        // even though the empty DB can be larger than the absurd budget.
        storage.enforce_retention().expect("retention");
        assert_eq!(row_count(&storage.conn), 0);
    }

    // ---------- db_path_for_config ----------

    #[test]
    fn db_path_in_base_keys_off_canonical_config_path() {
        let base = tempdir().expect("tempdir");
        // Use a path that does not exist on disk so canonicalize falls
        // through to the literal value; deterministic regardless of CWD.
        let cfg = PathBuf::from("/tmp/zaz-test-config-a/zaz.toml");
        let p1 = db_path_in_base(base.path(), &cfg);
        let p2 = db_path_in_base(base.path(), &cfg);
        assert_eq!(p1, p2, "same config path should resolve to same DB path");

        let cfg2 = PathBuf::from("/tmp/zaz-test-config-b/zaz.toml");
        let p3 = db_path_in_base(base.path(), &cfg2);
        assert_ne!(
            p1, p3,
            "different config paths should resolve to different DB paths"
        );

        // Layout: <base>/zaz/logs/<16-hex>.sqlite3
        assert!(p1.starts_with(base.path().join("zaz").join("logs")));
        assert_eq!(p1.extension().and_then(|e| e.to_str()), Some("sqlite3"));
        let stem = p1.file_stem().and_then(|s| s.to_str()).expect("stem");
        assert_eq!(stem.len(), 16);
        assert!(stem.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn db_path_in_base_creates_logs_directory_with_0o700() {
        let base = tempdir().expect("tempdir");
        let cfg = PathBuf::from("/tmp/zaz-test-dir-perm/zaz.toml");
        let _ = db_path_in_base(base.path(), &cfg);

        let logs_dir = base.path().join("zaz").join("logs");
        assert!(logs_dir.is_dir());
        let meta = std::fs::metadata(&logs_dir).expect("metadata");
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "expected 0o700, got {mode:o}");
    }

    /// The schema as the first build wrote it, with no `silenced` column. Written out here so a
    /// change to the live DDL cannot quietly change what the migration tests start from.
    const V1_DDL: &str = "CREATE TABLE log_entries (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             timestamp_ms INTEGER NOT NULL,
             process TEXT NOT NULL,
             group_name TEXT,
             source TEXT NOT NULL,
             output_kind TEXT NOT NULL,
             content TEXT NOT NULL
         );
         CREATE INDEX log_entries_process_id_idx ON log_entries(process, id);
         CREATE INDEX log_entries_time_id_idx ON log_entries(timestamp_ms, id);
         CREATE INDEX log_entries_group_id_idx ON log_entries(group_name, id);
         PRAGMA user_version = 1;";

    /// Write a file the way the first build left it, holding one row.
    fn write_v1_file(path: &Path) {
        let conn = Connection::open(path).expect("open v1 file");
        apply_pragmas(&conn).expect("pragmas");
        conn.execute_batch(V1_DDL).expect("v1 schema");
        conn.execute(
            "INSERT INTO log_entries
                (timestamp_ms, process, group_name, source, output_kind, content)
             VALUES (1000, 'old', NULL, 'process', 'stdout', 'from the first build')",
            (),
        )
        .expect("v1 row");
    }

    fn has_silenced(conn: &Connection) -> bool {
        has_column(conn, "log_entries", "silenced").expect("read columns")
    }

    #[test]
    fn a_version_1_file_gains_the_column_at_open_and_keeps_its_version_and_rows() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        write_v1_file(&path);

        let storage = SqliteLogStorage::open(&path).expect("open");

        assert!(has_silenced(&storage.conn));
        assert_eq!(user_version(&storage.conn), 1);
        let rows = storage.query(LogQuery::all()).expect("query");
        assert_eq!(rows.logs.len(), 1);
        assert_eq!(rows.logs[0].content, "from the first build");
        assert!(!rows.logs[0].silenced);
    }

    #[test]
    fn a_file_that_has_the_column_opens_again_and_a_fresh_file_gets_it() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");

        let first = SqliteLogStorage::open(&path).expect("fresh open");
        assert!(has_silenced(&first.conn), "a fresh file gets the column");
        assert_eq!(user_version(&first.conn), 1);
        drop(first);

        let second = SqliteLogStorage::open(&path).expect("reopen");
        assert!(has_silenced(&second.conn));
    }

    /// Catches a write or a read that leaves the mark out. Every way to read a line goes through
    /// its own SELECT.
    #[test]
    fn the_continued_mark_is_stored_and_read_back_by_every_read() {
        let mut storage = SqliteLogStorage::open_in_memory().expect("open");
        storage
            .push_batch(vec![
                line(100, "web", None, "first"),
                line(100, "web", None, "second").with_continued(true),
            ])
            .expect("push");

        let page = NumberedRead::Page {
            process: None,
            after: Some(0),
            before: None,
            limit: 10,
            exclude_silenced: false,
        };
        let numbered = storage.read_numbered(&page).expect("page");
        let numbers: Vec<u64> = numbered.lines.iter().map(|l| l.number).collect();
        assert_eq!(numbers, [1, 2]);

        for (read, lines) in [
            ("page", numbered.lines.into_iter().map(|l| l.line).collect()),
            ("query", storage.query(LogQuery::all()).expect("query").logs),
            ("get one", storage.get("web", None).expect("get")),
            ("get all", storage.get("*", None).expect("get")),
        ] {
            let lines: Vec<LogLine> = lines;
            let marks: Vec<bool> = lines.iter().map(|l| l.continued).collect();
            assert_eq!(marks, [false, true], "{read}");
        }
    }

    /// The file of the build before this one has `silenced` and not `continued`.
    #[test]
    fn a_file_without_the_continued_column_gains_it_and_serves_an_older_build() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        write_v1_file(&path);
        let older = Connection::open(&path).expect("open as the older build");
        older
            .execute_batch("ALTER TABLE log_entries ADD COLUMN silenced INTEGER NOT NULL DEFAULT 0")
            .expect("the older build's column");

        let mut storage = SqliteLogStorage::open(&path).expect("open");
        assert!(has_column(&storage.conn, "log_entries", "continued").expect("columns"));
        assert_eq!(user_version(&storage.conn), 1);
        storage
            .push(line(2_000, "new", None, "piece").with_continued(true))
            .expect("push");

        older
            .execute(
                "INSERT INTO log_entries
                    (timestamp_ms, process, group_name, source, output_kind, content, silenced)
                 VALUES (3000, 'older', NULL, 'process', 'stdout', 'whole', 1)",
                (),
            )
            .expect("the older build's INSERT");
        let read: i64 = older
            .query_row(
                "SELECT COUNT(content) FROM log_entries WHERE silenced = 0",
                (),
                |row| row.get(0),
            )
            .expect("the older build's SELECT");
        assert_eq!(read, 2);

        let rows = storage.query(LogQuery::all()).expect("query").logs;
        let marks: Vec<(&str, bool)> = rows
            .iter()
            .map(|l| (l.content.as_str(), l.continued))
            .collect();
        assert_eq!(
            marks,
            [
                ("from the first build", false),
                ("piece", true),
                ("whole", false)
            ]
        );
    }

    #[test]
    fn an_up_to_date_file_opens_while_another_connection_holds_the_write_lock() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        drop(SqliteLogStorage::open(&path).expect("first open"));

        let holder = Connection::open(&path).expect("holder");
        holder
            .execute_batch("BEGIN IMMEDIATE")
            .expect("hold the write lock");

        let conn = Connection::open(&path).expect("second connection");
        conn.busy_timeout(Duration::ZERO).expect("no wait");
        migrate(&conn, &path).expect("an up-to-date file needs no write lock");
    }

    /// What an older build runs against its own columns, written as literals. Those builds name
    /// their columns in every INSERT and SELECT, and delete by id in retention. The new table must
    /// serve all of it, and store 0 for the column the INSERT does not name.
    #[test]
    fn statements_that_name_only_the_version_1_columns_still_work_on_the_new_table() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        write_v1_file(&path);
        let storage = SqliteLogStorage::open(&path).expect("open");
        let conn = &storage.conn;

        conn.execute(
            "INSERT INTO log_entries
                (timestamp_ms, process, group_name, source, output_kind, content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (
                2_000_i64,
                "older",
                Some("g"),
                "process",
                "stderr",
                "written by the old build",
            ),
        )
        .expect("a version 1 INSERT");

        let (process, kind, content): (String, String, String) = conn
            .query_row(
                "SELECT timestamp_ms, process, group_name, source, output_kind, content
                 FROM log_entries WHERE process = 'older' ORDER BY timestamp_ms ASC, id ASC",
                (),
                |row| Ok((row.get(1)?, row.get(4)?, row.get(5)?)),
            )
            .expect("a version 1 SELECT");
        assert_eq!(
            (process.as_str(), kind.as_str(), content.as_str()),
            ("older", "stderr", "written by the old build")
        );

        let stored: i64 = conn
            .query_row(
                "SELECT silenced FROM log_entries WHERE process = 'older'",
                (),
                |row| row.get(0),
            )
            .expect("read the new column");
        assert_eq!(stored, 0);

        let deleted = conn
            .execute(
                "DELETE FROM log_entries
                 WHERE id IN (SELECT id FROM log_entries WHERE process = ?1 ORDER BY id ASC LIMIT ?2)",
                rusqlite::params!["older", 1_i64],
            )
            .expect("a version 1 retention delete");
        assert_eq!(deleted, 1);
    }

    /// Two openers that both read a missing column must not both add it. The second would fail on
    /// a duplicate column. The immediate transaction and the reread under it prevent that. The
    /// rounds cannot prove a rarer interleaving is absent.
    #[test]
    fn two_openers_at_once_on_a_version_1_file_without_the_column_both_open() {
        const OPENERS: usize = 6;
        const ROUNDS: usize = 20;

        let dir = tempdir().expect("tempdir");
        for round in 0..ROUNDS {
            let path = dir.path().join(format!("logs-{round}.sqlite3"));
            write_v1_file(&path);

            let barrier = std::sync::Arc::new(std::sync::Barrier::new(OPENERS));
            let handles: Vec<_> = (0..OPENERS)
                .map(|_| {
                    let path = path.clone();
                    let barrier = barrier.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        SqliteLogStorage::open(&path)
                            .map(|s| (has_silenced(&s.conn), user_version(&s.conn)))
                    })
                })
                .collect();

            for handle in handles {
                let (has, version) = handle
                    .join()
                    .expect("opener thread panicked")
                    .unwrap_or_else(|e| panic!("round {round}: open failed: {e}"));
                assert!(has, "round {round}");
                assert_eq!(version, 1, "round {round}");
            }
        }
    }

    #[test]
    fn a_write_lock_held_past_the_timeout_fails_naming_the_database_and_what_to_do() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("logs.sqlite3");
        write_v1_file(&path);

        let holder = Connection::open(&path).expect("holder");
        holder
            .execute_batch("BEGIN IMMEDIATE")
            .expect("hold the write lock");

        let conn = Connection::open(&path).expect("second connection");
        conn.busy_timeout(Duration::from_millis(50))
            .expect("short wait");
        let err = migrate(&conn, &path).expect_err("the lock is held");

        let message = err.to_string();
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(
            message.contains("another zaz process may hold it"),
            "{message}"
        );
        let hint = crate::DaemonError::from(err).hint().expect("a hint");
        assert!(hint.contains("wait for the other zaz process"), "{hint}");
    }
}

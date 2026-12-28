//! The SQLite store of one config's records, and the lock file that guards it.

use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use rusqlite::{params, params_from_iter, Connection, OpenFlags};
use sha2::{Digest, Sha256};
use zaz_process::Usage;

use super::{Limits, Record, RecordKind, RunEnd, Stopper, StoredRecord, TriggerKind, WriterKind};
use crate::error::RecordsError;
use crate::sqlite;
use crate::time::EpochMillis;

/// Raised only by a change an older build must not write through. A nullable column that older
/// builds can leave out is added by detection instead.
pub(super) const CURRENT_VERSION: i32 = 1;

const CONFIG_PATH_KEY: &str = "config_path";

/// The columns of `records` that the table did not start with, in the order they were added. All are
/// nullable integers.
const ADDED_COLUMNS: &[&str] = &[
    "ready_ms",
    "cpu_user_us",
    "cpu_system_us",
    "peak_rss_bytes",
    "minor_faults",
    "major_faults",
    "block_input",
    "block_output",
];

/// The store of the config at `config_path`, under the state directory `state_base`.
///
/// The name is a digest of the canonical path's bytes, so it does not change with the toolchain
/// that built zaz.
pub fn store_path(state_base: &Path, config_path: &Path) -> PathBuf {
    let digest = Sha256::digest(canonical(config_path).as_os_str().as_bytes());
    let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();

    state_base
        .join("zaz")
        .join("records")
        .join(format!("{name}.db"))
}

fn canonical(config_path: &Path) -> PathBuf {
    config_path
        .canonicalize()
        .unwrap_or_else(|_| config_path.to_path_buf())
}

pub(super) fn lock_path(db: &Path) -> PathBuf {
    db.with_extension("lock")
}

fn file_id(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn path_id(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|m| file_id(&m))
}

fn io_error(path: &Path) -> impl FnOnce(std::io::Error) -> RecordsError + '_ {
    move |source| RecordsError::Io {
        path: path.to_path_buf(),
        source,
    }
}

pub(super) fn sql_error(path: &Path) -> impl FnOnce(rusqlite::Error) -> RecordsError + '_ {
    move |source| RecordsError::Sqlite {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Hold {
    Shared,
    Exclusive,
}

/// How long to pause before the next try for a lock. The random part keeps two processes that
/// want the same lock from trying in step.
fn lock_pause(tries: u32) -> Duration {
    let step = 2u64 << tries.min(5);
    let mut random = [0u8; 1];
    let jitter = match getrandom::fill(&mut random) {
        Ok(()) => u64::from(random[0]),
        Err(_) => u64::from(std::process::id()),
    };

    Duration::from_millis(step + jitter % step)
}

/// Take the lock on the file at `path`, waiting up to `wait`.
///
/// A sweep removes a lock file while holding it. A lock taken on the removed file guards nothing, so
/// the file at `path` is compared with the locked one, and the lock is taken again when they differ.
pub(super) fn lock_file(
    path: &Path,
    hold: Hold,
    create: bool,
    wait: Duration,
) -> Result<Flock<File>, RecordsError> {
    let deadline = Instant::now() + wait;
    let mut tries = 0;

    loop {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(io_error(path))?;
        let arg = match hold {
            Hold::Shared => FlockArg::LockSharedNonblock,
            Hold::Exclusive => FlockArg::LockExclusiveNonblock,
        };

        match Flock::lock(file, arg) {
            Ok(lock) => {
                let locked = lock.metadata().map_err(io_error(path))?;
                if path_id(path) == Some(file_id(&locked)) {
                    return Ok(lock);
                }
            }
            Err((_, Errno::EWOULDBLOCK)) => {}
            Err((_, errno)) => return Err(io_error(path)(errno.into())),
        }

        if Instant::now() >= deadline {
            return Err(RecordsError::Locked {
                path: path.to_path_buf(),
            });
        }

        std::thread::sleep(lock_pause(tries));
        tries += 1;
    }
}

fn open_db(path: &Path, flags: OpenFlags, limits: &Limits) -> Result<Connection, RecordsError> {
    let conn = Connection::open_with_flags(path, flags).map_err(sql_error(path))?;
    conn.busy_timeout(limits.busy_timeout)
        .map_err(sql_error(path))?;
    sqlite::switch_to_wal(&conn, limits.busy_timeout).map_err(sql_error(path))?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(sql_error(path))?;

    Ok(conn)
}

fn check_version(path: &Path, conn: &Connection) -> Result<i32, RecordsError> {
    let version = sqlite::read_user_version(conn).map_err(sql_error(path))?;
    if version > CURRENT_VERSION {
        return Err(RecordsError::Newer {
            path: path.to_path_buf(),
            version,
        });
    }

    Ok(version)
}

/// Bring the store up to [`CURRENT_VERSION`].
///
/// Every holder of a store keeps its lock shared, so the exclusive lock means that no process is
/// writing in the old format.
fn raise(path: &Path, config_path: &Path, limits: &Limits) -> Result<(), RecordsError> {
    let _lock = lock_file(&lock_path(path), Hold::Exclusive, true, limits.lock_wait)?;
    let conn = open_db(path, OpenFlags::default(), limits)?;
    let tx = sqlite::begin_immediate(&conn).map_err(sql_error(path))?;

    if check_version(path, &tx)? < CURRENT_VERSION {
        tx.execute_batch(
            "CREATE TABLE records (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 kind TEXT NOT NULL,
                 group_name TEXT NOT NULL,
                 name TEXT NOT NULL,
                 command TEXT,
                 started_ms INTEGER,
                 finished_ms INTEGER,
                 duration_ms INTEGER,
                 end_kind TEXT,
                 exit_code INTEGER,
                 signal INTEGER,
                 end_text TEXT,
                 stop_reason TEXT,
                 writer TEXT,
                 version TEXT,
                 trigger_kind TEXT,
                 spawned TEXT,
                 ready_ms INTEGER,
                 cpu_user_us INTEGER,
                 cpu_system_us INTEGER,
                 peak_rss_bytes INTEGER,
                 minor_faults INTEGER,
                 major_faults INTEGER,
                 block_input INTEGER,
                 block_output INTEGER
             );
             CREATE INDEX records_process ON records (kind, group_name, name, id);
             CREATE TABLE store (key TEXT PRIMARY KEY, value BLOB);",
        )
        .map_err(sql_error(path))?;
        tx.execute(
            "INSERT INTO store (key, value) VALUES (?1, ?2)",
            params![
                CONFIG_PATH_KEY,
                canonical(config_path).into_os_string().into_vec()
            ],
        )
        .map_err(sql_error(path))?;
        tx.pragma_update(None, "user_version", CURRENT_VERSION)
            .map_err(sql_error(path))?;
    }

    tx.commit().map_err(sql_error(path))
}

/// Add the columns that a build before them left out. Older builds name the columns they insert,
/// so they go on writing to the store.
fn add_missing_columns(path: &Path, conn: &Connection) -> Result<(), RecordsError> {
    let missing = |conn: &Connection| -> Result<Vec<&str>, RecordsError> {
        let mut missing = Vec::new();
        for &column in ADDED_COLUMNS {
            if !sqlite::has_column(conn, "records", column).map_err(sql_error(path))? {
                missing.push(column);
            }
        }

        Ok(missing)
    };
    if missing(conn)?.is_empty() {
        return Ok(());
    }

    // Looked at again under the write lock, since another process may have just added some.
    let tx = sqlite::begin_immediate(conn).map_err(sql_error(path))?;
    for column in missing(&tx)? {
        tx.execute_batch(&format!("ALTER TABLE records ADD COLUMN {column} INTEGER"))
            .map_err(sql_error(path))?;
    }

    tx.commit().map_err(sql_error(path))
}

/// The config a store belongs to, when it says.
pub(super) fn config_path_of(conn: &Connection) -> Option<PathBuf> {
    conn.query_row(
        "SELECT value FROM store WHERE key = ?1",
        [CONFIG_PATH_KEY],
        |row| row.get::<_, Vec<u8>>(0),
    )
    .ok()
    .map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

/// An open store. The lock is held for as long as the connection is, and the connection closes
/// first.
pub(super) struct Store {
    pub(super) conn: Connection,
    lock: Flock<File>,
    pub(super) path: PathBuf,
    db_id: Option<(u64, u64)>,
}

impl Store {
    pub(super) fn open(
        path: &Path,
        config_path: &Path,
        limits: &Limits,
    ) -> Result<Self, RecordsError> {
        if let Some(dir) = path.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(io_error(dir))?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(io_error(dir))?;
        }

        // A second pass opens what the raise left, or what another process raised while this one
        // waited for the exclusive lock. That process keeps its own lock shared for as long as it
        // has the store open, so the wait then runs out.
        let mut refused = None;

        for _ in 0..2 {
            let lock = lock_file(&lock_path(path), Hold::Shared, true, limits.lock_wait)?;
            let conn = open_db(path, OpenFlags::default(), limits)?;

            if check_version(path, &conn)? == CURRENT_VERSION {
                add_missing_columns(path, &conn)?;

                return Ok(Self {
                    conn,
                    lock,
                    path: path.to_path_buf(),
                    db_id: path_id(path),
                });
            }

            if let Some(error) = refused.take() {
                return Err(error);
            }

            // A lock cannot change from shared to exclusive without a gap, so nothing is kept
            // across the change. The next pass rereads all of it.
            drop(conn);
            drop(lock);
            match raise(path, config_path, limits) {
                Ok(()) => {}
                Err(e @ RecordsError::Locked { .. }) => refused = Some(e),
                Err(e) => return Err(e),
            }
        }

        Err(RecordsError::Locked {
            path: lock_path(path),
        })
    }

    /// Whether the files this store has open are still the ones at its paths. A user who deletes a
    /// store would otherwise have every later record written to a file that is gone.
    pub(super) fn still_current(&self) -> bool {
        let locked = self.lock.metadata().ok().map(|m| file_id(&m));

        path_id(&self.path) == self.db_id && path_id(&lock_path(&self.path)) == locked
    }

    /// Insert `records` in one transaction, in order.
    pub(super) fn insert<'a>(
        &self,
        records: impl Iterator<Item = &'a Record>,
        writer: WriterKind,
    ) -> Result<(), RecordsError> {
        let path = &self.path;
        let tx = sqlite::begin_immediate(&self.conn).map_err(sql_error(path))?;

        {
            let mut insert = tx
                .prepare_cached(
                    "INSERT INTO records (kind, group_name, name, command, started_ms,
                         finished_ms, duration_ms, end_kind, exit_code, signal, end_text,
                         stop_reason, writer, version, trigger_kind, spawned, ready_ms, cpu_user_us,
                         cpu_system_us, peak_rss_bytes, minor_faults, major_faults, block_input,
                         block_output)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                         ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
                )
                .map_err(sql_error(path))?;

            for record in records {
                let (end_kind, exit_code, signal, end_text) = end_columns(&record.end);
                let spawned = (!record.spawned.is_empty())
                    .then(|| serde_json::to_string(&record.spawned).unwrap_or_default());
                let usage = record.usage;

                insert
                    .execute(params![
                        record.kind.as_str(),
                        record.group,
                        record.name,
                        record.command,
                        signed(record.started.as_millis()),
                        signed(record.finished.as_millis()),
                        millis(record.duration),
                        end_kind,
                        exit_code,
                        signal,
                        end_text,
                        record.stopper.map(Stopper::as_str),
                        writer.as_str(),
                        env!("CARGO_PKG_VERSION"),
                        record.trigger.map(TriggerKind::as_str),
                        spawned,
                        record.ready.map(millis),
                        usage.map(|u| micros(u.cpu_user)),
                        usage.map(|u| micros(u.cpu_system)),
                        usage.map(|u| signed(u.peak_rss_bytes)),
                        usage.map(|u| signed(u.minor_faults)),
                        usage.map(|u| signed(u.major_faults)),
                        usage.map(|u| signed(u.block_input)),
                        usage.map(|u| signed(u.block_output)),
                    ])
                    .map_err(sql_error(path))?;
            }
        }

        tx.commit().map_err(sql_error(path))
    }
}

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn millis(duration: Duration) -> i64 {
    signed(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}

fn micros(duration: Duration) -> i64 {
    signed(u64::try_from(duration.as_micros()).unwrap_or(u64::MAX))
}

type EndColumns<'a> = (&'static str, Option<i32>, Option<i32>, Option<&'a str>);

fn end_columns(end: &RunEnd) -> EndColumns<'_> {
    match end {
        RunEnd::Exited(code) => ("exit", Some(*code), None, None),
        RunEnd::Signaled(signal) => ("signal", None, Some(*signal), None),
        RunEnd::NeverSpawned(why) => ("never_spawned", None, None, Some(why)),
        RunEnd::Unobserved(why) => ("unobserved", None, None, Some(why)),
        RunEnd::Ready => ("ready", None, None, None),
        RunEnd::Failed => ("failed", None, None, None),
        RunEnd::Cut => ("cut", None, None, None),
        RunEnd::Unknown => ("unknown", None, None, None),
    }
}

fn parse_end(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunEnd> {
    let kind: Option<String> = row.get("end_kind")?;
    let exit_code: Option<i32> = row.get("exit_code")?;
    let signal: Option<i32> = row.get("signal")?;
    let text = || -> rusqlite::Result<String> {
        Ok(row
            .get::<_, Option<String>>("end_text")?
            .unwrap_or_default())
    };

    Ok(match (kind.as_deref(), exit_code, signal) {
        (Some("exit"), Some(code), _) => RunEnd::Exited(code),
        (Some("signal"), _, Some(signal)) => RunEnd::Signaled(signal),
        (Some("never_spawned"), _, _) => RunEnd::NeverSpawned(text()?),
        (Some("unobserved"), _, _) => RunEnd::Unobserved(text()?),
        (Some("ready"), _, _) => RunEnd::Ready,
        (Some("failed"), _, _) => RunEnd::Failed,
        (Some("cut"), _, _) => RunEnd::Cut,
        _ => RunEnd::Unknown,
    })
}

/// A record holds all of its usage or none of it, so a record with any part absent has none.
fn parse_usage(
    column: impl Fn(&str) -> rusqlite::Result<Option<u64>>,
) -> rusqlite::Result<Option<Usage>> {
    let (
        Some(cpu_user),
        Some(cpu_system),
        Some(peak_rss_bytes),
        Some(minor_faults),
        Some(major_faults),
        Some(block_input),
        Some(block_output),
    ) = (
        column("cpu_user_us")?,
        column("cpu_system_us")?,
        column("peak_rss_bytes")?,
        column("minor_faults")?,
        column("major_faults")?,
        column("block_input")?,
        column("block_output")?,
    )
    else {
        return Ok(None);
    };

    Ok(Some(Usage {
        cpu_user: Duration::from_micros(cpu_user),
        cpu_system: Duration::from_micros(cpu_system),
        peak_rss_bytes,
        minor_faults,
        major_faults,
        block_input,
        block_output,
    }))
}

fn parse_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredRecord> {
    let unsigned = |column: &str| -> rusqlite::Result<u64> {
        let value: Option<i64> = row.get(column)?;
        Ok(value.and_then(|v| u64::try_from(v).ok()).unwrap_or(0))
    };
    let text = |column: &str| -> rusqlite::Result<Option<String>> { row.get(column) };
    let spawned = text("spawned")?
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default();

    // A reader does not alter a store, so one written before a column was added has none to read.
    let added = |column: &str| -> rusqlite::Result<Option<u64>> {
        match row.get::<_, Option<i64>>(column) {
            Ok(value) => Ok(value.and_then(|v| u64::try_from(v).ok())),
            Err(rusqlite::Error::InvalidColumnName(_)) => Ok(None),
            Err(e) => Err(e),
        }
    };
    let ready = added("ready_ms")?;

    Ok(StoredRecord {
        id: row.get("id")?,
        record: Record {
            kind: RecordKind::parse(&text("kind")?.unwrap_or_default()),
            group: text("group_name")?.unwrap_or_default(),
            name: text("name")?.unwrap_or_default(),
            command: text("command")?,
            started: EpochMillis::from_millis(unsigned("started_ms")?),
            finished: EpochMillis::from_millis(unsigned("finished_ms")?),
            duration: Duration::from_millis(unsigned("duration_ms")?),
            ready: ready.map(Duration::from_millis),
            usage: parse_usage(added)?,
            end: parse_end(row)?,
            stopper: text("stop_reason")?.map(|reason| Stopper::parse(&reason)),
            trigger: text("trigger_kind")?.map(|kind| TriggerKind::parse(&kind)),
            spawned,
        },
        writer: WriterKind::parse(&text("writer")?.unwrap_or_default()),
        version: text("version")?.unwrap_or_default(),
    })
}

/// A store opened to be read. The connection closes before the lock is let go.
struct Reading {
    conn: Connection,
    _lock: Flock<File>,
}

/// Open the store at `path` to read it. None when its writer has yet to finish creating it.
fn open_for_read(path: &Path) -> Result<Option<Reading>, RecordsError> {
    let limits = Limits::default();
    let lock = lock_file(&lock_path(path), Hold::Shared, false, limits.lock_wait)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = open_db(path, flags, &limits)?;
    let reading = Reading { conn, _lock: lock };

    if check_version(path, &reading.conn)? < CURRENT_VERSION {
        return Ok(None);
    }

    Ok(Some(reading))
}

fn select(
    path: &Path,
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<StoredRecord>, RecordsError> {
    let mut statement = conn.prepare(sql).map_err(sql_error(path))?;
    let rows = statement
        .query_map(params, parse_row)
        .map_err(sql_error(path))?;

    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error(path))
}

/// The records of `kinds` in the store at `path`, newest first.
pub fn read_records(path: &Path, kinds: &[RecordKind]) -> Result<Vec<StoredRecord>, RecordsError> {
    let Some(reading) = open_for_read(path)? else {
        return Ok(Vec::new());
    };

    let wanted: Vec<&str> = kinds
        .iter()
        .filter(|kind| **kind != RecordKind::Unknown)
        .map(|kind| kind.as_str())
        .collect();
    let marks = vec!["?"; wanted.len()].join(", ");

    select(
        path,
        &reading.conn,
        &format!("SELECT * FROM records WHERE kind IN ({marks}) ORDER BY id DESC"),
        params_from_iter(wanted),
    )
}

/// The records of one process in the store at `path`, newest first. None when there is no store
/// file, which is not the same as a store that cannot be read.
///
/// `page` keeps only the records with an id below its first value, and at most as many as its
/// second.
pub(super) fn read_process(
    path: &Path,
    kind: RecordKind,
    group: &str,
    name: &str,
    page: Option<(Option<i64>, usize)>,
) -> Result<Option<Vec<StoredRecord>>, RecordsError> {
    if !path.try_exists().map_err(io_error(path))? {
        return Ok(None);
    }
    let Some(reading) = open_for_read(path)? else {
        return Ok(Some(Vec::new()));
    };

    let (before, limit) = match page {
        Some((before, limit)) => (before, i64::try_from(limit).unwrap_or(i64::MAX)),
        // SQLite reads a negative limit as none.
        None => (None, -1),
    };

    select(
        path,
        &reading.conn,
        "SELECT * FROM records WHERE kind = ?1 AND group_name = ?2 AND name = ?3 AND id < ?4
         ORDER BY id DESC LIMIT ?5",
        params![
            kind.as_str(),
            group,
            name,
            before.unwrap_or(i64::MAX),
            limit
        ],
    )
    .map(Some)
}

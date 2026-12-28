use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use tempfile::TempDir;

use super::retention::{self, used_bytes};
use super::store::{lock_file, lock_path, Hold, Store, CURRENT_VERSION};
use super::*;
use crate::api::ApiResponse;
use crate::error::RecordsError;

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Fixture {
    dir: TempDir,
    config: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let config = dir.path().join("zaz.toml");
        std::fs::write(&config, "").unwrap();

        Self { dir, config }
    }

    fn path(&self) -> PathBuf {
        store_path(self.dir.path(), &self.config)
    }

    fn open(&self) -> Store {
        Store::open(&self.path(), &self.config, &quick()).unwrap()
    }

    fn recorder(&self, limits: Limits) -> Recorder {
        Recorder::open(self.path(), &self.config, WriterKind::Daemon, limits)
    }

    fn names(&self) -> Vec<String> {
        names(&self.path())
    }

    fn raw(&self) -> Connection {
        Connection::open(self.path()).unwrap()
    }
}

/// Limits short enough that a test sees a retry and a give-up without waiting long.
fn quick() -> Limits {
    Limits {
        backoff_min: Duration::from_millis(5),
        backoff_max: Duration::from_millis(20),
        lock_wait: Duration::from_millis(50),
        busy_timeout: Duration::from_millis(20),
        ..Limits::default()
    }
}

fn run(group: &str, name: &str) -> Record {
    Record {
        kind: RecordKind::Task,
        group: group.to_string(),
        name: name.to_string(),
        command: Some("make".to_string()),
        started: EpochMillis::from_millis(1_000),
        finished: EpochMillis::from_millis(3_000),
        duration: Duration::from_millis(1_500),
        ready: None,
        usage: None,
        end: RunEnd::Exited(0),
        stopper: None,
        trigger: None,
        spawned: Vec::new(),
    }
}

/// The names of the task records at `path`, oldest first.
fn names(path: &Path) -> Vec<String> {
    let mut records = read_records(path, &[RecordKind::Task]).unwrap_or_default();
    records.reverse();
    records.into_iter().map(|r| r.record.name).collect()
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn trim(store: &Store, limits: &Limits) {
    while retention::trim_step(&store.conn, limits).unwrap() {}
}

fn count(conn: &Connection, clause: &str) -> u64 {
    conn.query_row(
        &format!("SELECT COUNT(*) FROM records WHERE {clause}"),
        (),
        |row| row.get(0),
    )
    .unwrap()
}

/// Catches a store whose name moves with the toolchain, which would orphan every history. The
/// digest is `printf %s /nonexistent/zaz.toml | shasum -a 256`.
#[test]
fn the_store_is_named_by_the_sha256_of_the_config_path() {
    assert_eq!(
        store_path(Path::new("/state"), Path::new("/nonexistent/zaz.toml")),
        Path::new("/state/zaz/records")
            .join("1652248142d8d228ecedc28d75d04aaa227d7e0ecdcfffa6f0c43312efd13fbd.db")
    );
}

#[test]
fn records_survive_a_reopen_with_their_writer_and_version() {
    let fixture = Fixture::new();
    let mut full = run("g", "full");
    full.kind = RecordKind::Group;
    full.name = String::new();
    full.command = None;
    full.end = RunEnd::Cut;
    full.stopper = Some(Stopper::FileChange);
    full.trigger = Some(TriggerKind::Startup);
    full.spawned = vec![SpawnedProcess {
        kind: SpawnedKind::Service,
        name: "web".to_string(),
        command: "serve $PORT".to_string(),
    }];

    fixture
        .open()
        .insert([&run("g", "a"), &full].into_iter(), WriterKind::Daemon)
        .unwrap();
    fixture
        .open()
        .insert([&run("g", "b")].into_iter(), WriterKind::Task)
        .unwrap();

    let records = read_records(&fixture.path(), &[RecordKind::Task, RecordKind::Group]).unwrap();
    let got: Vec<&Record> = records.iter().map(|r| &r.record).collect();
    assert_eq!(got, [&run("g", "b"), &full, &run("g", "a")]);
    assert!(records.windows(2).all(|pair| pair[0].id > pair[1].id));
    assert_eq!(records[0].writer, WriterKind::Task);
    assert_eq!(records[1].writer, WriterKind::Daemon);
    assert_eq!(records[0].version, env!("CARGO_PKG_VERSION"));

    let dir = fixture.path().parent().unwrap().to_path_buf();
    let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
}

#[test]
fn every_end_reads_back_as_it_was_written() {
    let fixture = Fixture::new();
    let ends = [
        RunEnd::Exited(2),
        RunEnd::Signaled(15),
        RunEnd::NeverSpawned("no such shell".to_string()),
        RunEnd::Unobserved("wait failed".to_string()),
        RunEnd::Ready,
        RunEnd::Failed,
        RunEnd::Cut,
    ];
    let records: Vec<Record> = ends
        .iter()
        .map(|end| Record {
            end: end.clone(),
            ..run("g", "t")
        })
        .collect();
    fixture
        .open()
        .insert(records.iter(), WriterKind::Daemon)
        .unwrap();

    let mut got = read_records(&fixture.path(), &[RecordKind::Task]).unwrap();
    got.reverse();
    let got: Vec<RunEnd> = got.into_iter().map(|r| r.record.end).collect();
    assert_eq!(got, ends);
}

/// Catches an older zaz failing on what a newer one wrote, and a kind it does not know reaching a
/// task's records.
#[test]
fn values_a_newer_build_wrote_read_as_unknown() {
    let fixture = Fixture::new();
    drop(fixture.open());
    fixture
        .raw()
        .execute_batch(
            "ALTER TABLE records ADD COLUMN cpu_ms INTEGER;
             INSERT INTO records (kind, group_name, name, end_kind, stop_reason, writer,
                 trigger_kind, spawned, cpu_ms)
             VALUES ('task', 'g', 'new', 'paused', 'quota', 'robot', 'timer',
                 '[{\"kind\":\"hook\",\"name\":\"h\",\"command\":\"c\",\"extra\":1}]', 7);
             INSERT INTO records (kind, group_name, name) VALUES ('probe', 'g', 'new');",
        )
        .unwrap();

    // The older build also goes on writing to the store a newer one added a column to.
    fixture
        .open()
        .insert([&run("g", "old")].into_iter(), WriterKind::Daemon)
        .unwrap();

    let records = read_records(&fixture.path(), &[RecordKind::Task]).unwrap();
    assert_eq!(records.len(), 2);
    let newer = &records[1];
    assert_eq!(newer.record.end, RunEnd::Unknown);
    assert_eq!(newer.record.stopper, Some(Stopper::Unknown));
    assert_eq!(newer.record.trigger, Some(TriggerKind::Unknown));
    assert_eq!(newer.record.spawned[0].kind, SpawnedKind::Unknown);
    assert_eq!(newer.writer, WriterKind::Unknown);
}

#[test]
fn a_raise_waits_for_every_holder_of_the_store_to_let_go() {
    let fixture = Fixture::new();
    let path = fixture.path();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let holder = lock_file(&lock_path(&path), Hold::Shared, true, Duration::ZERO).unwrap();

    let refused = Store::open(&path, &fixture.config, &quick());
    assert!(matches!(refused, Err(RecordsError::Locked { .. })));
    let version: i32 = fixture
        .raw()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 0);

    drop(holder);
    drop(fixture.open());
    let version: i32 = fixture
        .raw()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, CURRENT_VERSION);
}

/// Catches an opener that waits for the raise lock behind the opener that raised the store, which
/// keeps its own lock for as long as it lives, and gives up on a store that is already current.
#[test]
fn openers_that_raise_one_store_at_once_all_get_it() {
    for _ in 0..10 {
        let fixture = Fixture::new();
        std::thread::scope(|scope| {
            let openers: Vec<_> = (0..4)
                .map(|_| {
                    scope
                        .spawn(|| Store::open(&fixture.path(), &fixture.config, &Limits::default()))
                })
                .collect();
            // Every store stays open until all of them are.
            let stores: Vec<_> = openers
                .into_iter()
                .map(|opener| opener.join().unwrap())
                .collect();
            for store in stores {
                store.unwrap();
            }
        });
    }
}

/// Covers a failed open: it keeps no lock, it sweeps nothing, and the records wait for the open
/// that succeeds.
#[test]
fn a_store_a_newer_build_raised_is_retried_without_holding_it() {
    let fixture = Fixture::new();
    drop(fixture.open());
    fixture
        .raw()
        .pragma_update(None, "user_version", CURRENT_VERSION + 1)
        .unwrap();
    let orphan = orphan_store(&fixture, "gone.toml", &[]);

    let recorder = fixture.recorder(quick());
    recorder.record(run("g", "a"));
    eventually("the open to fail", || recorder.unavailable().is_some());
    assert!(recorder.unavailable().unwrap().contains("newer zaz"));
    eventually("the lock to be free between tries", || {
        lock_file(
            &lock_path(&fixture.path()),
            Hold::Exclusive,
            false,
            Duration::ZERO,
        )
        .is_ok()
    });
    recorder.record(run("g", "b"));
    assert_eq!(recorder.counts(), (2, 0));
    assert!(orphan.exists());

    fixture
        .raw()
        .pragma_update(None, "user_version", CURRENT_VERSION)
        .unwrap();
    eventually("the records to be written", || recorder.counts() == (0, 0));
    assert_eq!(fixture.names(), ["a", "b"]);
    assert_eq!(recorder.unavailable(), None);
    eventually("the sweep", || !orphan.exists());
}

#[test]
fn writes_that_fail_after_a_good_open_wait_and_keep_their_order() {
    let fixture = Fixture::new();
    drop(fixture.open());
    let saboteur = fixture.raw();
    saboteur
        .execute_batch(
            "CREATE TRIGGER full BEFORE INSERT ON records
             BEGIN SELECT RAISE(FAIL, 'database or disk is full'); END",
        )
        .unwrap();

    let recorder = fixture.recorder(quick());
    recorder.record(run("g", "a"));
    recorder.record(run("g", "b"));
    eventually("recording to be unavailable", || {
        recorder.unavailable().is_some()
    });
    assert!(recorder.unavailable().unwrap().contains("disk is full"));
    recorder.record(run("g", "c"));

    saboteur.execute_batch("DROP TRIGGER full").unwrap();
    eventually("the records to be written", || recorder.counts() == (0, 0));
    assert_eq!(fixture.names(), ["a", "b", "c"]);
    assert_eq!(recorder.unavailable(), None);
}

#[test]
fn a_busy_store_is_written_once_it_is_free() {
    let fixture = Fixture::new();
    drop(fixture.open());
    let holder = fixture.raw();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();

    let recorder = fixture.recorder(quick());
    recorder.record(run("g", "a"));
    eventually("recording to be unavailable", || {
        recorder.unavailable().is_some()
    });

    holder.execute_batch("COMMIT").unwrap();
    eventually("the record to be written", || recorder.counts() == (0, 0));
    assert_eq!(fixture.names(), ["a"]);
}

/// A file stands where the store's directory goes, which stops every user. A mode would not stop
/// root, which CI runs as.
#[test]
fn a_store_that_cannot_be_made_is_retried_until_it_can_be() {
    let fixture = Fixture::new();
    let in_the_way = fixture.dir.path().join("zaz");
    std::fs::write(&in_the_way, "").unwrap();

    let recorder = fixture.recorder(quick());
    recorder.record(run("g", "a"));
    eventually("the open to fail", || recorder.unavailable().is_some());

    std::fs::remove_file(&in_the_way).unwrap();
    eventually("the record to be written", || recorder.counts() == (0, 0));
    assert_eq!(fixture.names(), ["a"]);
}

#[test]
fn a_store_deleted_while_open_is_made_again() {
    let fixture = Fixture::new();
    let recorder = fixture.recorder(quick());
    recorder.record(run("g", "a"));
    eventually("the first record", || recorder.counts() == (0, 0));

    std::fs::remove_file(fixture.path()).unwrap();
    recorder.record(run("g", "b"));
    eventually("the second record", || recorder.counts() == (0, 0));
    assert_eq!(fixture.names(), ["b"]);
}

#[test]
fn only_what_overflows_the_backlog_is_dropped_and_counted() {
    let fixture = Fixture::new();
    drop(fixture.open());
    let holder = fixture.raw();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();

    let recorder = fixture.recorder(Limits {
        backlog_records: 2,
        ..quick()
    });
    for name in ["a", "b", "c", "d"] {
        recorder.record(run("g", name));
    }
    eventually("the overflow", || recorder.counts() == (2, 2));

    holder.execute_batch("COMMIT").unwrap();
    eventually("the records to be written", || recorder.counts() == (0, 2));
    assert_eq!(fixture.names(), ["a", "b"]);
}

#[tokio::test]
async fn closing_writes_what_is_waiting() {
    let fixture = Fixture::new();
    for _ in 0..3 {
        orphan_store(&fixture, "gone.toml", &[]);
    }
    let recorder = fixture.recorder(Limits::default());
    for name in ["a", "b"] {
        recorder.record(run("g", name));
    }

    recorder.close().await;

    assert_eq!(fixture.names(), ["a", "b"]);
}

/// The store never takes the record, so only the bound can end the wait.
#[tokio::test]
async fn closing_is_bounded_when_the_store_takes_nothing() {
    let fixture = Fixture::new();
    drop(fixture.open());
    let holder = fixture.raw();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let flush = Duration::from_millis(100);
    let recorder = fixture.recorder(Limits { flush, ..quick() });
    recorder.record(run("g", "a"));

    let started = Instant::now();
    recorder.close().await;

    assert!(started.elapsed() >= flush);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(recorder.counts(), (1, 0));
}

#[test]
fn the_count_bound_holds_per_kind_group_and_name_in_short_batches() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let limits = Limits {
        records_per_process: 3,
        delete_batch: 2,
        ..Limits::default()
    };
    let mut group = run("g", "t");
    group.kind = RecordKind::Group;
    let records: Vec<Record> = vec![run("g", "t"); 8]
        .into_iter()
        .chain(vec![group; 2])
        .chain(vec![run("other", "t"); 3])
        .collect();
    store.insert(records.iter(), WriterKind::Daemon).unwrap();
    for _ in 0..5 {
        store
            .conn
            .execute(
                "INSERT INTO records (kind, group_name, name) VALUES ('probe', 'g', 't')",
                (),
            )
            .unwrap();
    }

    let mut before = count(&store.conn, "1");
    while retention::trim_step(&store.conn, &limits).unwrap() {
        let after = count(&store.conn, "1");
        assert!(before - after <= 2, "a batch deleted {}", before - after);
        before = after;
    }

    assert_eq!(count(&store.conn, "kind = 'task' AND group_name = 'g'"), 3);
    assert_eq!(count(&store.conn, "kind = 'group'"), 2);
    assert_eq!(count(&store.conn, "group_name = 'other'"), 3);
    assert_eq!(count(&store.conn, "kind = 'probe'"), 5);
    let kept: i64 = store
        .conn
        .query_row(
            "SELECT MIN(id) FROM records WHERE kind = 'task' AND group_name = 'g'",
            (),
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, 6, "the oldest go first");
}

/// Catches a service that crashes in a loop pushing out the lifetimes someone asked for.
#[test]
fn crash_restarts_are_bounded_apart_from_a_services_other_records() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let limits = Limits {
        records_per_process: 3,
        crash_restarts_per_process: 2,
        delete_batch: 2,
        ..Limits::default()
    };
    let of = |trigger| {
        let mut record = run("g", "s");
        record.kind = RecordKind::Service;
        record.trigger = trigger;
        record
    };
    let mut records = vec![of(Some(TriggerKind::Startup)); 2];
    records.extend(vec![of(None); 2]);
    records.extend(vec![of(Some(TriggerKind::CrashRestart)); 5]);
    store.insert(records.iter(), WriterKind::Daemon).unwrap();

    trim(&store, &limits);

    let crashes = "trigger_kind = 'crash_restart'";
    assert_eq!(count(&store.conn, crashes), 2);
    assert_eq!(count(&store.conn, &format!("{crashes} AND id >= 8")), 2);
    assert_eq!(count(&store.conn, &format!("NOT ifnull({crashes}, 0)")), 3);
}

/// A store made before service records has no column for the time to ready. Catches it failing
/// to read, or to take a record, after an upgrade.
#[test]
fn a_store_without_the_ready_column_is_read_and_then_given_it() {
    let fixture = Fixture::new();
    let store = fixture.open();
    store
        .insert([run("g", "old")].iter(), WriterKind::Daemon)
        .unwrap();
    drop(store);
    fixture
        .raw()
        .execute_batch("ALTER TABLE records DROP COLUMN ready_ms")
        .unwrap();

    let read = read_records(&fixture.path(), &[RecordKind::Task]).unwrap();
    assert_eq!(read[0].record, run("g", "old"));

    let mut ready = run("g", "new");
    ready.ready = Some(Duration::from_millis(250));
    let store = fixture.open();
    store
        .insert([ready.clone()].iter(), WriterKind::Daemon)
        .unwrap();

    let read = read_records(&fixture.path(), &[RecordKind::Task]).unwrap();
    assert_eq!(read[0].record, ready);
    assert_eq!(read[1].record, run("g", "old"));
}

/// A store made before resource usage has none of its columns, and one that a build left part way
/// may have some. Catches either failing to read, or to take a record.
#[test]
fn a_store_without_the_usage_columns_is_read_and_then_given_them() {
    const COLUMNS: [&str; 7] = [
        "cpu_user_us",
        "cpu_system_us",
        "peak_rss_bytes",
        "minor_faults",
        "major_faults",
        "block_input",
        "block_output",
    ];
    let used = Usage {
        cpu_user: Duration::from_micros(1),
        cpu_system: Duration::from_micros(2),
        peak_rss_bytes: 3,
        minor_faults: 4,
        major_faults: 5,
        block_input: 6,
        block_output: 7,
    };
    let with_usage = |name: &str| Record {
        usage: Some(used),
        ..run("g", name)
    };

    for missing in [&COLUMNS[..], &COLUMNS[3..]] {
        let fixture = Fixture::new();
        fixture
            .open()
            .insert([with_usage("old")].iter(), WriterKind::Daemon)
            .unwrap();
        for column in missing {
            fixture
                .raw()
                .execute_batch(&format!("ALTER TABLE records DROP COLUMN {column}"))
                .unwrap();
        }

        let read = read_records(&fixture.path(), &[RecordKind::Task]).unwrap();
        assert_eq!(read[0].record, run("g", "old"), "{missing:?}");

        fixture
            .open()
            .insert([with_usage("new")].iter(), WriterKind::Daemon)
            .unwrap();

        let read = read_records(&fixture.path(), &[RecordKind::Task]).unwrap();
        assert_eq!(read[0].record, with_usage("new"), "{missing:?}");
        assert_eq!(read[1].record, run("g", "old"), "{missing:?}");
    }
}

/// Catches eviction by age alone, which would take a rarely run task's history first.
#[test]
fn the_size_cap_takes_from_the_process_with_the_most_bytes() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let long = |name: &str| Record {
        command: Some("x".repeat(400)),
        ..run("g", name)
    };
    let records: Vec<Record> = vec![long("rare"); 5]
        .into_iter()
        .chain(vec![long("busy"); 2_000])
        .collect();
    store.insert(records.iter(), WriterKind::Daemon).unwrap();
    let limits = Limits {
        max_bytes: 256 * 1024,
        ..Limits::default()
    };
    assert!(used_bytes(&store.conn).unwrap() > limits.max_bytes);

    trim(&store, &limits);

    assert!(used_bytes(&store.conn).unwrap() <= limits.max_bytes);
    assert_eq!(count(&store.conn, "name = 'rare'"), 5);
    let busy = count(&store.conn, "name = 'busy'");
    assert!(busy > 100, "evicted far past the cap, {busy} left");
    let newest: i64 = store
        .conn
        .query_row("SELECT MAX(id) FROM records", (), |row| row.get(0))
        .unwrap();
    assert_eq!(newest, 2_005);
}

#[test]
fn no_record_is_deleted_for_its_age() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let ancient = Record {
        started: EpochMillis::from_millis(1),
        finished: EpochMillis::from_millis(2),
        ..run("g", "monthly")
    };
    store
        .insert([&ancient].into_iter(), WriterKind::Daemon)
        .unwrap();

    trim(&store, &Limits::default());

    assert_eq!(count(&store.conn, "1"), 1);
}

#[test]
fn retention_runs_while_the_store_stays_open() {
    let fixture = Fixture::new();
    let recorder = fixture.recorder(Limits {
        records_per_process: 2,
        trim_every: Duration::from_millis(20),
        ..quick()
    });
    recorder.record(run("g", "t"));
    eventually("the first write", || recorder.counts() == (0, 0));

    for _ in 0..5 {
        recorder.record(run("g", "t"));
    }

    eventually("the trim", || {
        recorder.counts() == (0, 0) && fixture.names().len() == 2
    });
}

/// A store beside the fixture's own, for a config that does not exist.
fn orphan_store(fixture: &Fixture, config: &str, finished: &[u64]) -> PathBuf {
    let config = fixture.dir.path().join(config);
    let path = store_path(fixture.dir.path(), &config);
    let store = Store::open(&path, &config, &quick()).unwrap();
    let records: Vec<Record> = finished
        .iter()
        .map(|at| Record {
            finished: EpochMillis::from_millis(*at),
            ..run("g", "t")
        })
        .collect();
    store.insert(records.iter(), WriterKind::Daemon).unwrap();

    path
}

#[test]
fn a_sweep_deletes_a_store_only_when_its_config_is_gone_and_it_is_old() {
    let fixture = Fixture::new();
    let now = EpochMillis::from_millis(u64::try_from((400 * DAY).as_millis()).unwrap());
    let at = |days: u32| u64::try_from((days * DAY).as_millis()).unwrap();
    let sweep = |path: &Path| retention::sweep(path, now, 90 * DAY);

    let old = orphan_store(&fixture, "old.toml", &[at(1), at(2)]);
    let empty = orphan_store(&fixture, "empty.toml", &[]);
    let recent = orphan_store(&fixture, "recent.toml", &[at(1), at(399)]);
    let future = orphan_store(&fixture, "future.toml", &[at(500)]);
    let held = orphan_store(&fixture, "held.toml", &[at(1)]);
    let newer = orphan_store(&fixture, "newer.toml", &[at(1)]);
    Connection::open(&newer)
        .unwrap()
        .pragma_update(None, "user_version", CURRENT_VERSION + 1)
        .unwrap();
    // A path under a file fails with ENOTDIR, which does not say that the config is gone.
    let unsure = orphan_store(&fixture, "zaz.toml/under", &[at(1)]);
    drop(fixture.open());
    let garbage = old.with_file_name("garbage.db");
    std::fs::write(
        &garbage,
        "not a database, and long enough to be read as one",
    )
    .unwrap();
    std::fs::write(lock_path(&garbage), "").unwrap();
    let holder = lock_file(&lock_path(&held), Hold::Shared, false, Duration::ZERO).unwrap();

    let mut siblings = retention::siblings(&fixture.path());
    siblings.sort();
    assert_eq!(siblings.len(), 8, "a store's own is not its sibling");
    for sibling in &siblings {
        sweep(sibling);
    }
    drop(holder);

    for path in [&old, &empty] {
        assert!(!path.exists(), "{}", path.display());
        assert!(!lock_path(path).exists());
        for suffix in ["db-wal", "db-shm"] {
            assert!(!path.with_extension(suffix).exists());
        }
    }
    for path in [&recent, &future, &held, &newer, &unsure, &garbage] {
        assert!(path.exists(), "{}", path.display());
    }
    assert!(fixture.path().exists());
}

/// Catches a sweep that waits on a sibling some other program holds, which would keep a queued
/// record waiting past the exit flush.
#[test]
fn a_sweep_does_not_wait_on_a_database_another_program_holds() {
    let fixture = Fixture::new();
    let held = orphan_store(&fixture, "held.toml", &[1]);
    let holder = Connection::open(&held).unwrap();
    holder
        .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT")
        .unwrap();

    let began = std::time::Instant::now();
    retention::sweep(&held, EpochMillis::now(), Duration::ZERO);

    assert!(held.exists());
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "{:?}",
        began.elapsed()
    );
}

/// Catches a lock taken on a file a sweep removed, which would guard nothing.
#[test]
fn a_lock_on_a_removed_file_is_taken_again() {
    let fixture = Fixture::new();
    let path = fixture.dir.path().join("x.lock");
    let holder = lock_file(&path, Hold::Exclusive, true, Duration::ZERO).unwrap();

    std::thread::scope(|scope| {
        let waiter =
            scope.spawn(|| lock_file(&path, Hold::Shared, true, Duration::from_secs(10)).unwrap());
        std::thread::sleep(Duration::from_millis(30));
        std::fs::remove_file(&path).unwrap();
        drop(holder);
        let lock = waiter.join().unwrap();

        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            lock.metadata().unwrap().ino(),
            std::fs::metadata(&path).unwrap().ino()
        );
    });
}

/// A read of one task of `fixture`'s store, through what a daemon answers.
fn read(recorder: &Recorder, name: &str, limit: Option<usize>, before: Option<i64>) -> ApiResponse {
    let query = RecordsQuery::new(
        RecordTarget::Task,
        "g".to_string(),
        Some(name.to_string()),
        limit,
        before,
        None,
    )
    .unwrap();

    answer(&query, recorder.reader(), &Definition::NotLoaded)
}

fn report(response: ApiResponse) -> RecordsReport {
    match response {
        ApiResponse::Records { report } => report,
        other => panic!("expected records, got {other:?}"),
    }
}

fn finished(report: &RecordsReport) -> Vec<u64> {
    report
        .records
        .iter()
        .map(|r| r.finished_at.as_millis())
        .collect()
}

fn numbered(name: &str, finished: u64) -> Record {
    Record {
        finished: EpochMillis::from_millis(finished),
        ..run("g", name)
    }
}

/// Catches a cursor that skips or repeats a record, one that a record written between two pages
/// moves, and a read of a task that takes the records of a service with its name.
#[tokio::test]
async fn a_page_ends_where_the_next_begins() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let service = Record {
        kind: RecordKind::Service,
        ..numbered("t", 99)
    };
    let records = [
        numbered("t", 1),
        service,
        numbered("t", 2),
        numbered("t", 3),
    ];
    store.insert(records.iter(), WriterKind::Daemon).unwrap();
    let recorder = fixture.recorder(quick());

    let first = report(read(&recorder, "t", Some(2), None));
    assert_eq!(finished(&first), [3, 2]);
    assert_eq!(first.next_before, Some(first.records[1].id));
    assert_eq!(first.store, StoreRead::Read);

    store
        .insert([&numbered("t", 4)].into_iter(), WriterKind::Daemon)
        .unwrap();
    let second = report(read(&recorder, "t", Some(2), first.next_before));
    assert_eq!(finished(&second), [1]);
    assert_eq!(second.next_before, None);
    assert_eq!(
        second.figures,
        report(read(&recorder, "t", None, None)).figures
    );
    assert_eq!(second.figures[0].matched, 4);

    let exact = report(read(&recorder, "t", Some(4), None));
    assert_eq!((exact.records.len(), exact.next_before), (4, None));
    let figures_only = report(read(&recorder, "t", Some(0), None));
    assert!(figures_only.records.is_empty());
    assert_eq!(figures_only.figures[0].matched, 4);

    let many: Vec<Record> = (0..1_001).map(|i| numbered("many", i)).collect();
    store.insert(many.iter(), WriterKind::Daemon).unwrap();
    assert_eq!(
        report(read(&recorder, "many", None, None)).records.len(),
        100
    );
    let capped = report(read(&recorder, "many", Some(5_000), None));
    assert_eq!(capped.records.len(), 1_000);
    assert!(capped.next_before.is_some());

    let query = RecordsQuery::new(
        RecordTarget::Service,
        "g".to_string(),
        Some("t".to_string()),
        Some(1),
        None,
        None,
    )
    .unwrap();
    let service = report(answer(&query, recorder.reader(), &Definition::NotLoaded));
    assert_eq!(finished(&service), [99]);
    assert_eq!(service.next_before, None);
    assert!(service.figures.is_empty());
    recorder.close().await;
}

#[test]
fn a_query_that_names_nothing_to_read_is_refused() {
    for (target, group, name) in [
        (RecordTarget::Task, "g", None),
        (RecordTarget::Service, "g", Some("")),
        (RecordTarget::Group, "g", Some("t")),
        (RecordTarget::Group, "", None),
    ] {
        let refused = RecordsQuery::new(
            target,
            group.to_string(),
            name.map(str::to_string),
            None,
            None,
            None,
        );
        assert!(
            refused.is_err_and(|message| message.contains("[invalid_records_query]")),
            "{target:?} {group:?} {name:?}"
        );
    }
}

/// Catches a store that cannot be read answering as one with no records.
#[tokio::test]
async fn a_store_that_cannot_be_read_is_an_error() {
    let fixture = Fixture::new();
    let recorder = fixture.recorder(quick());
    recorder.close().await;
    let refused = |named: &str| match read(&recorder, "t", None, None) {
        ApiResponse::Error { message } => {
            assert!(message.contains("[records_unreadable]"), "{message}");
            assert!(message.contains(named), "{message}");
        }
        other => panic!("expected an error naming {named}, got {other:?}"),
    };

    fixture
        .raw()
        .pragma_update(None, "user_version", CURRENT_VERSION + 1)
        .unwrap();
    refused("newer zaz");

    fixture
        .raw()
        .pragma_update(None, "user_version", CURRENT_VERSION)
        .unwrap();
    let held = lock_file(&lock_path(&fixture.path()), Hold::Exclusive, false, DAY).unwrap();
    refused("holds the lock");
    drop(held);

    for suffix in ["db-wal", "db-shm"] {
        let _ = std::fs::remove_file(fixture.path().with_extension(suffix));
    }
    std::fs::write(
        fixture.path(),
        "not a database, but long enough to be read as one",
    )
    .unwrap();
    refused("not a database");

    // A missing store is no records, which is not a failure.
    std::fs::remove_file(fixture.path()).unwrap();
    let missing = report(read(&recorder, "t", None, None));
    assert_eq!(missing.store, StoreRead::Missing);
    assert!(missing.records.is_empty());
}

#[tokio::test]
async fn a_recorder_that_takes_nothing_reads_no_store_and_says_why() {
    let off = Recorder::off(RecordingState::Off, "turned off");

    for (recorder, state) in [
        (off, RecordingState::Off),
        (Recorder::default(), RecordingState::Unavailable),
    ] {
        let report = report(read(&recorder, "t", None, None));
        assert_eq!(report.recording.state, state);
        assert!(report.recording.reason.is_some());
        assert!(report.recording.since.is_some());
        assert_eq!(report.store, StoreRead::NotOpened);
        // Counts of zero would claim that no run is recorded.
        assert!(report.figures.is_empty(), "{:?}", report.figures);
    }
}

/// The store is raised by a newer zaz and then put back.
#[tokio::test]
async fn the_recording_state_follows_the_store() {
    let fixture = Fixture::new();
    drop(fixture.open());
    let raw = fixture.raw();
    raw.pragma_update(None, "user_version", CURRENT_VERSION + 1)
        .unwrap();
    let recorder = fixture.recorder(quick());

    eventually("the outage", || {
        recorder.reader().recording.state == RecordingState::Unavailable
    });
    let unavailable = recorder.reader().recording;
    assert!(unavailable.reason.unwrap().contains("newer zaz"));

    raw.pragma_update(None, "user_version", CURRENT_VERSION)
        .unwrap();
    eventually("the recovery", || {
        recorder.reader().recording.state == RecordingState::On
    });
    let on = recorder.reader().recording;
    assert_eq!(on.reason, None);
    assert!(on.since >= unavailable.since);
    recorder.close().await;
}

/// A store that takes nothing and a backlog of two records.
#[tokio::test]
async fn a_read_reports_the_records_dropped_and_waiting() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let holder = fixture.raw();
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let recorder = fixture.recorder(Limits {
        backlog_records: 2,
        ..quick()
    });

    for i in 0..5 {
        recorder.record(numbered("t", i));
    }
    eventually("the drops", || recorder.reader().dropped == 3);

    let report = report(read(&recorder, "t", None, None));
    assert_eq!((report.dropped, report.waiting), (3, 2));
    holder.execute_batch("COMMIT").unwrap();
    recorder.close().await;
    drop(store);
}

/// Catches an end or a stop reason of a newer zaz counting as a success on the way through the
/// store.
#[tokio::test]
async fn a_run_a_newer_build_wrote_is_no_success() {
    let fixture = Fixture::new();
    drop(fixture.open());
    fixture
        .raw()
        .execute_batch(
            "INSERT INTO records (kind, group_name, name, end_kind, exit_code, duration_ms)
             VALUES ('task', 'g', 't', 'paused', 0, 5);
             INSERT INTO records (kind, group_name, name, end_kind, exit_code, duration_ms,
                 stop_reason)
             VALUES ('task', 'g', 't', 'exit', 0, 6, 'quota');",
        )
        .unwrap();
    let recorder = fixture.recorder(quick());

    let report = report(read(&recorder, "t", None, None));

    assert_eq!(report.figures[0].matched, 0);
    assert_eq!(report.figures[0].left_out.outcome, 2);
    assert_eq!(report.records[0].stopped_by, Some(Stopper::Unknown));
    assert_eq!(report.records[1].end, EndKind::Unknown);
    recorder.close().await;
}

/// Catches what a request asks for being left behind on its way to the read.
#[tokio::test]
async fn the_outcomes_limit_and_cursor_of_a_request_reach_the_read() {
    let fixture = Fixture::new();
    let store = fixture.open();
    let failed = Record {
        end: RunEnd::Exited(1),
        ..numbered("t", 3)
    };
    let records = [numbered("t", 1), numbered("t", 2), failed, numbered("t", 4)];
    store.insert(records.iter(), WriterKind::Daemon).unwrap();
    let recorder = fixture.recorder(quick());
    let newest = report(read(&recorder, "t", Some(1), None)).records[0].id;

    let query = RecordsQuery::new(
        RecordTarget::Task,
        "g".to_string(),
        Some("t".to_string()),
        Some(2),
        Some(newest),
        Some(Outcomes::All),
    )
    .unwrap();
    let asked = report(answer(&query, recorder.reader(), &Definition::NotLoaded));

    assert_eq!(finished(&asked), [3, 2]);
    assert_eq!(asked.next_before, Some(asked.records[1].id));
    assert_eq!(asked.figures[0].outcomes, Outcomes::All);
    assert_eq!(asked.figures[0].matched, 4);
    recorder.close().await;
}

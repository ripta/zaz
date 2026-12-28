//! A record of the process groups a daemon run spawned and has not yet seen gone.
//!
//! The daemon keeps the record in memory as a [`SpawnLedger`], and mirrors it to a file in the
//! user's state directory, named after its socket. A clean shutdown that leaves nothing running removes the file. A file that is
//! still there when the next daemon starts means the previous run was killed, crashed, or left
//! something running. The next daemon reports what it finds and changes nothing: it never
//! signals a recorded group.
//!
//! A recorded group ID can be reused by an unrelated process once its group is gone. The
//! ledger drops a group soon after it dies, which keeps that window short while the daemon
//! lives. A report on a previous run has no such protection, so it prints each live group's
//! own start time beside the recorded one.

use crate::state_dir::state_dir_base;
use crate::time::{EpochMillis, SharedClock};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use zaz_process::{SignalHandler, SpawnHook};

/// One process group a daemon spawned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnedGroup {
    /// The process group ID, which is also the pid of the shell that ran the command.
    pub pgid: u32,

    /// The task or service the command belongs to, as `group/name`.
    pub owner: String,

    /// The command line. A service's lifecycle hooks are recorded under the service that owns
    /// them, and the command tells them apart.
    pub command: String,

    pub spawned_at: EpochMillis,
}

/// The file form of a daemon run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    /// The daemon's own pid.
    pub pid: u32,

    pub started_at: EpochMillis,
    pub config_path: PathBuf,

    /// When the daemon finished a shutdown that left `groups` running. Absent while the daemon
    /// runs, so a record without it belongs to a run that never finished shutting down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shut_down_at: Option<EpochMillis>,

    pub groups: Vec<SpawnedGroup>,
}

impl RunRecord {
    /// Where the record for the daemon on `socket_path` lives.
    ///
    /// The file is rewritten on every spawn, so it stays out of the project. A socket can sit
    /// inside a watched tree, and a record beside it could match a group's patterns and rerun
    /// the group that caused the write.
    ///
    /// `None` when the user has no state directory. There is then nowhere outside the project to
    /// keep the record, and the run goes unrecorded.
    pub fn path_for_socket(socket_path: &Path) -> Option<PathBuf> {
        let state_dir = state_dir_base()?;

        Some(Self::path_in(&state_dir, socket_path))
    }

    fn path_in(state_dir: &Path, socket_path: &Path) -> PathBuf {
        let socket_path =
            std::path::absolute(socket_path).unwrap_or_else(|_| socket_path.to_path_buf());

        let mut hasher = DefaultHasher::new();
        socket_path.hash(&mut hasher);

        state_dir
            .join("zaz")
            .join("runs")
            .join(format!("{:016x}.json", hasher.finish()))
    }

    /// Read the record a previous run left at `path`, and remove it.
    ///
    /// A record that cannot be read or parsed is removed and reported as absent. It is evidence
    /// about a run that is over, and a daemon must still start without it.
    pub fn take(path: &Path) -> Option<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "could not read the previous crash record");
                let _ = std::fs::remove_file(path);
                return None;
            }
        };

        let _ = std::fs::remove_file(path);

        match serde_json::from_str(&text) {
            Ok(record) => Some(record),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "the previous crash record is not valid");
                None
            }
        }
    }

    /// The recorded groups that still have a live member.
    pub fn live_groups(&self) -> Vec<&SpawnedGroup> {
        self.groups
            .iter()
            .filter(|group| is_alive(group.pgid))
            .collect()
    }

    /// Log what the previous run left behind. Nothing is signalled.
    pub fn report(&self) {
        match self.shut_down_at {
            Some(shut_down_at) => tracing::warn!(
                previous_pid = self.pid,
                started_at = self.started_at.as_millis(),
                shut_down_at = shut_down_at.as_millis(),
                "the previous daemon run shut down and left process groups running"
            ),
            None => tracing::warn!(
                previous_pid = self.pid,
                previous_pid_alive = i32::try_from(self.pid).is_ok_and(SignalHandler::is_alive),
                started_at = self.started_at.as_millis(),
                recorded_groups = self.groups.len(),
                "the previous daemon run did not shut down cleanly: it was killed or it crashed"
            ),
        }

        let live = self.live_groups();
        if live.is_empty() {
            tracing::info!("no process group recorded by the previous run is still alive");
            return;
        }

        for group in live {
            tracing::warn!(
                pgid = group.pgid,
                owner = %group.owner,
                command = %group.command,
                spawned_at = group.spawned_at.as_millis(),
                leader = %describe_leader(group.pgid),
                "a process group from the previous run is still alive; zaz has not signalled it"
            );
        }
    }
}

fn is_alive(pgid: u32) -> bool {
    i32::try_from(pgid).is_ok_and(SignalHandler::group_is_alive)
}

/// What `ps` says about a group's leader: its start time and command line.
///
/// The start time is what tells a survivor from an unrelated process that was handed the same
/// ID. A survivor started when the record says the group was spawned.
fn describe_leader(pgid: u32) -> String {
    let output = std::process::Command::new("ps")
        .args(["-o", "lstart=,command=", "-p", &pgid.to_string()])
        .output();

    match output {
        Ok(output) if output.status.success() => {
            let line = String::from_utf8_lossy(&output.stdout);
            let line = line.trim();

            if line.is_empty() {
                "exited; other members of the group remain".to_string()
            } else {
                format!("started {line}")
            }
        }
        _ => "exited; other members of the group remain".to_string(),
    }
}

/// The process groups a running daemon has spawned and not yet seen gone.
///
/// Cheap to clone. Every clone is the same ledger.
#[derive(Clone)]
pub struct SpawnLedger {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    groups: Vec<SpawnedGroup>,
    clock: SharedClock,
    file: Option<RecordFile>,
}

struct RecordFile {
    path: PathBuf,
    started_at: EpochMillis,
    config_path: PathBuf,
    shut_down_at: Option<EpochMillis>,
}

impl SpawnLedger {
    pub fn new(clock: SharedClock) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                groups: Vec::new(),
                clock,
                file: None,
            })),
        }
    }

    /// Mirror the ledger to `path` from here on, starting now.
    pub fn record_at(&self, path: PathBuf, config_path: PathBuf, started_at: EpochMillis) {
        let mut inner = self.lock();

        inner.file = Some(RecordFile {
            path,
            started_at,
            config_path,
            shut_down_at: None,
        });
        inner.write();
    }

    /// A hook that records every command an executor spawns for `owner`.
    pub fn hook(&self, owner: String) -> SpawnHook {
        let ledger = self.clone();

        SpawnHook::new(move |pgid, command| ledger.track(pgid, &owner, command))
    }

    /// Record a spawned group. The file is rewritten before this returns, so a daemon killed
    /// right after a spawn has still recorded it.
    pub fn track(&self, pgid: u32, owner: &str, command: &str) {
        tracing::info!(pgid, owner, command, "spawned process group");

        let mut inner = self.lock();
        let spawned_at = inner.clock.now();

        // A group that died and whose ID came back is one group, the new one.
        inner
            .groups
            .retain(|group| group.pgid != pgid && is_alive(group.pgid));
        inner.groups.push(SpawnedGroup {
            pgid,
            owner: owner.to_string(),
            command: command.to_string(),
            spawned_at,
        });
        inner.write();
    }

    /// Drop every recorded group that has no live member left.
    pub fn prune(&self) {
        let mut inner = self.lock();
        let before = inner.groups.len();

        inner.groups.retain(|group| is_alive(group.pgid));

        if inner.groups.len() != before {
            inner.write();
        }
    }

    /// The recorded groups that still have a live member.
    pub fn live_groups(&self) -> Vec<SpawnedGroup> {
        self.prune();
        self.lock().groups.clone()
    }

    /// Close the record at the end of a shutdown.
    ///
    /// With nothing left running the file is removed, which is what tells the next daemon that
    /// this run ended cleanly. Otherwise the file stays, stamped with the shutdown, so the next
    /// daemon reports what was left.
    pub fn close(&self) {
        self.prune();

        let mut inner = self.lock();

        if inner.groups.is_empty() {
            if let Some(file) = inner.file.take() {
                let _ = std::fs::remove_file(&file.path);
            }

            return;
        }

        let now = inner.clock.now();
        if let Some(file) = inner.file.as_mut() {
            file.shut_down_at = Some(now);
        }
        inner.write();
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Inner {
    /// Rewrite the file. A failure is logged and otherwise ignored: the record is a diagnostic,
    /// and a spawn must not fail because of it.
    fn write(&self) {
        let Some(file) = &self.file else {
            return;
        };

        let record = RunRecord {
            pid: std::process::id(),
            started_at: file.started_at,
            config_path: file.config_path.clone(),
            shut_down_at: file.shut_down_at,
            groups: self.groups.clone(),
        };

        if let Err(e) = write_atomically(&file.path, &record) {
            tracing::warn!(path = %file.path.display(), error = %e, "could not write the crash record");
        }
    }
}

/// Write through a temporary file and a rename, so a reader never sees half a record.
fn write_atomically(path: &Path, record: &RunRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let staged = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(record).map_err(std::io::Error::other)?;

    std::fs::write(&staged, text)?;
    std::fs::rename(&staged, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::testing::ManualClock;
    use std::process::{Child, Command, Stdio};

    /// A process in a group of its own that lives until it is killed.
    struct Sleeper(Child);

    impl Sleeper {
        fn spawn() -> Self {
            use std::os::unix::process::CommandExt;

            let child = Command::new("sleep")
                .arg("600")
                .process_group(0)
                .stdin(Stdio::null())
                .spawn()
                .unwrap();

            Self(child)
        }

        fn pgid(&self) -> u32 {
            self.0.id()
        }

        fn kill(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            self.kill();
        }
    }

    fn ledger_at(path: &Path) -> SpawnLedger {
        let ledger = SpawnLedger::new(ManualClock::at(5_000));
        ledger.record_at(
            path.to_path_buf(),
            PathBuf::from("/project/zaz.toml"),
            EpochMillis::from_millis(1_000),
        );

        ledger
    }

    #[test]
    fn a_tracked_group_is_on_disk_before_track_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.run.json");
        let sleeper = Sleeper::spawn();

        let ledger = ledger_at(&path);
        ledger.track(sleeper.pgid(), "app/web", "sleep 600");

        let record: RunRecord =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

        assert_eq!(record.pid, std::process::id());
        assert_eq!(record.started_at, EpochMillis::from_millis(1_000));
        assert_eq!(record.config_path, PathBuf::from("/project/zaz.toml"));
        assert_eq!(record.shut_down_at, None);
        assert_eq!(
            record.groups,
            vec![SpawnedGroup {
                pgid: sleeper.pgid(),
                owner: "app/web".to_string(),
                command: "sleep 600".to_string(),
                spawned_at: EpochMillis::from_millis(5_000),
            }]
        );
    }

    #[test]
    fn a_group_that_has_died_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.run.json");
        let mut gone = Sleeper::spawn();
        let alive = Sleeper::spawn();

        let ledger = ledger_at(&path);
        ledger.track(gone.pgid(), "app/gone", "sleep 600");
        ledger.track(alive.pgid(), "app/alive", "sleep 600");
        gone.kill();

        let owners: Vec<String> = ledger
            .live_groups()
            .into_iter()
            .map(|group| group.owner)
            .collect();
        assert_eq!(owners, ["app/alive"]);

        let record = RunRecord::take(&path).unwrap();
        assert_eq!(record.groups.len(), 1, "the file kept the dead group");
    }

    /// A clean close is what the next daemon reads as a clean exit, so it must leave no file.
    #[test]
    fn closing_with_nothing_running_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.run.json");
        let mut sleeper = Sleeper::spawn();

        let ledger = ledger_at(&path);
        ledger.track(sleeper.pgid(), "app/web", "sleep 600");
        sleeper.kill();
        ledger.close();

        assert!(!path.exists());
        assert_eq!(RunRecord::take(&path), None);
    }

    #[test]
    fn closing_with_a_survivor_keeps_the_file_and_stamps_the_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.run.json");
        let sleeper = Sleeper::spawn();

        let ledger = ledger_at(&path);
        ledger.track(sleeper.pgid(), "app/web", "sleep 600");
        ledger.close();

        let record = RunRecord::take(&path).unwrap();
        assert_eq!(record.shut_down_at, Some(EpochMillis::from_millis(5_000)));
        assert_eq!(record.live_groups().len(), 1);
    }

    /// A record is read once. Reporting the same dead run at every later start would bury the
    /// start that matters.
    #[test]
    fn taking_a_record_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.run.json");
        let sleeper = Sleeper::spawn();

        ledger_at(&path).track(sleeper.pgid(), "app/web", "sleep 600");

        assert!(RunRecord::take(&path).is_some());
        assert_eq!(RunRecord::take(&path), None);
    }

    #[test]
    fn a_record_that_does_not_parse_is_removed_and_reads_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.run.json");
        std::fs::write(&path, "{ not json").unwrap();

        assert_eq!(RunRecord::take(&path), None);
        assert!(!path.exists());
    }

    /// A record inside the project could match a watch pattern, and every spawn rewrites it.
    #[test]
    fn the_record_lives_in_the_state_directory_whatever_the_socket_path() {
        let state = Path::new("/state");
        let one = RunRecord::path_in(state, Path::new("/project/.zaz/daemon.sock"));
        let other = RunRecord::path_in(state, Path::new("/elsewhere/.zaz/daemon.sock"));

        assert_eq!(one.parent(), Some(Path::new("/state/zaz/runs")));
        assert_eq!(one.extension().and_then(|e| e.to_str()), Some("json"));
        assert_ne!(one, other, "two sockets share a record");
        assert_eq!(
            one,
            RunRecord::path_in(state, Path::new("/project/.zaz/daemon.sock"))
        );
    }
}

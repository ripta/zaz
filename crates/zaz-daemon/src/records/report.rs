//! The answer to a read of the run records, as it goes over the socket.
//!
//! A newer daemon can add a value to any of these, so each enum a client reads has a variant for a
//! value it does not know. A missing state reads as unknown, never as recording or as read.

use serde::{Deserialize, Serialize};

use super::{SpawnedProcess, Stopper, TriggerKind, WriterKind};
use crate::time::EpochMillis;

/// What a read is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordTarget {
    Task,
    Service,
    Group,
}

/// Which outcomes the figures cover. A value this build does not know fails the request, so that
/// figures of another kind are never passed off as the ones asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcomes {
    #[default]
    Successes,
    All,
}

/// Whether this process records its runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    On,

    /// Turned off by the user.
    Off,

    Unavailable,

    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingReport {
    #[serde(default)]
    pub state: RecordingState,

    /// Why recording is off or unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,

    /// When the state began, as far as this process knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<EpochMillis>,
}

/// Whether the records below came from a store.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreRead {
    Read,

    /// No store file exists yet.
    Missing,

    /// This process opens no store, so none was read. Records already on disk may exist.
    NotOpened,

    #[default]
    #[serde(other)]
    Unknown,
}

/// Where the definition the figures are read against came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefinitionState {
    /// The running config.
    Current,

    /// The running config has no such name.
    Absent,

    /// No config is loaded.
    NotLoaded,

    #[default]
    #[serde(other)]
    Unknown,
}

/// A kind of run of a group. Each spawns its own set of processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    /// A daemon's run for anything but a file change.
    Daemon,
    FileChange,
    ZazTask,
    #[serde(other)]
    Unknown,
}

/// What zaz observed of the end of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndKind {
    Exit,
    Signal,
    NeverSpawned,
    Unobserved,
    Ready,
    Failed,
    Cut,
    #[serde(other)]
    Unknown,
}

/// The runs a figure left out, each counted under the first reason that applies, in this order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeftOut {
    /// Ran another command, or spawned another set of processes.
    pub other_definition: u64,

    /// Did not succeed. Always 0 when every outcome is asked for.
    pub outcome: u64,

    /// Started no process, so it took no time worth counting.
    pub no_duration: u64,
}

/// The durations of one population of runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Figures {
    /// The most runs the figures cover.
    pub last: usize,
    pub outcomes: Outcomes,

    /// The command a task's runs ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,

    /// The kinds of run of a group that spawn `processes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<RunKind>,

    /// The set of processes a group's runs spawned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub processes: Vec<SpawnedProcess>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p50_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ms: Option<u64>,

    /// The runs that passed every filter.
    pub matched: u64,

    /// The newest of those, which the three figures cover.
    pub measured: u64,

    pub left_out: LeftOut,
}

/// One record, as it was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunReport {
    pub id: i64,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,

    pub started_at: EpochMillis,
    pub finished_at: EpochMillis,

    /// How long the run took while the machine was awake. Absent for a run that started no
    /// process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,

    /// How long a service took to pass its readiness check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_ms: Option<u64>,

    pub end: EndKind,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,

    /// Why a run never spawned, or why its end was not observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_text: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<Stopper>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<TriggerKind>,

    /// What a group run spawned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spawned: Vec<SpawnedProcess>,

    pub writer: WriterKind,
    pub version: String,
}

/// The records of one task, service, or group, and the figures computed from them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordsReport {
    /// The workspace project that answered. Only a supervisor sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,

    pub kind: RecordTarget,
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    #[serde(default)]
    pub recording: RecordingReport,
    #[serde(default)]
    pub store: StoreRead,

    /// Records this process lost since it started, to a full channel or backlog.
    pub dropped: u64,

    /// Records this process has taken and not yet written.
    pub waiting: u64,

    /// Newest first.
    pub records: Vec<RunReport>,

    /// Passed as `before`, it reads the next page. Set only when older records exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<i64>,

    #[serde(default)]
    pub definition: DefinitionState,

    /// One entry for a task, one for each set of a group, and none for a service.
    pub figures: Vec<Figures>,

    /// Group runs written by a newer zaz, whose kind of run this build cannot tell.
    #[serde(default)]
    pub unplaced: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Catches a default that claims recording, or a read store, for a daemon that said neither.
    #[test]
    fn an_absent_or_unknown_state_never_reads_as_on() {
        let report = |extra: &str| -> RecordsReport {
            let json = format!(
                r#"{{"kind":"task","group":"g","dropped":0,"waiting":0,"records":[],"figures":[]{extra}}}"#
            );
            serde_json::from_str(&json).unwrap()
        };

        for extra in [
            "",
            r#","recording":{}"#,
            r#","recording":{"state":"paused"},"store":"mirrored","definition":"guessed""#,
        ] {
            let report = report(extra);
            assert_eq!(report.recording.state, RecordingState::Unknown, "{extra}");
            assert_eq!(report.store, StoreRead::Unknown, "{extra}");
            assert_eq!(report.definition, DefinitionState::Unknown, "{extra}");
        }
    }
}

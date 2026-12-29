//! Daemon state management.

use crate::time::EpochMillis;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// Overall daemon state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaemonState {
    /// Current status.
    pub status: DaemonStatus,

    /// The zaz version of the process that answers, which is the supervisor for a workspace. It
    /// is unknown from a daemon that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_version: Option<String>,

    /// Watch groups (ordered by config file order).
    pub groups: IndexMap<String, GroupState>,

    /// The number of files the daemon watches. It is unknown before the first count, while no
    /// config is loaded, and from a daemon that predates the field. Set it with
    /// [`DaemonState::set_watched_file_count`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watched_file_count: Option<usize>,

    /// The count as a client that predates `watched_file_count` reads it, where an unknown count
    /// is 0. Read the other field.
    #[serde(rename = "watched_files")]
    pub watched_files_for_older_clients: usize,

    /// Last file change time, in milliseconds since the Unix epoch.
    pub last_change: Option<EpochMillis>,

    /// When the daemon process started, in milliseconds since the Unix epoch.
    ///
    /// Every time in this state is in memory, so all of them reset when the daemon restarts.
    /// This says when that last happened. A state from a daemon that predates the field reads
    /// as unknown. A workspace supervisor leaves it unset and reports each member's start in
    /// `members`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_started_at: Option<EpochMillis>,

    /// Why the first load failed, when it did. Set only while nothing is built. A later reload
    /// failure never sets it, and a successful load clears it.
    ///
    /// This is a field rather than a status variant so a client that predates it still
    /// deserializes the state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_error: Option<LoadError>,

    /// Why the last refresh of a watched source failed, when it did.
    ///
    /// The daemon keeps running on the environment it applied last. A refresh that succeeds
    /// clears this. It is never `load_error`, which is only for a first load that left nothing
    /// built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_refresh_error: Option<LoadError>,

    /// The changes of the file watches that the system has not finished for a while, oldest first.
    /// A save may be noticed late until each is done. A short wait is left out, so a normal start
    /// or reload shows nothing here.
    ///
    /// A workspace supervisor leaves it empty and reports each member's in `members`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_watches: Vec<PendingWatch>,

    /// Why no file is watched, while that is so. The daemon keeps running, notices no save, and
    /// keeps trying to watch everything again.
    ///
    /// A workspace supervisor leaves it unset and reports each member's in `members`.
    ///
    /// It is boxed to keep a status reply near the size of the others.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_error: Option<Box<LoadError>>,

    /// Failed environment refreshes per workspace member, reported only by a workspace
    /// supervisor. A member with a refresh failure is still running, so this is not
    /// `member_errors`. `env_refresh_error` carries the first of these, tagged with its member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_refresh_errors: Vec<MemberError>,

    /// Errors per workspace member, reported only by a workspace supervisor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_errors: Vec<MemberError>,

    /// One record per workspace member, in member order, reported only by a workspace
    /// supervisor. It lists every member, including one that failed to load or is unreachable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<MemberState>,
}

impl DaemonState {
    /// Set the count of watched files, in both of the fields that carry it.
    pub fn set_watched_file_count(&mut self, count: Option<usize>) {
        self.watched_file_count = count;
        self.watched_files_for_older_clients = count.unwrap_or(0);
    }
}

/// A change of one file watch that the system has not finished yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingWatch {
    /// The directory whose watch is being set up or ended.
    pub dir: String,

    /// When the daemon asked for the change, in milliseconds since the Unix epoch.
    pub since: EpochMillis,

    /// Whether the watch is being ended. The system may stop every other watch meanwhile, so this
    /// can delay a save as well.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_ending: bool,
}

/// A coded failure to load a config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadError {
    /// Stable machine-readable code of the first error.
    pub code: String,

    /// Every error, one per line, each ending in its code.
    pub message: String,

    /// What to do next, when the first error carries a hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl LoadError {
    /// Build an error from its parts.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            hint: None,
        }
    }

    /// Attach a hint.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// The error of one workspace member, named by its project token or by its config path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberError {
    /// The member's project token, or its config path when it has none.
    pub member: String,

    /// What went wrong.
    pub error: LoadError,
}

/// What a workspace supervisor knows about one member beyond its groups.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberState {
    /// The member's project token, or its config path when it failed to load, as in
    /// `MemberError`.
    pub member: String,

    /// The zaz version of the member daemon. It is unknown for a member that failed to attach or
    /// collided, did not reply, or predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_version: Option<String>,

    /// When the member daemon process started, in milliseconds since the Unix epoch. It is
    /// unknown for a member that failed to attach or collided, did not reply, or predates the
    /// field. A member that replied with a load error still reports its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_started_at: Option<EpochMillis>,

    /// The number of files the member watches. It is unknown for a member that failed to attach
    /// or collided, did not reply, has no config loaded, has no finished count, or predates the
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watched_file_count: Option<usize>,

    /// The member's own `pending_watches`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_watches: Vec<PendingWatch>,

    /// The member's own `watch_error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_error: Option<Box<LoadError>>,
}

/// Daemon status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DaemonStatus {
    /// Starting up.
    #[default]
    Starting,

    /// Running normally.
    Running,

    /// Shutting down.
    Stopping,
}

/// State of a watch group.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GroupState {
    /// Group name.
    pub name: String,

    /// Current status.
    pub status: GroupStatus,

    /// Task command states.
    pub tasks: Vec<ProcessState>,

    /// Service states.
    ///
    /// The `daemons` alias reads state emitted by a pre-rename daemon still
    /// running across an upgrade.
    #[serde(alias = "daemons")]
    pub services: Vec<ProcessState>,
}

/// Group status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GroupStatus {
    /// Not yet run.
    #[default]
    Pending,

    /// Waiting for dependencies to complete.
    Waiting,

    /// Tasks are running.
    Running,

    /// All tasks completed, services running.
    Ready,

    /// A task failed.
    Failed,

    /// Skipped due to dependency failure.
    Skipped,
}

/// State of a single process (task or service).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProcessState {
    /// Process name.
    pub name: String,

    /// Current status.
    pub status: ProcessStatus,

    /// Process ID (if running).
    pub pid: Option<u32>,

    /// Exit code (if exited).
    pub exit_code: Option<i32>,

    /// Duration of last run in milliseconds.
    ///
    /// The duration comes from a monotonic clock that does not advance while the machine sleeps.
    /// A run that spanned a sleep reports only the time the machine was awake, so it can be much
    /// shorter than `last_finished_at` minus `last_started_at`.
    pub duration_ms: Option<u64>,

    /// When the process was last started, in milliseconds since the Unix epoch.
    ///
    /// For a service this is the moment it spawned, which is not the moment it became ready.
    /// Unknown until the process has started since the daemon did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_started_at: Option<EpochMillis>,

    /// When the process last finished, in milliseconds since the Unix epoch.
    ///
    /// This belongs to the last finished run, not the current one. A running task shows its
    /// current start beside the finish of its previous run. It pairs with `exit_code` and
    /// `duration_ms`, which describe the same run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finished_at: Option<EpochMillis>,

    /// Whether the last finished run started before the process's current definition was
    /// built. It covers `last_finished_at`, `exit_code`, and `duration_ms` together.
    ///
    /// A config reload, an environment refresh, or a setting change rebuilds a group. The
    /// rebuilt process carries its last finished run across, and a run already in flight when
    /// the rebuild happened lands on it when it ends. Both can describe a superseded
    /// definition. The marker clears when a run that started after the rebuild finishes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub last_finish_carried: bool,

    /// Set while the process is owed a restart, and says what the restart waits for.
    ///
    /// The text is for a reader, so no client branches on it. A service carries it until its
    /// respawn. In a group without services, each task the restart will run carries it. A state
    /// from a daemon that predates the field reads as owing no restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_owed: Option<String>,
}

/// Process status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessStatus {
    /// Not yet started.
    #[default]
    Pending,

    /// Spawned, but its `ready_check` has not passed yet. Only a service configuring a
    /// readiness check ever reaches this state.
    Starting,

    /// Currently running.
    Running,

    /// Completed successfully.
    Success,

    /// Failed.
    Failed,

    /// Waiting to restart (backoff).
    Backoff,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_without_load_fields_deserializes_from_an_older_daemon() {
        let older = r#"{"status":"running","groups":{},"watched_files":0,"last_change":null}"#;

        let state: DaemonState = serde_json::from_str(older).unwrap();

        assert_eq!(state.status, DaemonStatus::Running);
        assert!(state.load_error.is_none());
        assert!(state.member_errors.is_empty());
    }

    /// Catches a field that an older daemon does not send, or that an older client is sent for
    /// nothing.
    #[test]
    fn the_watch_fields_are_optional_and_left_out_when_empty() {
        let older = r#"{"status":"running","groups":{},"watched_files":0,"last_change":null,"members":[{"member":"api"}]}"#;

        let mut state: DaemonState = serde_json::from_str(older).unwrap();
        assert!(state.pending_watches.is_empty());
        assert_eq!(state.watch_error, None);
        assert!(state.members[0].pending_watches.is_empty());
        let sent = serde_json::to_string(&state).unwrap();
        assert!(!sent.contains("pending_watches"), "{sent}");
        assert!(!sent.contains("watch_error"), "{sent}");

        state.pending_watches = vec![PendingWatch {
            dir: "/run/a".to_string(),
            since: EpochMillis::from_millis(5),
            is_ending: false,
        }];
        let sent = serde_json::to_value(&state).unwrap();
        assert_eq!(
            sent["pending_watches"],
            serde_json::json!([{"dir": "/run/a", "since": 5}])
        );
    }

    #[test]
    fn state_without_time_fields_deserializes_with_the_times_unknown() {
        let older = r#"{"status":"running","groups":{"app":{"name":"app","status":"ready","tasks":[{"name":"test","status":"success","pid":null,"exit_code":0,"duration_ms":120}],"services":[]}},"watched_files":0,"last_change":null}"#;

        let state: DaemonState = serde_json::from_str(older).unwrap();
        let task = &state.groups["app"].tasks[0];

        assert_eq!(state.daemon_started_at, None);
        assert_eq!(task.last_started_at, None);
        assert_eq!(task.last_finished_at, None);
        assert!(!task.last_finish_carried);
        assert_eq!(task.exit_code, Some(0));
    }

    /// The reply as a client that predates `watched_file_count` reads it.
    #[derive(Deserialize)]
    struct OlderState {
        watched_files: usize,
    }

    #[test]
    fn an_older_client_reads_a_count_and_an_unknown_one_as_zero() {
        let mut state = DaemonState::default();
        let json = serde_json::to_value(&state).unwrap();
        assert!(json.get("watched_file_count").is_none(), "{json}");
        assert_eq!(json["watched_files"], 0);

        state.set_watched_file_count(Some(12));
        let json = serde_json::to_string(&state).unwrap();
        let older: OlderState = serde_json::from_str(&json).unwrap();
        assert_eq!(older.watched_files, 12);
        let read: DaemonState = serde_json::from_str(&json).unwrap();
        assert_eq!(read.watched_file_count, Some(12));

        state.set_watched_file_count(None);
        let older: OlderState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(older.watched_files, 0);
    }

    /// Catches an older daemon's 0 read as a count.
    #[test]
    fn an_older_daemons_reply_has_an_unknown_count() {
        let older = r#"{"status":"running","groups":{},"watched_files":0,"last_change":null}"#;

        let state: DaemonState = serde_json::from_str(older).unwrap();

        assert_eq!(state.watched_file_count, None);
    }

    #[test]
    fn an_older_daemons_reply_has_an_unknown_version() {
        let older = r#"{"status":"running","groups":{},"watched_files":0,"last_change":null}"#;

        let state: DaemonState = serde_json::from_str(older).unwrap();

        assert_eq!(state.daemon_version, None);
        let json = serde_json::to_value(&state).unwrap();
        assert!(json.get("daemon_version").is_none(), "{json}");
    }

    #[test]
    fn member_records_are_absent_from_an_older_state_and_from_a_single_daemon() {
        let older = r#"{"status":"running","groups":{},"watched_files":0,"last_change":null}"#;
        let state: DaemonState = serde_json::from_str(older).unwrap();
        assert!(state.members.is_empty());

        let json = serde_json::to_value(DaemonState::default()).unwrap();
        assert!(json.get("members").is_none());
    }

    #[test]
    fn member_records_round_trip_with_and_without_a_start() {
        let state = DaemonState {
            members: vec![
                MemberState {
                    member: "api".to_string(),
                    daemon_version: Some("1.2.3".to_string()),
                    daemon_started_at: Some(EpochMillis::from_millis(42)),
                    watched_file_count: Some(0),
                    ..Default::default()
                },
                MemberState {
                    member: "/repo/web/zaz.toml".to_string(),
                    daemon_version: None,
                    daemon_started_at: None,
                    watched_file_count: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["members"][0]["daemon_version"], "1.2.3");
        assert!(json["members"][1].get("daemon_version").is_none());
        assert_eq!(json["members"][0]["daemon_started_at"], 42);
        assert!(json["members"][1].get("daemon_started_at").is_none());
        assert_eq!(json["members"][0]["watched_file_count"], 0);
        assert!(json["members"][1].get("watched_file_count").is_none());

        let back: DaemonState = serde_json::from_value(json).unwrap();
        assert_eq!(back.members, state.members);
    }

    #[test]
    fn times_round_trip_as_epoch_milliseconds() {
        let state = DaemonState {
            last_change: Some(EpochMillis::from_millis(1_700_000_000_000)),
            daemon_started_at: Some(EpochMillis::from_millis(1_699_999_000_000)),
            groups: IndexMap::from([(
                "app".to_string(),
                GroupState {
                    name: "app".to_string(),
                    tasks: vec![ProcessState {
                        name: "test".to_string(),
                        last_started_at: Some(EpochMillis::from_millis(10)),
                        last_finished_at: Some(EpochMillis::from_millis(20)),
                        last_finish_carried: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };

        let json = serde_json::to_string(&state).unwrap();
        let back: DaemonState = serde_json::from_str(&json).unwrap();

        assert!(json.contains("\"last_change\":1700000000000"), "{json}");
        assert!(
            json.contains("\"daemon_started_at\":1699999000000"),
            "{json}"
        );
        assert!(json.contains("\"last_finished_at\":20"), "{json}");
        assert_eq!(back.daemon_started_at, state.daemon_started_at);
        assert_eq!(
            back.groups["app"].tasks[0].last_finished_at,
            Some(EpochMillis::from_millis(20))
        );
        assert!(back.groups["app"].tasks[0].last_finish_carried);
    }

    #[test]
    fn a_process_without_times_serializes_without_the_new_fields() {
        let json = serde_json::to_string(&ProcessState::default()).unwrap();

        assert!(!json.contains("last_started_at"), "{json}");
        assert!(!json.contains("last_finished_at"), "{json}");
        assert!(!json.contains("last_finish_carried"), "{json}");
    }

    #[test]
    fn an_owed_restart_crosses_the_wire_both_ways_between_versions() {
        let older =
            r#"{"name":"web","status":"starting","pid":7,"exit_code":null,"duration_ms":null}"#;
        let process: ProcessState = serde_json::from_str(older).unwrap();
        assert_eq!(process.restart_owed, None);

        let json = serde_json::to_string(&ProcessState::default()).unwrap();
        assert!(!json.contains("restart_owed"), "{json}");

        let owed = ProcessState {
            restart_owed: Some("waits for 'db'".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&owed).unwrap();
        let back: ProcessState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.restart_owed, owed.restart_owed);

        // An older client has to skip a key it does not know, so a process must not deny one.
        let newer = json.replacen('{', r#"{"a_later_field":true,"#, 1);
        let read: ProcessState = serde_json::from_str(&newer).unwrap();
        assert_eq!(read.restart_owed, owed.restart_owed);
    }

    #[test]
    fn a_state_without_errors_serializes_without_the_new_fields() {
        let json = serde_json::to_string(&DaemonState::default()).unwrap();

        assert!(!json.contains("load_error"), "{json}");
        assert!(!json.contains("member_errors"), "{json}");
    }

    #[test]
    fn load_error_round_trips_with_its_hint() {
        let state = DaemonState {
            load_error: Some(LoadError::new("env_file_missing", "no file").with_hint("create it")),
            ..Default::default()
        };

        let json = serde_json::to_string(&state).unwrap();
        let back: DaemonState = serde_json::from_str(&json).unwrap();

        assert_eq!(back.load_error, state.load_error);
    }

    #[test]
    fn group_state_serializes_services_key() {
        let group = GroupState {
            name: "server".to_string(),
            services: vec![ProcessState {
                name: "web".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        let json = serde_json::to_string(&group).unwrap();
        assert!(
            json.contains("\"services\""),
            "expected services key in {json}"
        );
        assert!(
            !json.contains("\"daemons\""),
            "daemons key must not be emitted: {json}"
        );
    }

    #[test]
    fn group_state_reads_legacy_daemons_key() {
        let legacy = r#"{"name":"server","status":"ready","tasks":[],"daemons":[{"name":"web","status":"running","pid":4242,"exit_code":null,"duration_ms":null}]}"#;

        let group: GroupState = serde_json::from_str(legacy).unwrap();
        assert_eq!(group.services.len(), 1);
        assert_eq!(group.services[0].name, "web");
        assert_eq!(group.services[0].pid, Some(4242));
    }
}

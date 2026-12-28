//! MCP tool server for zaz.
//!
//! Exposes a stdio-transport MCP server that AI assistants can use to query
//! daemon state and trigger control operations.

mod client;
mod error;
mod kind;
mod server;
mod types;

pub use error::McpError;
pub use kind::{probe_kind, DaemonKind};
pub use server::{run, McpRunOptions, ZazMcpServer};
pub use types::{
    ConfigGroup, ConfigReport, ConfigService, ConfigSettings, ConfigTask, DaemonStatusReport,
    DefinitionReport, EnvGroupReport, EnvLevelReport, EnvProcessReport, EnvRequest, EnvSourceInfo,
    EnvSourceKindReport, EnvStartReport, EnvToolReport, FiguresReport, GroupReport,
    GroupStatusReport, GroupSummary, GroupsReport, LeftOutReport, LogEntry, LogFormatReport,
    LogSourceReport, LogsReport, LogsRequest, MutationReport, OutputKindReport, ProcessKind,
    ProcessKindOfRun, ProcessReport, ProcessStatusReport, RecordWriterReport, RecordingInfo,
    RecordingStateReport, RecordsOutcomes, RecordsRequest, RecordsTarget, RecordsToolReport,
    RestartGroupRequest, RestartProcessRequest, RunEndReport, RunKindReport, RunRecordReport,
    RunUsageReport, SignalReport, SilenceReport, SpawnedReport, StartCauseReport, StatusReport,
    StopReasonReport, StoreReadReport,
};

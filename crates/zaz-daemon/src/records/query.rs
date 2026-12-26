//! A read of the records of one task, service, or group.

use super::figures::{group_figures, started_nothing, task_figures, Definition};
use super::store::read_process;
use super::{
    EndKind, Outcomes, RecordKind, RecordTarget, RecordsReader, RecordsReport, RunEnd, RunReport,
    StoreRead, StoredRecord,
};
use crate::api::ApiResponse;
use crate::error::RecordsError;

const DEFAULT_LIMIT: usize = 100;

/// The most records one answer carries. A larger limit reads as this one.
const MAX_LIMIT: usize = 1_000;

/// A request that names something that can be read.
#[derive(Debug, Clone)]
pub(crate) struct RecordsQuery {
    pub(crate) target: RecordTarget,
    pub(crate) group: String,

    /// None for a group, and only for a group.
    pub(crate) name: Option<String>,

    limit: usize,
    before: Option<i64>,
    outcomes: Outcomes,
}

impl RecordsQuery {
    pub(crate) fn new(
        target: RecordTarget,
        group: String,
        name: Option<String>,
        limit: Option<usize>,
        before: Option<i64>,
        outcomes: Option<Outcomes>,
    ) -> Result<Self, String> {
        let name = name.filter(|name| !name.is_empty());
        let problem = if group.is_empty() {
            Some("`group` is empty")
        } else {
            match (target, &name) {
                (RecordTarget::Task, None) => Some("a task query needs the task's `name`"),
                (RecordTarget::Service, None) => Some("a service query needs the service's `name`"),
                (RecordTarget::Group, Some(_)) => Some("a group query takes no `name`"),
                _ => None,
            }
        };
        if let Some(problem) = problem {
            return Err(format!(
                "invalid run record query [invalid_records_query]: {problem}"
            ));
        }

        Ok(Self {
            target,
            group,
            name,
            limit: limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT),
            before,
            outcomes: outcomes.unwrap_or_default(),
        })
    }
}

/// Answer `query` from the store. This waits on the disk and on the store's locks, so no event loop
/// calls it.
pub(crate) fn answer(
    query: &RecordsQuery,
    reader: RecordsReader,
    definition: &Definition,
) -> ApiResponse {
    match read(query, reader, definition) {
        Ok(report) => ApiResponse::Records { report },
        Err(e) => ApiResponse::error(format!(
            "cannot read the run records [records_unreadable]: {e}"
        )),
    }
}

fn read(
    query: &RecordsQuery,
    reader: RecordsReader,
    definition: &Definition,
) -> Result<RecordsReport, RecordsError> {
    let kind = match query.target {
        RecordTarget::Task => RecordKind::Task,
        RecordTarget::Service => RecordKind::Service,
        RecordTarget::Group => RecordKind::Group,
    };
    let name = query.name.as_deref().unwrap_or_default();

    // Figures need every record of the process. A service has none, so only its page is read, with
    // one more record to tell whether older ones exist.
    let page = (query.target == RecordTarget::Service)
        .then(|| (query.before, query.limit.saturating_add(1)));
    let (store, records) = match &reader.path {
        None => (StoreRead::NotOpened, Vec::new()),
        Some(path) => match read_process(path, kind, &query.group, name, page)? {
            Some(records) => (StoreRead::Read, records),
            None => (StoreRead::Missing, Vec::new()),
        },
    };

    // With no store opened, counts of zero would claim that no run is recorded.
    let (figures, unplaced) = match query.target {
        _ if store == StoreRead::NotOpened => (Vec::new(), 0),
        RecordTarget::Task => (vec![task_figures(&records, definition, query.outcomes)], 0),
        RecordTarget::Group => group_figures(&records, definition, query.outcomes),
        RecordTarget::Service => (Vec::new(), 0),
    };

    let mut older = records
        .iter()
        .filter(|record| query.before.map_or(true, |before| record.id < before));
    let shown: Vec<RunReport> = older.by_ref().take(query.limit).map(report).collect();
    let next_before = older.next().and(shown.last()).map(|record| record.id);

    Ok(RecordsReport {
        project: None,
        kind: query.target,
        group: query.group.clone(),
        name: query.name.clone(),
        recording: reader.recording,
        store,
        dropped: reader.dropped,
        waiting: reader.waiting,
        records: shown,
        next_before,
        definition: definition.state(),
        figures,
        unplaced,
    })
}

fn report(stored: &StoredRecord) -> RunReport {
    let record = &stored.record;
    let millis = |duration: std::time::Duration| u64::try_from(duration.as_millis()).ok();
    let (end, exit_code, signal, end_text) = match &record.end {
        RunEnd::Exited(code) => (EndKind::Exit, Some(*code), None, None),
        RunEnd::Signaled(signal) => (EndKind::Signal, None, Some(*signal), None),
        RunEnd::NeverSpawned(why) => (EndKind::NeverSpawned, None, None, Some(why.clone())),
        RunEnd::Unobserved(why) => (EndKind::Unobserved, None, None, Some(why.clone())),
        RunEnd::Ready => (EndKind::Ready, None, None, None),
        RunEnd::Failed => (EndKind::Failed, None, None, None),
        RunEnd::Cut => (EndKind::Cut, None, None, None),
        RunEnd::Unknown => (EndKind::Unknown, None, None, None),
    };

    RunReport {
        id: stored.id,
        command: record.command.clone(),
        started_at: record.started,
        finished_at: record.finished,
        duration_ms: millis(record.duration).filter(|_| !started_nothing(stored)),
        ready_ms: record.ready.and_then(millis),
        end,
        exit_code,
        signal,
        end_text,
        stopped_by: record.stopper,
        started_by: record.trigger,
        spawned: record.spawned.clone(),
        writer: stored.writer,
        version: stored.version.clone(),
    }
}

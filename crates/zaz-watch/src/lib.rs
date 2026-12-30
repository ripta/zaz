//! File watching for zaz.
//!
//! Provides filesystem monitoring with glob pattern matching and debouncing.

mod backend;
mod batch;
mod error;
mod glob;
mod known;
mod paths;
mod rule;
mod spelling;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod volume;
mod walk;
mod watcher;

pub use batch::EventBatch;
pub use error::{WalkError, WatchError};
pub use glob::{default_ignores, PatternSet};
pub use known::WalkedFiles;
pub use paths::{normalize, source_key};
pub use spelling::{misspelling, Misspelling};
pub use walk::WalkPlan;
pub use watcher::{
    FileEvent, FileEventKind, PendingWatch, SourceIssue, SourcePrints, TreeChanges, WatchTicket,
    Watcher, WatcherConfig, WatcherStart,
};

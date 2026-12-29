//! File watching for zaz.
//!
//! Provides filesystem monitoring with glob pattern matching and debouncing.

mod batch;
mod detached;
mod error;
mod glob;
mod paths;
mod rule;
mod spelling;
#[cfg(test)]
mod volume;
mod walk;
mod watcher;

pub use batch::EventBatch;
pub use error::{WalkError, WatchError};
pub use glob::{default_ignores, PatternSet};
pub use paths::normalize;
pub use spelling::{misspelling, Misspelling};
pub use walk::WalkPlan;
pub use watcher::{FileEvent, FileEventKind, TreeChanges, Watcher, WatcherConfig};

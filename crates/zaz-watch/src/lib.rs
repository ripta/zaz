//! File watching for zaz.
//!
//! Provides filesystem monitoring with glob pattern matching and debouncing.

mod batch;
mod error;
mod glob;
mod paths;
mod rule;
mod walk;
mod watcher;

pub use batch::EventBatch;
pub use error::{WalkError, WatchError};
pub use glob::PatternSet;
pub use paths::normalize;
pub use walk::WalkPlan;
pub use watcher::{default_ignores, FileEvent, FileEventKind, TreeChanges, Watcher, WatcherConfig};

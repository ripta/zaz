//! Task command runner.

use crate::{CommandEnd, CommandOutput, Executor, OutputLine, ProcessError, StreamingRun};
use tokio::sync::mpsc;
use zaz_config::TaskCommand;

/// Runs task commands sequentially.
#[derive(Clone)]
pub struct TaskRunner {
    executor: Executor,
}

impl TaskRunner {
    /// Create a new task runner.
    pub fn new(executor: Executor) -> Self {
        Self { executor }
    }

    /// Run a raw command string and return the output.
    pub async fn run(&self, command: &str) -> Result<CommandOutput, ProcessError> {
        self.executor.run(command).await
    }

    /// Spawn a command without driving it, so the caller has its process group first.
    pub fn spawn_streaming(&self, command: &str) -> Result<StreamingRun, ProcessError> {
        self.executor.spawn_streaming(command)
    }

    /// Run a command, streaming its output through `output_tx` as it arrives.
    pub async fn run_streaming(
        &self,
        command: &str,
        output_tx: mpsc::Sender<OutputLine>,
    ) -> Result<CommandEnd, ProcessError> {
        self.executor.run_streaming(command, output_tx).await
    }

    /// Run a single task command.
    pub async fn run_one(&self, task: &TaskCommand) -> Result<(), ProcessError> {
        tracing::info!(name = %task.name(), "running task command");
        self.executor.run(&task.command).await?;
        tracing::info!(name = %task.name(), "task command completed");
        Ok(())
    }

    /// Run all task commands in sequence.
    /// Stops on first error (fail-fast).
    pub async fn run_all(&self, tasks: &[TaskCommand]) -> Result<(), ProcessError> {
        for task in tasks {
            self.run_one(task).await?;
        }
        Ok(())
    }
}

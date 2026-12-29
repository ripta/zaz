//! The files a task run covers, and the command they expand to.
//!
//! A run that a file change started covers the changed files. Any other run covers every file its
//! group's patterns select. Those are listed by the run's worker, so a large tree never holds up
//! the engine.

use super::*;
use crate::detached::{self, DetachedError};
use std::ffi::OsString;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;
use zaz_vars::{Expander, VarError, FILE_CONTEXT_BUILTINS};
use zaz_watch::{WalkError, WalkPlan};

/// How often a listing looks for a stop of the whole registry, which wakes nobody.
const STOP_POLL: Duration = Duration::from_millis(20);

/// The files a task run covers. With no changed file, that is every file its group selects.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RunFiles {
    /// In first-seen order.
    changed: IndexSet<PathBuf>,

    /// The run also stands for one that no file change started, so the changed files do not
    /// narrow it.
    every: bool,
}

impl RunFiles {
    pub(super) fn every() -> Self {
        Self {
            changed: IndexSet::new(),
            every: true,
        }
    }

    pub(super) fn changed(files: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            changed: files.into_iter().collect(),
            every: false,
        }
    }

    pub(super) fn covers_every(&self) -> bool {
        self.every || self.changed.is_empty()
    }

    pub(super) fn has_changes(&self) -> bool {
        !self.changed.is_empty()
    }

    pub(super) fn into_changed(self) -> Vec<PathBuf> {
        self.changed.into_iter().collect()
    }

    /// Cover what `other` covers too.
    pub(super) fn join(&mut self, other: &RunFiles) {
        self.every = self.covers_every() || other.covers_every();
        self.changed.extend(other.changed.iter().cloned());
    }

    /// Cover the changed files of `other` too, and no more.
    ///
    /// This is for a rerun that a restart owes. It stands in for whatever run the restart leads to,
    /// and stays as narrow as the run that the restart stopped.
    pub(super) fn join_changed(&mut self, other: &RunFiles) {
        self.every = self.covers_every();
        self.changed.extend(other.changed.iter().cloned());
    }
}

/// A task's command as the config has it, and as it runs.
pub(super) struct CommandText {
    pub(super) written: String,
    pub(super) run: RunCommand,
}

pub(super) enum RunCommand {
    Ready(Expanded),

    /// The command names files, and the run covers every file its group selects.
    EveryFile {
        plan: WalkPlan,
        vars: Context,
    },
}

/// A command with every variable filled in.
pub(super) struct Expanded {
    pub(super) text: String,

    /// How much longer the file variables made the text.
    list_bytes: usize,

    /// What the task's log says is running.
    pub(super) shown: String,
}

impl Expanded {
    pub(super) fn plain(text: String) -> Self {
        Self {
            shown: text.clone(),
            text,
            list_bytes: 0,
        }
    }

    /// What a failure to spawn the command says. Only `E2BIG` proves that the command or its
    /// environment was too long. The exit codes a shell uses for that have other causes too.
    pub(super) fn spawn_error(
        &self,
        error: ProcessError,
        env: &HashMap<OsString, OsString>,
    ) -> ProcessError {
        match &error {
            ProcessError::Spawn(source) if source.raw_os_error() == Some(nix::libc::E2BIG) => {
                let env_bytes = env.iter().map(|(k, v)| k.len() + v.len() + 2).sum();
                ProcessError::NotStarted(self.too_long(env_bytes))
            }
            _ => error,
        }
    }

    fn too_long(&self, env_bytes: usize) -> String {
        let command = self.text.len();
        let list = self.list_bytes;
        let mut message = format!(
            "the system refused to start the command, because the command and its environment are \
             too long. The command is {command} bytes, {list} of them from file variables such as \
             ${{zaz:files}}. The environment is {env_bytes} bytes."
        );

        if list > (command + env_bytes) / 2 {
            message.push_str(
                " Use a command that takes a whole directory instead of a list of files.",
            );
        }

        message
    }
}

impl Engine {
    /// Expand a task's command for a run that covers `files`.
    ///
    /// An undefined variable fails here, before any file is listed.
    pub(super) fn command_for(
        &self,
        group_name: &str,
        written: &str,
        files: &RunFiles,
    ) -> Result<CommandText, VarError> {
        let vars = self.vars_with_files(Vec::new());
        let bare = Expander::new(&vars).expand(written)?;

        let names_files = zaz_vars::references(written)
            .iter()
            .any(|name| FILE_CONTEXT_BUILTINS.contains(name));

        let run = match self.group_patterns.get(group_name) {
            Some(patterns) if names_files && files.covers_every() => RunCommand::EveryFile {
                plan: self.watcher.walk_plan().selecting(patterns.clone()),
                vars,
            },
            _ if names_files => {
                let vars = vars.with_files(files.changed.iter().cloned().collect());
                let text = Expander::new(&vars).expand(written)?;

                RunCommand::Ready(Expanded {
                    list_bytes: text.len().saturating_sub(bare.len()),
                    ..Expanded::plain(text)
                })
            }
            _ => RunCommand::Ready(Expanded::plain(bare)),
        };

        Ok(CommandText {
            written: written.to_string(),
            run,
        })
    }
}

impl CommandText {
    /// Finish the expansion, on the run's worker. None when a stop reached the run first.
    pub(super) async fn resolve(
        self,
        groups: &GroupRegistry,
        restart: &mut watch::Receiver<bool>,
    ) -> Result<Option<Expanded>, ProcessError> {
        let (plan, vars) = match self.run {
            RunCommand::Ready(expanded) => return Ok(Some(expanded)),
            RunCommand::EveryFile { plan, vars } => (plan, vars),
        };

        let Some(files) = list(move |cancel| plan.files(cancel), groups, restart).await? else {
            return Ok(None);
        };

        let failed = |e: VarError| ProcessError::NotStarted(e.to_string());
        let count = files.len();
        let bare = Expander::new(&vars).expand(&self.written).map_err(failed)?;
        let vars = vars.with_files(files);
        let text = Expander::new(&vars).expand(&self.written).map_err(failed)?;

        // The whole list would put a line as long as the tree is large in the log of every start.
        Ok(Some(Expanded {
            list_bytes: text.len().saturating_sub(bare.len()),
            text,
            shown: format!("{} (matching files: {count})", self.written),
        }))
    }
}

/// Run `walk` on a thread of its own. None when a stop reached the run first, which also cancels
/// the walk.
async fn list<W>(
    walk: W,
    groups: &GroupRegistry,
    restart: &mut watch::Receiver<bool>,
) -> Result<Option<Vec<PathBuf>>, ProcessError>
where
    W: FnOnce(&AtomicBool) -> Result<Vec<PathBuf>, WalkError> + Send + 'static,
{
    let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
    let flag = Arc::clone(&cancel.0);
    let (done_tx, mut done_rx) = oneshot::channel();

    detached::run(
        "zaz-list",
        move || walk(&flag),
        move |result| {
            // Nothing is left to tell when the run was stopped.
            let _ = done_tx.send(result);
        },
    );

    let result = loop {
        // Read here and not only on a change, since a restart may have come before the listing.
        // The run's worker claims the restart itself, ahead of the spawn.
        if groups.is_stopping() || *restart.borrow() {
            return Ok(None);
        }

        tokio::select! {
            result = &mut done_rx => break result,
            () = tokio::time::sleep(STOP_POLL) => {}
        }
    };

    let reason = match result {
        Ok(Ok(Ok(files))) => return Ok(Some(files)),
        Ok(Ok(Err(error))) => error.to_string(),
        Ok(Err(DetachedError::Spawn(error))) => format!("no thread to list them on: {error}"),
        Ok(Err(DetachedError::Panicked)) | Err(_) => "the listing panicked".to_string(),
    };

    Err(ProcessError::NotStarted(format!(
        "cannot list the files the group matches: {reason}"
    )))
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{guarded_engine, pump_until, read_trace, KillOnDrop};
    use super::*;
    use tempfile::TempDir;

    /// A project directory whose tasks record what their file variables expand to.
    struct Project {
        dir: TempDir,
        root: PathBuf,
    }

    impl Project {
        /// `config` names the trace directory as `@OUT@`, which no group's patterns match.
        fn new(config: &str, files: &[&str]) -> Self {
            let dir = TempDir::new().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let project = Self { dir, root };

            for file in files {
                project.write(file);
            }
            std::fs::create_dir(project.root.join("out")).unwrap();
            project.configure(config);

            project
        }

        fn configure(&self, config: &str) {
            let out = self.root.join("out").display().to_string();
            std::fs::write(self.config_path(), config.replace("@OUT@", &out)).unwrap();
        }

        fn config_path(&self) -> PathBuf {
            self.dir.path().join("zaz.toml")
        }

        fn write(&self, file: &str) {
            let path = self.root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }

        fn paths(&self, files: &[&str]) -> String {
            let paths: Vec<String> = files
                .iter()
                .map(|file| self.root.join(file).display().to_string())
                .collect();

            paths.join(" ")
        }

        fn trace(&self, name: &str) -> Vec<String> {
            read_trace(&self.root.join("out").join(name))
        }

        /// The last line of a trace, once it has `count`.
        async fn run(&self, engine: &mut Engine, name: &str, count: usize) -> String {
            let ran = pump_until(engine, |_| self.trace(name).len() >= count).await;
            assert!(ran, "{name} ran {:?}", self.trace(name));

            self.trace(name).pop().unwrap()
        }

        async fn save(&self, engine: &mut Engine, file: &str) {
            let event = FileEvent {
                path: self.root.join(file),
                kind: zaz_watch::FileEventKind::Modified,
                source: None,
            };
            engine.route_changes(vec![event]).await.unwrap();
        }

        async fn started(&self) -> KillOnDrop {
            let mut engine = guarded_engine(&self.config_path());
            engine.startup().await.unwrap();

            engine
        }
    }

    fn logs(engine: &mut Engine, task: &str) -> String {
        engine.process_incoming_logs().unwrap();
        let lines = engine.get_logs(task, None).unwrap();

        lines
            .into_iter()
            .map(|line| line.content)
            .collect::<Vec<_>>()
            .join("\n")
    }

    const TREE: &[&str] = &[
        "pkg/a/a.go",
        "pkg/b/b.go",
        "pkg/b/c.go",
        "pkg/gen/g.go",
        "top.txt",
    ];

    /// Every run without a file change covers all the files its group selects, in each of the three
    /// variables. A save covers only itself. Catches a trigger that still expands to nothing, where
    /// `go test ${zaz:dirs}` fails with no test failing.
    #[tokio::test]
    async fn a_run_without_a_change_covers_every_matching_file() {
        let config = r#"
[[group]]
name = "dep"
patterns = ["*.dep"]
[[group.task]]
name = "dep"
command = "true"

[[group]]
name = "g"
patterns = ["**/*.go"]
ignore = ["pkg/gen/**"]
depends_on = ["dep"]
[[group.task]]
name = "t"
command = "echo \"${zaz:files}|${zaz:dirs}|${zaz:prefix}\" >> '@OUT@/t'"
[[group.task]]
name = "change"
command = "echo \"${zaz:files}\" >> '@OUT@/change'"
on_change_only = true
"#;
        let project = Project::new(config, TREE);
        let files = project.paths(&["pkg/a/a.go", "pkg/b/b.go", "pkg/b/c.go"]);
        let every = format!(
            "{files}|{}|{}",
            project.paths(&["pkg/a", "pkg/b"]),
            project.paths(&["pkg"])
        );

        let mut engine = project.started().await;
        assert_eq!(project.run(&mut engine, "t", 1).await, every, "startup");
        engine.wait_for_tasks().await;

        engine.restart_group("g").await.unwrap();
        assert_eq!(project.run(&mut engine, "t", 2).await, every, "restart");
        engine.wait_for_tasks().await;

        engine.restart_group("dep").await.unwrap();
        assert_eq!(project.run(&mut engine, "t", 3).await, every, "dependency");
        engine.wait_for_tasks().await;

        assert!(project.trace("change").is_empty());
        engine.restart_process("g", "change").await.unwrap();
        assert_eq!(
            project.run(&mut engine, "change", 1).await,
            files,
            "process restart"
        );
        engine.wait_for_tasks().await;

        project.configure(&config.replace("pkg/gen/**", "pkg/b/**"));
        engine.reload_config().await;
        let reloaded = project.run(&mut engine, "t", 4).await;
        assert!(
            reloaded.starts_with(&format!(
                "{}|",
                project.paths(&["pkg/a/a.go", "pkg/gen/g.go"])
            )),
            "reload: {reloaded}"
        );
        engine.wait_for_tasks().await;

        project.save(&mut engine, "pkg/a/a.go").await;
        let saved = project.run(&mut engine, "t", 5).await;
        assert!(
            saved.starts_with(&format!("{}|", project.paths(&["pkg/a/a.go"]))),
            "save: {saved}"
        );

        engine.shutdown().await.unwrap();
    }

    /// A restart stops a startup run with a save queued behind it. Catches a rerun narrowed to the
    /// saved file, which would leave the rest of the startup run undone.
    #[tokio::test]
    async fn a_save_does_not_narrow_the_rerun_of_a_run_that_covers_every_file() {
        let project = Project::new(
            r#"
[[group]]
name = "g"
patterns = ["**/*.go"]
ignore = ["pkg/gen/**"]
[[group.task]]
name = "t"
command = "echo \"${zaz:files}\" >> '@OUT@/t'; while [ -d '@OUT@' ] && [ ! -f '@OUT@/go' ]; do sleep 0.02; done"
"#,
            TREE,
        );
        let every = project.paths(&["pkg/a/a.go", "pkg/b/b.go", "pkg/b/c.go"]);
        let mut engine = project.started().await;
        project.run(&mut engine, "t", 1).await;

        project.save(&mut engine, "pkg/a/a.go").await;
        engine.restart_group("g").await.unwrap();
        assert_eq!(project.run(&mut engine, "t", 2).await, every);

        std::fs::write(project.root.join("out/go"), "").unwrap();
        engine.wait_for_tasks().await;
        engine.shutdown().await.unwrap();
    }

    /// A save joins a group whose startup run still waits for a dependency. Its startup task covers
    /// every file. Its `on_change_only` task missed no run, so it covers the save alone.
    #[tokio::test]
    async fn a_save_that_joins_a_waiting_startup_run_does_not_narrow_it() {
        let project = Project::new(
            r#"
[[group]]
name = "dep"
patterns = ["*.dep"]
[[group.task]]
name = "dep"
command = "while [ -d '@OUT@' ] && [ ! -f '@OUT@/go' ]; do sleep 0.02; done"

[[group]]
name = "g"
patterns = ["**/*.go"]
ignore = ["pkg/gen/**"]
depends_on = ["dep"]
[[group.task]]
name = "t"
command = "echo \"${zaz:files}\" >> '@OUT@/t'"
[[group.task]]
name = "change"
command = "echo \"${zaz:files}\" >> '@OUT@/change'"
on_change_only = true
"#,
            TREE,
        );
        let mut engine = project.started().await;
        project.save(&mut engine, "pkg/a/a.go").await;
        assert!(project.trace("t").is_empty(), "the group waits");

        std::fs::write(project.root.join("out/go"), "").unwrap();
        assert_eq!(
            project.run(&mut engine, "t", 1).await,
            project.paths(&["pkg/a/a.go", "pkg/b/b.go", "pkg/b/c.go"])
        );
        assert_eq!(
            project.run(&mut engine, "change", 1).await,
            project.paths(&["pkg/a/a.go"])
        );

        engine.shutdown().await.unwrap();
    }

    /// The system refuses a command that is too long, and the log says so with a way out. Catches a
    /// bare spawn error, which does not say that the file list is what grew.
    #[tokio::test]
    async fn a_list_too_long_for_a_command_line_fails_with_a_suggestion() {
        let project = Project::new(
            r#"
[[group]]
name = "g"
patterns = ["**/*.go"]
[[group.task]]
name = "t"
command = "true ${zaz:files}"
on_change_only = true
"#,
            &[],
        );
        let mut engine = project.started().await;
        let long = "d".repeat(200);
        let events = (0..12_000)
            .map(|n| FileEvent {
                path: project.root.join(format!("{long}/{n}.go")),
                kind: zaz_watch::FileEventKind::Modified,
                source: None,
            })
            .collect();

        engine.route_changes(events).await.unwrap();
        assert!(!engine.wait_for_tasks().await);

        let logs = logs(&mut engine, "t");
        let failure = logs.lines().last().unwrap();
        assert!(failure.contains("too long"), "{failure}");
        assert!(failure.contains("whole directory"), "{failure}");

        engine.shutdown().await.unwrap();
    }

    /// Catches a cause that is guessed. A long command that the file list did not lengthen gets no
    /// advice about the list, and the exit codes a shell uses for a list too long get no claim.
    #[tokio::test]
    async fn a_failure_the_list_did_not_cause_does_not_blame_it() {
        let config = r#"
[[group]]
name = "g"
patterns = ["**/*.go"]
[[group.task]]
name = "long"
command = "true ${zaz:files} @PAD@"
[[group.task]]
name = "code"
command = "exit 126 # ${zaz:files}"
"#;
        let project = Project::new(&config.replace("@PAD@", &"x".repeat(1_500_000)), TREE);
        let mut engine = project.started().await;
        assert!(!engine.wait_for_tasks().await);

        let long = logs(&mut engine, "long");
        let failure = long.lines().last().unwrap();
        assert!(failure.contains("too long"), "{failure}");
        assert!(!failure.contains("whole directory"), "{failure}");
        assert!(!logs(&mut engine, "code").contains("too long"));

        engine.shutdown().await.unwrap();
    }

    /// A restart and a shutdown each end a listing that would otherwise go on. Catches a run that
    /// holds up either one until a slow tree has been walked.
    #[tokio::test]
    async fn a_stop_cancels_the_listing() {
        for by_restart in [true, false] {
            let groups = GroupRegistry::new();
            let (restart, mut listener) = watch::channel(false);
            let (cancelled_tx, cancelled) = oneshot::channel();
            let walk = move |cancel: &AtomicBool| {
                while !cancel.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let _ = cancelled_tx.send(());

                Err(WalkError::Cancelled)
            };

            let stop = async {
                if by_restart {
                    restart.send_replace(true);
                } else {
                    groups.terminate();
                }
            };
            let (listed, ()) = tokio::join!(list(walk, &groups, &mut listener), stop);

            assert_eq!(listed.unwrap(), None, "by_restart={by_restart}");
            cancelled.await.unwrap();
        }
    }
}

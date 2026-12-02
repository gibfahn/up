/*!
On-disk state of `up run` invocations, used by `up logs` to show what is currently running.

Layout of a run directory (`$UP_TEMP_DIR/runs/<start_time>/`):

- `up.lock`: locked by the `up run` process for the whole run, contains its pid and command.
- `<task>/`: created for every task when the run starts (the task is queued).
- `<task>/started`: created when the task starts running.
- `<task>/status`: created when the task finishes, contains the final status.
- `<task>/task_stdout_stderr.txt`: output of the task's commands.
*/

use crate::tasks::task::TaskStatus;
use crate::utils::files;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use chrono::DateTime;
use chrono::SecondsFormat;
use chrono::Utc;
use color_eyre::eyre::Context;
use color_eyre::eyre::Result;
use color_eyre::eyre::bail;
use color_eyre::eyre::eyre;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io::Write;
use std::time::Duration;
use std::time::SystemTime;

/// File in the run directory locked by the running `up run` process.
const LOCK_FILE: &str = "up.lock";
/// File in the task directory created when a task starts.
const STARTED_FILE: &str = "started";
/// File in the task directory created when a task finishes.
const STATUS_FILE: &str = "status";
/// File in the task directory that task command output is written to.
pub(crate) const OUTPUT_FILE: &str = "task_stdout_stderr.txt";

/// Directory containing all the run directories.
pub(crate) fn runs_dir(temp_dir: &Utf8Path) -> Utf8PathBuf {
    temp_dir.join("runs")
}

/// Directory for the run that started at `start_time`.
pub(crate) fn run_dir(temp_dir: &Utf8Path, start_time: &DateTime<Utc>) -> Utf8PathBuf {
    runs_dir(temp_dir).join(
        start_time
            .to_rfc3339_opts(SecondsFormat::AutoSi, true)
            // : is not an allowed filename character in Finder.
            .replace(':', "_"),
    )
}

/// Lock held by the `up run` process for the duration of a run. Released on drop or process exit.
#[derive(Debug)]
pub(crate) struct RunLock {
    /// The locked file, kept open to keep the lock.
    _file: File,
}

impl RunLock {
    /// Create the run directory and lock it, recording the current pid and command.
    pub(crate) fn acquire(run_dir: &Utf8Path) -> Result<Self> {
        files::create_dir_all(run_dir)?;
        let path = run_dir.join(LOCK_FILE);
        let mut file = File::create(&path).wrap_err_with(|| format!("Failed to create {path}"))?;
        file.try_lock()
            .wrap_err_with(|| format!("Failed to lock {path}"))?;
        writeln!(
            file,
            "pid {pid}: {command}",
            pid = std::process::id(),
            command = std::env::args().collect::<Vec<_>>().join(" ")
        )?;
        Ok(Self { _file: file })
    }
}

/// Record that a task has started running.
pub(crate) fn mark_started(task_dir: &Utf8Path) -> Result<()> {
    let path = task_dir.join(STARTED_FILE);
    File::create(&path).wrap_err_with(|| format!("Failed to create {path}"))?;
    Ok(())
}

/// Record that a task has finished running.
pub(crate) fn mark_finished(task_dir: &Utf8Path, status: &TaskStatus) -> Result<()> {
    let path = task_dir.join(STATUS_FILE);
    let status = match status {
        TaskStatus::Incomplete => "incomplete",
        TaskStatus::Skipped => "skipped",
        TaskStatus::Passed => "passed",
        TaskStatus::Failed(_) => "failed",
    };
    fs::write(&path, status).wrap_err_with(|| format!("Failed to write {path}"))?;
    Ok(())
}

/// A previous or current `up run` invocation.
#[derive(Debug)]
pub(crate) struct Run {
    /// Run directory.
    pub(crate) dir: Utf8PathBuf,
    /// Whether the `up run` process is still running.
    pub(crate) live: bool,
}

/// Current state of a task in a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TaskState {
    /// Waiting to be run.
    Queued,
    /// Currently running.
    Running,
    /// Started but never finished (the `up run` process exited).
    Aborted,
    /// Finished with this status (e.g. `passed`).
    Finished(String),
}

/// A task in a run.
#[derive(Debug)]
pub(crate) struct RunTask {
    /// Task name.
    pub(crate) name: String,
    /// Task state.
    pub(crate) state: TaskState,
    /// How long the task ran for (or has been running for).
    pub(crate) elapsed: Option<Duration>,
    /// Task output file, if it exists.
    pub(crate) output_file: Option<Utf8PathBuf>,
}

impl Run {
    /// Name of the run (its start time).
    pub(crate) fn name(&self) -> &str {
        self.dir.file_name().unwrap_or_default()
    }

    /// Contents of the lock file (pid and command line).
    pub(crate) fn description(&self) -> String {
        fs::read_to_string(self.dir.join(LOCK_FILE))
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    /// Re-check whether the `up run` process still holds the lock.
    pub(crate) fn refresh(&mut self) {
        self.live = is_locked(&self.dir.join(LOCK_FILE));
    }

    /// The tasks in this run, sorted by name.
    pub(crate) fn tasks(&self) -> Result<Vec<RunTask>> {
        let mut tasks = Vec::new();
        for entry in self
            .dir
            .read_dir_utf8()
            .wrap_err_with(|| format!("Failed to read run dir {}", self.dir))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let started = modified(&dir.join(STARTED_FILE));
            let status_path = dir.join(STATUS_FILE);
            let finished = modified(&status_path);

            let state = match (started, finished) {
                (_, Some(_)) => TaskState::Finished(
                    fs::read_to_string(&status_path)
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                ),
                (Some(_), None) if self.live => TaskState::Running,
                (Some(_), None) => TaskState::Aborted,
                (None, None) => TaskState::Queued,
            };
            let elapsed = started.map(|started| {
                finished
                    .unwrap_or_else(SystemTime::now)
                    .duration_since(started)
                    .unwrap_or_default()
            });
            let output_file = Some(dir.join(OUTPUT_FILE)).filter(|p| p.exists());

            tasks.push(RunTask {
                name: entry.file_name().to_owned(),
                state,
                elapsed,
                output_file,
            });
        }
        tasks.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(tasks)
    }
}

/**
Find the run to show: the most recent live run, or the most recent run if none are live.
Errors if there are no runs that were created by a version of up that supports `up logs`.
*/
pub(crate) fn current_run(temp_dir: &Utf8Path) -> Result<Run> {
    let runs_dir = runs_dir(temp_dir);
    if !runs_dir.exists() {
        bail!("No up runs found in {runs_dir}");
    }
    let mut dirs = Vec::new();
    for entry in runs_dir
        .read_dir_utf8()
        .wrap_err_with(|| format!("Failed to read runs dir {runs_dir}"))?
    {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.into_path());
        }
    }
    // Directory names are RFC 3339 timestamps, so newest sorts last.
    dirs.sort();

    let run_count = dirs.len();
    let mut newest = None;
    for dir in dirs.into_iter().rev() {
        let lock_file = dir.join(LOCK_FILE);
        if is_locked(&lock_file) {
            return Ok(Run { dir, live: true });
        }
        // Skip runs from up versions that didn't write lock files.
        if newest.is_none() && lock_file.exists() {
            newest = Some(Run { dir, live: false });
        }
    }
    newest.ok_or_else(|| {
        eyre!(
            "Found {run_count} up runs in {runs_dir}, but none were started by a version of up \
             that supports `up logs` (no {LOCK_FILE} file). Re-run `up run` with this version."
        )
    })
}

/// Whether another process holds the lock on `path`.
fn is_locked(path: &Utf8Path) -> bool {
    let Ok(file) = OpenOptions::new().read(true).open(path) else {
        return false;
    };
    // Lock (if we got it) is released when `file` is dropped.
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
}

/// Modification time of a file, if it exists.
fn modified(path: &Utf8Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre::ensure;

    #[test]
    fn test_run_state() -> Result<()> {
        let temp_dir = Utf8PathBuf::try_from(std::env::temp_dir())?
            .join(format!("up_run_state_test_{}", std::process::id()));
        _ = fs::remove_dir_all(&temp_dir);
        let run_dir = run_dir(&temp_dir, &Utc::now());

        let lock = RunLock::acquire(&run_dir)?;
        for task in ["queued", "running", "done"] {
            files::create_dir_all(run_dir.join(task))?;
        }
        mark_started(&run_dir.join("running"))?;
        mark_started(&run_dir.join("done"))?;
        mark_finished(&run_dir.join("done"), &TaskStatus::Passed)?;

        let run = current_run(&temp_dir)?;
        ensure!(run.live);
        let states: Vec<_> = run.tasks()?.into_iter().map(|t| t.state).collect();
        ensure!(
            states
                == [
                    TaskState::Finished("passed".to_owned()),
                    TaskState::Queued,
                    TaskState::Running,
                ],
            "{states:?}"
        );

        drop(lock);
        // Processes spawned by other tests briefly hold a copy of the lock fd between fork and
        // exec, so give it a moment to be released.
        let start = std::time::Instant::now();
        while is_locked(&run_dir.join(LOCK_FILE)) && start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let run = current_run(&temp_dir)?;
        ensure!(!run.live);
        let states: Vec<_> = run.tasks()?.into_iter().map(|t| t.state).collect();
        ensure!(states.get(2) == Some(&TaskState::Aborted), "{states:?}");

        fs::remove_dir_all(&temp_dir)?;
        Ok(())
    }
}

//! Show what the current (or most recent) `up run` is doing, and view task logs.

use crate::cmd_debug;
use crate::exec::UpDuct;
use crate::exec::cmd_log;
use crate::opts::LogsOptions;
use crate::run_state;
use crate::run_state::Run;
use crate::run_state::RunTask;
use crate::run_state::TaskState;
use crate::utils::files;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use color_eyre::eyre::Result;
use color_eyre::eyre::bail;
use color_eyre::eyre::eyre;
use console::Term;
use console::style;
use duct::Expression;
use itertools::Itertools;
use signal_hook::consts::SIGHUP;
use signal_hook::consts::SIGINT;
use signal_hook::consts::SIGTERM;
use std::cmp::Reverse;
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use tracing::Level;
use tracing::debug;

/// Minimum number of bytes from the end of a task output file to read to find its last lines.
const MIN_TAIL_BYTES: u64 = 8 * 1024;
/// Bytes to read per line of output we want to show.
const TAIL_BYTES_PER_LINE: u64 = 1024;
/// Maximum number of bytes from the end of a task output file to read.
const MAX_TAIL_BYTES: u64 = 1024 * 1024;

/// Lines of output to show for each running task when the output isn't a terminal.
const DEFAULT_TASK_LINES: usize = 10;

/// How often to redraw the output while watching a run.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// How often to check whether we've been interrupted while watching a run.
const STOP_CHECK_INTERVAL: Duration = Duration::from_millis(50);

/// Run `up logs`.
pub(crate) fn run(opts: LogsOptions, temp_dir: &Utf8Path) -> Result<()> {
    let mut run = run_state::current_run(temp_dir)?;
    debug!("Showing run {run:?}");

    if !opts.tasks.is_empty() {
        return view_task_logs(&run, &opts.tasks);
    }

    let term = Term::stdout();
    if !opts.once && run.live && term.is_term() {
        watch(&mut run, opts.all, &term)?;
    }
    print_once(&run, opts.all, &term)
}

/// Print the current state of the run.
fn print_once(run: &Run, all: bool, term: &Term) -> Result<()> {
    let (height, width) = if term.is_term() {
        let (height, width) = term.size();
        // Leave a line for the shell prompt.
        (
            Some(usize::from(height).saturating_sub(1)),
            usize::from(width),
        )
    } else {
        (None, usize::MAX)
    };
    for line in render(run, all, height, width)? {
        println!("{line}");
    }
    Ok(())
}

/**
Keep redrawing the state of the run in the terminal's alternate screen (like `less` or `top` do)
until the run finishes or we're interrupted.

Using the alternate screen means a frame that's too tall can't scroll the terminal and leave stale
frames in the scrollback.
*/
fn watch(run: &mut Run, all: bool, term: &Term) -> Result<()> {
    // Set by Ctrl-C etc., so we can restore the terminal before exiting.
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register(signal, Arc::clone(&stop))?;
    }

    // Switch to the alternate screen and hide the cursor.
    print!("\x1b[?1049h\x1b[?25l");
    let result = watch_loop(run, all, term, &stop);
    // Show the cursor and switch back to the main screen.
    print!("\x1b[?25h\x1b[?1049l");
    std::io::stdout().flush()?;
    result
}

/// Redraw the run every [`WATCH_INTERVAL`] until it finishes or `stop` is set.
fn watch_loop(run: &mut Run, all: bool, term: &Term, stop: &AtomicBool) -> Result<()> {
    loop {
        let (height, width) = term.size();
        let lines = render(run, all, Some(usize::from(height)), usize::from(width))?;
        // Move to the top left, clear each line as we draw it, then clear anything below.
        // No newline after the last line, so a full-height frame doesn't scroll the screen.
        let mut buffer = String::from("\x1b[H");
        buffer.push_str(&lines.iter().map(|line| format!("{line}\x1b[K")).join("\n"));
        buffer.push_str("\x1b[J");
        print!("{buffer}");
        std::io::stdout().flush()?;

        if !run.live {
            return Ok(());
        }
        let start = Instant::now();
        while start.elapsed() < WATCH_INTERVAL {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            thread::sleep(STOP_CHECK_INTERVAL);
        }
        run.refresh();
    }
}

/**
Render the run as lines of output.

Shows the latest output of each running task, splitting the available `height` between them (or
showing [`DEFAULT_TASK_LINES`] per task if `height` is `None`). If `all` is set, shows a table of all
tasks instead. Lines are truncated to `width` columns.
*/
fn render(run: &Run, all: bool, height: Option<usize>, width: usize) -> Result<Vec<String>> {
    let mut tasks = run.tasks()?;
    // Most interesting first: longest-running running tasks, then failures, then the rest.
    tasks.sort_by_key(|task| {
        let order = match &task.state {
            TaskState::Running => 0,
            TaskState::Finished(s) if s == "failed" => 1,
            TaskState::Aborted => 2,
            TaskState::Queued => 3,
            TaskState::Finished(_) => 4,
        };
        (order, Reverse(task.elapsed))
    });

    let header = format!(
        "Run {name} ({live}) {description}",
        name = run.name(),
        live = if run.live { "running" } else { "finished" },
        description = run.description(),
    );
    let mut lines = vec![style(truncate(&header, width)).bold().to_string()];
    let footer = render_footer(&tasks, width);
    let body_height = height.map(|h| h.saturating_sub(lines.len() + footer.len()));

    if all {
        lines.extend(render_table(&tasks, body_height, width));
    } else {
        lines.extend(render_running(&tasks, body_height, width));
    }
    lines.extend(footer);
    Ok(lines)
}

/// Render the latest output of each running task, sharing `height` lines between them.
fn render_running(tasks: &[RunTask], height: Option<usize>, width: usize) -> Vec<String> {
    let running = tasks
        .iter()
        .filter(|t| t.state == TaskState::Running)
        .collect_vec();
    if running.is_empty() {
        return vec!["No tasks running.".to_owned()];
    }

    let mut lines = Vec::new();
    for (index, task) in running.iter().enumerate() {
        // Share the remaining space between the remaining tasks, so space not needed by a task
        // with little output goes to the tasks after it.
        let task_height = match height {
            None => DEFAULT_TASK_LINES + 1,
            // Round up so the longest-running tasks (at the top) get any spare lines.
            Some(height) => height
                .saturating_sub(lines.len())
                .div_ceil(running.len() - index),
        };
        if task_height == 0 {
            if let Some(last) = lines.last_mut() {
                *last = format!("...and {} more running.", running.len() - index);
            }
            break;
        }

        let elapsed = task.elapsed.unwrap_or_default().as_secs();
        let title = format!("── {name} ({elapsed}s) ", name = task.name);
        let title = if width == usize::MAX {
            title
        } else {
            let fill = width.saturating_sub(console::measure_text_width(&title));
            title + &"─".repeat(fill)
        };
        lines.push(style(truncate(&title, width)).cyan().bold().to_string());

        let output_lines = match &task.output_file {
            Some(path) => tail_lines(path, task_height - 1).unwrap_or_default(),
            None => vec!["(no command output)".to_owned()],
        };
        for line in output_lines {
            lines.push(truncate(&format!("  {line}"), width));
        }
    }
    lines
}

/// Render a table with a row per task, showing at most `height` rows.
fn render_table(tasks: &[RunTask], height: Option<usize>, width: usize) -> Vec<String> {
    let max_rows = height.unwrap_or(usize::MAX);
    // Leave a row for the "...and N more" message.
    let shown_rows = if tasks.len() > max_rows {
        max_rows.saturating_sub(1)
    } else {
        tasks.len()
    };

    let name_width = tasks.iter().map(|t| t.name.len()).max().unwrap_or(0);
    let mut lines = Vec::new();
    for task in tasks.iter().take(shown_rows) {
        let (state, color) = match &task.state {
            TaskState::Running => ("running".to_owned(), console::Color::Cyan),
            TaskState::Queued => ("queued".to_owned(), console::Color::White),
            TaskState::Aborted => ("aborted".to_owned(), console::Color::Red),
            TaskState::Finished(s) if s == "failed" => (s.clone(), console::Color::Red),
            TaskState::Finished(s) if s == "passed" => (s.clone(), console::Color::Green),
            TaskState::Finished(s) => (s.clone(), console::Color::Yellow),
        };
        let elapsed = task
            .elapsed
            .map_or_else(String::new, |d| format!("{}s", d.as_secs()));
        let last_line = task
            .output_file
            .as_deref()
            .and_then(|path| tail_lines(path, 1).ok())
            .and_then(|lines| lines.into_iter().next())
            .unwrap_or_default();
        let line = format!(
            "{state:<10} {elapsed:>6}  {name:<name_width$}  {last_line}",
            name = task.name,
        );
        // Truncate before styling, as escape codes count as characters.
        lines.push(style(truncate(&line, width)).fg(color).to_string());
    }
    if shown_rows < tasks.len() {
        lines.push(format!(
            "...and {} more not shown above.",
            tasks.len() - shown_rows
        ));
    }
    lines
}

/// Render the failed tasks (if any) and a summary of task counts.
fn render_footer(tasks: &[RunTask], width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let failed = tasks
        .iter()
        .filter(|t| matches!(&t.state, TaskState::Finished(s) if s == "failed"))
        .map(|t| &t.name)
        .join(", ");
    if !failed.is_empty() {
        lines.push(
            style(truncate(&format!("Failed: {failed}"), width))
                .red()
                .to_string(),
        );
    }

    let counts = tasks
        .iter()
        .map(|t| match &t.state {
            TaskState::Running => "running",
            TaskState::Queued => "queued",
            TaskState::Aborted => "aborted",
            TaskState::Finished(s) => s.as_str(),
        })
        .counts();
    let summary = [
        "running", "queued", "failed", "aborted", "passed", "skipped",
    ]
    .iter()
    .filter_map(|state| counts.get(state).map(|count| format!("{count} {state}")))
    .join(", ");
    lines.push(truncate(&summary, width));
    lines
}

/**
Replace tabs with spaces and remove control characters (e.g. backspaces, or the escape character of
escape sequences that weren't stripped), as they would make the line's width on screen differ from
what we calculate.
*/
fn sanitize(line: &str) -> String {
    line.replace('\t', "    ")
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// Truncate a line to fit in `width` columns.
fn truncate(line: &str, width: usize) -> String {
    console::truncate_str(line, width, "…").into_owned()
}

/**
Last `count` non-empty lines of a file, without escape codes.

For lines containing carriage returns (e.g. progress bars), only the text after the last carriage
return is shown, as that is what a terminal would show.
*/
fn tail_lines(path: &Utf8Path, count: usize) -> Result<Vec<String>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let tail_bytes =
        (TAIL_BYTES_PER_LINE * u64::try_from(count)?).clamp(MIN_TAIL_BYTES, MAX_TAIL_BYTES);
    let offset = len.saturating_sub(tail_bytes);
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);

    let mut lines = text
        .split('\n')
        // The first line is probably partial if we didn't read from the start.
        .skip(usize::from(offset > 0))
        .filter_map(|line| {
            let line = line
                .rsplit('\r')
                .find(|segment| !segment.trim().is_empty())?;
            Some(sanitize(&console::strip_ansi_codes(line)))
        })
        .collect_vec();
    lines.drain(..lines.len().saturating_sub(count));
    Ok(lines)
}

/// Open the logs for the specified tasks in a pager (if one task), or tmux (if multiple).
fn view_task_logs(run: &Run, task_names: &[String]) -> Result<()> {
    let tasks = run.tasks()?;
    let mut selected = Vec::new();
    for task_name in task_names {
        let task = tasks.iter().find(|t| &t.name == task_name).ok_or_else(|| {
            eyre!(
                "Task '{task_name}' not found in run {run_name}. Tasks: {tasks}",
                run_name = run.name(),
                tasks = tasks.iter().map(|t| &t.name).join(", ")
            )
        })?;
        let output_file = task_output_file(run, task)?;
        selected.push((task, output_file));
    }

    match selected.as_slice() {
        [] => bail!("No tasks provided."),
        [(task, output_file)] => {
            cmd_log(Level::DEBUG, "less", less_args(task, output_file)).run_with_inherit()?;
        }
        _ => view_in_tmux(&selected)?,
    }
    Ok(())
}

/// Get a task's output file, or explain why it doesn't have one.
fn task_output_file(run: &Run, task: &RunTask) -> Result<Utf8PathBuf> {
    if let Some(output_file) = &task.output_file {
        return Ok(output_file.clone());
    }
    let name = &task.name;
    if task.state == TaskState::Queued {
        bail!("Task '{name}' hasn't started yet.");
    }
    let up_log = files::log_dir()?.join(format!("up_{}.log", run.name()));
    bail!(
        "Task '{name}' has no command output. Tasks that only use built-in libraries (e.g. link, \
         defaults), and tasks run with `--console`, only log to the up log file: {up_log}"
    );
}

/// Arguments to pass to less to view a task's output, following it if the task is still running.
fn less_args<'a>(task: &RunTask, output_file: &'a Utf8Path) -> [&'a str; 6] {
    // +F follows the file (Ctrl-C to stop following and scroll, F to resume), +G goes to the end.
    let position = if task.state == TaskState::Running {
        "+F"
    } else {
        "+G"
    };
    [
        // Show colours.
        "-R",
        // Override `--quit-if-one-screen` and `--quit-at-eof` if set in the user's `$LESS`, as
        // short logs would otherwise exit immediately (closing the tmux pane).
        "-+F",
        "-+e",
        "-+E",
        position,
        output_file.as_str(),
    ]
}

/// Show each task's output in a pane in a new tmux session.
fn view_in_tmux(tasks: &[(&RunTask, Utf8PathBuf)]) -> Result<()> {
    let session = format!("up_logs_{}", std::process::id());
    let mut previous_pane: Option<String> = None;

    for (task, output_file) in tasks {
        let shell_command = std::iter::once("less")
            .chain(less_args(task, output_file))
            .map(|arg| shell_escape::escape(arg.into()))
            .join(" ");

        // Print the pane ID so we can target panes regardless of the user's pane-base-index.
        let output = match &previous_pane {
            None => cmd_debug!(
                "tmux",
                "new-session",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-s",
                &session,
                shell_command,
            ),
            Some(previous_pane) => cmd_debug!(
                "tmux",
                "split-window",
                "-d",
                "-P",
                "-F",
                "#{pane_id}",
                "-t",
                previous_pane,
                shell_command,
            ),
        }
        .stdout_capture()
        .run_with(Expression::clone)?;
        let pane = String::from_utf8(output.stdout)?.trim().to_owned();

        // Re-tile every time to avoid "no space for new pane" errors.
        cmd_debug!("tmux", "select-layout", "-t", &pane, "tiled").run_with_inherit()?;
        cmd_debug!("tmux", "select-pane", "-t", &pane, "-T", &task.name).run_with_inherit()?;
        previous_pane = Some(pane);
    }

    cmd_debug!(
        "tmux",
        "set-option",
        "-t",
        &session,
        "pane-border-status",
        "top"
    )
    .run_with_inherit()?;

    // Can't attach to a session from inside tmux, so switch to it instead.
    let attach = if std::env::var_os("TMUX").is_some() {
        "switch-client"
    } else {
        "attach-session"
    };
    cmd_debug!("tmux", attach, "-t", &session).run_with_inherit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre::ensure;

    #[test]
    fn test_tail_lines() -> Result<()> {
        let path = Utf8PathBuf::try_from(std::env::temp_dir())?
            .join(format!("up_logs_last_line_test_{}", std::process::id()));
        std::fs::write(
            &path,
            "first\n\x1b[32mDownloading\x1b[0m 10%\rDownloading 50%\r\n\n",
        )?;
        let lines = tail_lines(&path, 1)?;
        ensure!(lines == ["Downloading 50%"], "{lines:?}");
        let lines = tail_lines(&path, 5)?;
        std::fs::remove_file(&path)?;
        ensure!(lines == ["first", "Downloading 50%"], "{lines:?}");
        Ok(())
    }

    #[test]
    fn test_sanitize() -> Result<()> {
        ensure!(sanitize("a\tb\x08c\x1b]0;title\x07d  ") == "a    bc]0;titled");
        Ok(())
    }

    #[test]
    fn test_truncate() -> Result<()> {
        ensure!(truncate("abcdef", 4) == "abc…");
        ensure!(truncate("abc", usize::MAX) == "abc");
        Ok(())
    }
}

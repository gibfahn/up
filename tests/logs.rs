use assert_cmd::cargo::cargo_bin;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use color_eyre::Result;
use color_eyre::eyre::ensure;
use color_eyre::eyre::eyre;
use std::fs;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use testutils::AssertCmdExt;
use testutils::ensure_utils;

/// Check `up logs` shows the state of a running `up run`, and of a finished one.
#[test]
fn test_up_logs() -> Result<()> {
    let temp_dir = testutils::temp_dir("up", testutils::function_path!()).unwrap();
    testutils::copy_all(
        &testutils::fixtures_subdir(testutils::function_path!())?,
        &temp_dir,
    )
    .unwrap();

    let mut up_run = std::process::Command::new(cargo_bin("up"))
        .env("TMPDIR", temp_dir.join("up_temp_dir"))
        .args([
            "--up-dir",
            temp_dir.join("up").as_str(),
            "--config",
            temp_dir.join("up_config_dir/up.yaml").as_str(),
            "run",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    // Wait for the slow task to have written its output and be waiting.
    let start = Instant::now();
    let live_output = loop {
        // Fails until `up run` has created the run directory.
        let mut cmd = testutils::crate_binary_cmd("up", &temp_dir)?;
        let output = String::from_utf8(cmd.args(["logs", "--all"]).output()?.stdout)?;
        if output.contains("slow-stderr") && output.contains("fast-done") {
            break output;
        }
        ensure!(
            start.elapsed() < Duration::from_secs(20),
            "Timed out waiting for tasks to run, last output:\n{output}"
        );
        thread::sleep(Duration::from_millis(100));
    };
    eprintln!("Live --all output:\n{live_output}");
    ensure_utils::contains_all(&live_output, &["(running)", "pid ", "1 running, 1 passed"])?;
    let running_line = find_line(&live_output, "slow")?;
    ensure!(
        running_line.starts_with("running") && running_line.ends_with("slow-stderr"),
        "Unexpected line: {running_line}"
    );
    // Running tasks are listed first.
    ensure!(live_output.find("slow") < live_output.find("fast"));

    // Default view shows the output of running tasks, and not finished tasks.
    let live_output = up_logs(&temp_dir, &[])?;
    eprintln!("Live output:\n{live_output}");
    ensure_utils::contains_all(
        &live_output,
        &[
            "── slow (",
            "  slow-stdout\n  slow-stderr\n",
            "1 running, 1 passed",
        ],
    )?;
    ensure!(!live_output.contains("fast"), "{live_output}");

    let slow_task_dir = run_dir(&temp_dir)?.join("slow");
    fs::write(slow_task_dir.join("release"), "")?;
    ensure!(up_run.wait()?.success());

    let finished_output = up_logs(&temp_dir, &[])?;
    eprintln!("Finished output:\n{finished_output}");
    ensure_utils::contains_all(
        &finished_output,
        &["(finished)", "No tasks running.", "2 passed"],
    )?;

    let finished_output = up_logs(&temp_dir, &["--all"])?;
    eprintln!("Finished --all output:\n{finished_output}");
    ensure_utils::contains_all(&finished_output, &["(finished)", "2 passed"])?;
    let finished_line = find_line(&finished_output, "slow")?;
    ensure!(
        finished_line.starts_with("passed") && finished_line.ends_with("slow-done"),
        "Unexpected line: {finished_line}"
    );

    // Both stdout and stderr were kept.
    ensure_utils::file(
        &slow_task_dir.join("task_stdout_stderr.txt"),
        "slow-stdout\nslow-stderr\nslow-done\n",
    )?;

    // Asking for logs of an unknown task lists the available tasks.
    let mut cmd = testutils::crate_binary_cmd("up", &temp_dir)?;
    cmd.args(["logs", "nonexistent"]);
    let output = cmd.assert().eprint_stdout_stderr().try_failure()?;
    ensure_utils::contains(
        &String::from_utf8_lossy(&output.get_output().stderr),
        "Task 'nonexistent' not found",
    )?;

    Ok(())
}

/// Run `up logs` with `args` and return its stdout.
fn up_logs(temp_dir: &Utf8Path, args: &[&str]) -> Result<String> {
    let mut cmd = testutils::crate_binary_cmd("up", temp_dir)?;
    cmd.arg("logs").args(args);
    let output = cmd.assert().eprint_stdout_stderr().try_success()?;
    Ok(String::from_utf8(output.get_output().stdout.clone())?)
}

/// Find the line in the `up logs --all` table for a task.
fn find_line<'a>(output: &'a str, task: &str) -> Result<&'a str> {
    output
        .lines()
        .find(|line| line.split_whitespace().nth(2) == Some(task))
        .ok_or_else(|| eyre!("No line for task {task} in:\n{output}"))
}

/// The single run directory for this test.
fn run_dir(temp_dir: &Utf8Path) -> Result<Utf8PathBuf> {
    let entry = temp_dir
        .join("up/runs")
        .read_dir_utf8()?
        .next()
        .ok_or_else(|| eyre!("No run dir found."))??;
    Ok(entry.into_path())
}

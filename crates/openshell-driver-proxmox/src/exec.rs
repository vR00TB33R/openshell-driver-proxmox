//! Running host programs (`pct`, `qm`, `skopeo`, `systemctl`, ...).
//!
//! Every external command goes through [`Runner`], always as an argument
//! vector and never through a shell. Arguments never carry secrets, so they
//! may appear in errors and logs.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

/// Longest any single command may run before it is killed.
const DEFAULT_TIMEOUT: Duration = Duration::from_mins(10);
/// How much of stderr an error keeps.
const STDERR_TAIL: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExecError {
    #[error("cannot run {program}: {reason}")]
    Spawn { program: String, reason: String },
    #[error("`{command}` failed ({status}): {stderr}")]
    Failed {
        command: String,
        status: String,
        stderr: String,
    },
    #[error("`{command}` timed out")]
    Timeout { command: String },
}

#[async_trait]
pub trait Runner: Send + Sync + 'static {
    /// Run `program` with `args`, returning stdout on success.
    async fn run(&self, program: &str, args: Vec<String>) -> Result<String, ExecError>;
}

/// Runs real processes.
pub struct SystemRunner {
    timeout: Duration,
}

impl Default for SystemRunner {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

#[async_trait]
impl Runner for SystemRunner {
    async fn run(&self, program: &str, args: Vec<String>) -> Result<String, ExecError> {
        let command_line = render(program, &args);
        tracing::debug!(command = %command_line, "running host command");
        let child = tokio::process::Command::new(program)
            .args(&args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(self.timeout, child)
            .await
            .map_err(|_| ExecError::Timeout {
                command: command_line.clone(),
            })?
            .map_err(|error| ExecError::Spawn {
                program: program.to_string(),
                reason: error.to_string(),
            })?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let start = stderr.len().saturating_sub(STDERR_TAIL);
        let start = (start..stderr.len())
            .find(|&index| stderr.is_char_boundary(index))
            .unwrap_or(stderr.len());
        Err(ExecError::Failed {
            command: command_line,
            status: output.status.to_string(),
            stderr: stderr[start..].trim().to_string(),
        })
    }
}

/// `program arg1 arg2` for messages.
pub fn render(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build an argument vector from string-like values.
#[macro_export]
macro_rules! argv {
    ($($arg:expr),* $(,)?) => {
        vec![$(::std::string::ToString::to_string(&$arg)),*]
    };
}

/// Test double: records every command and replays scripted results.
#[derive(Default)]
pub struct FakeRunner {
    calls: Mutex<Vec<String>>,
    replies: Mutex<VecDeque<Result<String, ExecError>>>,
}

impl FakeRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue the result of the next command; unscripted commands succeed
    /// with empty output.
    pub fn reply(&self, result: Result<String, ExecError>) {
        self.replies.lock().expect("fake runner").push_back(result);
    }

    /// Every command run so far, rendered as `program args...`.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("fake runner").clone()
    }
}

#[async_trait]
impl Runner for FakeRunner {
    async fn run(&self, program: &str, args: Vec<String>) -> Result<String, ExecError> {
        self.calls
            .lock()
            .expect("fake runner")
            .push(render(program, &args));
        self.replies
            .lock()
            .expect("fake runner")
            .pop_front()
            .unwrap_or_else(|| Ok(String::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[tokio::test]
    async fn system_runner_returns_stdout() {
        let out = SystemRunner::default()
            .run("printf", args(&["%s-%s", "a", "b"]))
            .await
            .unwrap();
        assert_eq!(out, "a-b");
    }

    #[tokio::test]
    async fn system_runner_reports_failures_with_stderr() {
        let error = SystemRunner::default()
            .run("sh", args(&["-c", "echo nope >&2; exit 3"]))
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("exit status: 3"), "{message}");
        assert!(message.contains("nope"), "{message}");
    }

    #[tokio::test]
    async fn system_runner_reports_missing_programs() {
        let error = SystemRunner::default()
            .run("/nonexistent/program", Vec::new())
            .await
            .unwrap_err();
        assert!(matches!(error, ExecError::Spawn { .. }));
    }

    #[tokio::test]
    async fn system_runner_times_out() {
        let runner = SystemRunner {
            timeout: Duration::from_millis(100),
        };
        let error = runner.run("sleep", args(&["5"])).await.unwrap_err();
        assert!(matches!(error, ExecError::Timeout { .. }));
    }

    #[tokio::test]
    async fn fake_runner_records_and_replays() {
        let fake = FakeRunner::new();
        fake.reply(Ok("first".into()));
        assert_eq!(
            fake.run("pct", args(&["start", "9000"])).await.unwrap(),
            "first"
        );
        assert_eq!(fake.run("qm", args(&["list"])).await.unwrap(), "");
        assert_eq!(fake.calls(), ["pct start 9000", "qm list"]);
    }
}

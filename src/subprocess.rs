//! Runs one child process under a deadline, with bounded output.
//!
//! The child starts as the leader of its own process group. When it misses the
//! deadline, or the caller stops waiting, the whole group is killed and the
//! direct child is reaped, so the descendants of a shell command do not outlive
//! it. Each output stream keeps only its last `max_output_bytes`, so a chatty
//! command cannot exhaust memory.
//!
//! Arguments are passed as an argument vector. Nothing is interpreted by a shell
//! unless the caller starts a shell itself.

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// How long one command may run and how much of its output is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLimits {
    /// Deadline for the process to exit and for its output to close.
    pub deadline: Duration,
    /// Bytes kept per stream. A longer stream keeps only its last bytes.
    pub max_output_bytes: usize,
}

/// Captured result of a command that finished before its deadline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit code, or `None` when a signal ended the process.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// True when a stream was longer than the limit, so only its tail is kept.
    pub truncated: bool,
}

/// Why a command did not produce a [`CommandOutput`].
#[derive(Debug, thiserror::Error)]
pub enum SubprocessError {
    #[error("could not start `{program}`: {source}")]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("`{program}` did not finish within {deadline:?}; its process group was killed")]
    TimedOut { program: String, deadline: Duration },
    #[error("reading the result of `{program}` failed: {source}")]
    Io {
        program: String,
        #[source]
        source: std::io::Error,
    },
}

/// Runs `program` with `args`, without a shell, and waits at most `limits.deadline`.
///
/// On timeout the process group is killed and the direct child is reaped before
/// the error is returned. Dropping the returned future also kills the group.
pub async fn run_bounded(
    program: &str,
    args: &[&str],
    limits: RunLimits,
) -> Result<CommandOutput, SubprocessError> {
    run_bounded_in(program, args, None, limits).await
}

/// Like [`run_bounded`], but starts the command in `dir` when one is given.
pub async fn run_bounded_in(
    program: &str,
    args: &[&str],
    dir: Option<&std::path::Path>,
    limits: RunLimits,
) -> Result<CommandOutput, SubprocessError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().map_err(|source| SubprocessError::Spawn {
        program: program.to_string(),
        source,
    })?;
    let mut group = GroupGuard::new(child.id());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let max = limits.max_output_bytes;

    let finished = tokio::time::timeout(limits.deadline, async {
        tokio::join!(
            child.wait(),
            collect_tail(stdout, max),
            collect_tail(stderr, max)
        )
    })
    .await;

    match finished {
        Ok((status, stdout, stderr)) => {
            group.disarm();
            let status = status.map_err(|source| io_error(program, source))?;
            let (stdout, stdout_cut) = stdout.map_err(|source| io_error(program, source))?;
            let (stderr, stderr_cut) = stderr.map_err(|source| io_error(program, source))?;
            Ok(CommandOutput {
                exit_code: status.code(),
                stdout,
                stderr,
                truncated: stdout_cut || stderr_cut,
            })
        }
        Err(_elapsed) => {
            group.kill_now();
            // Best effort: the group kill already signalled the child, and the
            // timeout is the error reported. Waiting reaps the direct child.
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(SubprocessError::TimedOut {
                program: program.to_string(),
                deadline: limits.deadline,
            })
        }
    }
}

fn io_error(program: &str, source: std::io::Error) -> SubprocessError {
    SubprocessError::Io {
        program: program.to_string(),
        source,
    }
}

/// Kills the child's process group when dropped unless disarmed. A cancelled
/// caller therefore leaves no descendants behind.
struct GroupGuard {
    pid: Option<u32>,
    armed: bool,
}

impl GroupGuard {
    fn new(pid: Option<u32>) -> Self {
        Self { pid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn kill_now(&mut self) {
        if let Some(pid) = self.pid {
            kill_process_group(pid);
        }
        self.armed = false;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Some(pid) = self.pid {
                kill_process_group(pid);
            }
        }
    }
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    // The child was started as its own group leader, so its group id is its pid.
    // SAFETY: `killpg` only sends a signal and reads no memory from this process.
    // ESRCH, which means the group has already ended, is expected and ignored.
    let _ = unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {
    // Without process groups only the direct child is killed, through `kill_on_drop`.
}

/// Reads a stream to its end and keeps its last `max_bytes` bytes. Returns the
/// kept text and whether earlier bytes were dropped.
async fn collect_tail<R>(reader: Option<R>, max_bytes: usize) -> std::io::Result<(String, bool)>
where
    R: AsyncRead + Unpin,
{
    let Some(mut reader) = reader else {
        return Ok((String::new(), false));
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut cut = false;
    let mut chunk = [0_u8; 8192];
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        kept.extend_from_slice(&chunk[..read]);
        if kept.len() > max_bytes {
            let excess = kept.len() - max_bytes;
            kept.drain(..excess);
            cut = true;
        }
    }
    // After a cut the kept bytes may begin inside a character: skip its continuation bytes.
    let start = if cut {
        kept.iter().take_while(|&&byte| byte & 0xC0 == 0x80).count()
    } else {
        0
    };
    Ok((String::from_utf8_lossy(&kept[start..]).into_owned(), cut))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn limits(deadline_ms: u64, max_output_bytes: usize) -> RunLimits {
        RunLimits {
            deadline: Duration::from_millis(deadline_ms),
            max_output_bytes,
        }
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("subprocess-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn process_is_alive(pid: i32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let state = stat
            .rsplit(')')
            .next()
            .and_then(|rest| rest.split_whitespace().next());
        state.is_some_and(|state| state != "Z" && state != "X")
    }

    async fn wait_until_gone(pid: i32) -> bool {
        for _ in 0..50 {
            if !process_is_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    #[tokio::test]
    async fn test_run_bounded_returns_stdout_and_exit_code() {
        let output = run_bounded("sh", &["-c", "printf hi; exit 3"], limits(5_000, 1024))
            .await
            .expect("command runs");
        assert_eq!(output.stdout, "hi");
        assert_eq!(output.exit_code, Some(3));
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn test_run_bounded_passes_arguments_literally_without_a_shell() {
        let dir = scratch_dir("literal");
        let marker = dir.join("created");
        let payload = format!("$(touch {})", marker.display());
        let output = run_bounded("printf", &["%s", payload.as_str()], limits(5_000, 1024))
            .await
            .expect("command runs");
        assert_eq!(output.stdout, payload);
        assert!(!marker.exists(), "argument must not run as shell syntax");
    }

    #[tokio::test]
    async fn test_run_bounded_keeps_only_the_tail_of_long_output() {
        let script = "head -c 20000 /dev/zero | tr '\\0' x; printf END";
        let output = run_bounded("sh", &["-c", script], limits(5_000, 100))
            .await
            .expect("command runs");
        assert!(output.truncated);
        assert!(
            output.stdout.len() <= 100,
            "kept {} bytes",
            output.stdout.len()
        );
        assert!(output.stdout.ends_with("END"));
    }

    #[tokio::test]
    async fn test_run_bounded_keeps_multibyte_tail_valid_utf8() {
        let script = format!("printf '%s' '{}'", "я".repeat(1000));
        let output = run_bounded("sh", &["-c", script.as_str()], limits(5_000, 101))
            .await
            .expect("command runs");
        assert!(output.truncated);
        assert!(output.stdout.len() <= 101);
        assert!(output.stdout.chars().all(|ch| ch == 'я'));
        assert!(!output.stdout.contains('\u{FFFD}'));
    }

    #[tokio::test]
    async fn test_run_bounded_kills_timed_out_command_and_its_descendants() {
        let dir = scratch_dir("timeout");
        let pid_file = dir.join("grandchild.pid");
        let script = format!("sleep 60 & echo $! > '{}'; wait", pid_file.display());
        let result = run_bounded("sh", &["-c", script.as_str()], limits(2_000, 1024)).await;
        assert!(
            matches!(result, Err(SubprocessError::TimedOut { .. })),
            "expected a timeout, got {result:?}"
        );
        let grandchild: i32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid was written")
            .trim()
            .parse()
            .expect("pid is a number");
        assert!(
            wait_until_gone(grandchild).await,
            "grandchild {grandchild} is still running after the timeout"
        );
    }

    #[tokio::test]
    async fn test_run_bounded_in_runs_in_given_directory() {
        let dir = scratch_dir("cwd");
        let output = run_bounded_in("pwd", &[], Some(dir.as_path()), limits(5_000, 1024))
            .await
            .expect("command runs");
        let reported = std::fs::canonicalize(output.stdout.trim()).expect("pwd prints a path");
        assert_eq!(reported, std::fs::canonicalize(&dir).expect("dir exists"));
    }

    #[tokio::test]
    async fn test_run_bounded_reports_missing_program_as_spawn_error() {
        let result = run_bounded(
            "definitely-not-a-real-program-xyz",
            &[],
            limits(5_000, 1024),
        )
        .await;
        assert!(matches!(result, Err(SubprocessError::Spawn { .. })));
    }
}

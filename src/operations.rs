//! Authorization and supervised local commands for privileged bots and n8n monitors.

use anyhow::{bail, ensure, Context, Result};
use fs2::FileExt;
use serde::Deserialize;
use std::collections::HashSet;
use std::env;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct AllowedUsers(HashSet<u64>);

impl AllowedUsers {
    pub fn load(configured: &[i64], key: &str) -> Result<Self> {
        let value = match env::var(key) {
            Ok(raw) => Some(raw),
            Err(env::VarError::NotPresent) => None,
            Err(_) => bail!("{key} must contain a comma-separated list of numeric user IDs"),
        };
        Self::parse(configured, key, value.as_deref())
    }

    pub fn parse(configured: &[i64], key: &str, extra: Option<&str>) -> Result<Self> {
        let mut users = HashSet::new();
        for (index, &id) in configured.iter().enumerate() {
            ensure!(
                id > 0,
                "bot.allowed_users[{index}] must be a positive Telegram user ID"
            );
            users.insert(id as u64);
        }
        if let Some(raw) = extra {
            for (index, item) in raw.split(',').enumerate() {
                let item = item.trim();
                let id = item
                    .parse::<i64>()
                    .ok()
                    .filter(|n| *n > 0 && item.bytes().all(|c| c.is_ascii_digit()))
                    .with_context(|| {
                        format!(
                            "{key} entry {} must be a positive decimal Telegram user ID",
                            index + 1
                        )
                    })?;
                users.insert(id as u64);
            }
        }
        ensure!(
            !users.is_empty(),
            "No privileged users configured. Set {key} to one or more Telegram user IDs"
        );
        Ok(Self(users))
    }

    pub fn allows(&self, user: Option<u64>) -> bool {
        user.is_some_and(|id| self.0.contains(&id))
    }
}

/// A shell string is a trusted, complete operator template. Telegram input
/// never becomes part of a command. New configurations can use explicit argv.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum CommandSpec {
    Shell(String),
    Exec {
        program: PathBuf,
        #[serde(default)]
        args: Vec<String>,
    },
}

impl CommandSpec {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Shell(script) => ensure!(!script.trim().is_empty(), "Empty command template"),
            Self::Exec { program, .. } => ensure!(
                program.is_absolute(),
                "Command program must be an absolute path"
            ),
        }
        Ok(())
    }
}

pub fn deadline(seconds: f64) -> Result<Duration> {
    let duration = Duration::try_from_secs_f64(seconds).context("Invalid command timeout")?;
    ensure!(
        !duration.is_zero() && duration <= Duration::from_secs(3600),
        "Timeout must be positive and at most one hour"
    );
    Ok(duration)
}

pub enum Action<'a> {
    Status,
    Logs(&'a str),
    Restart {
        service: &'a str,
        callback: &'a str,
    },
    Backup {
        service: &'a str,
        callback: &'a str,
        cwd: &'a Path,
    },
}

#[derive(Debug)]
pub struct CommandResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandResult {
    pub fn detail(&self) -> String {
        if !self.stdout.trim().is_empty() {
            self.stdout.trim().to_owned()
        } else if !self.stderr.trim().is_empty() {
            self.stderr.trim().to_owned()
        } else {
            format!("empty (exit {})", self.code)
        }
    }
}

const CAPTURE_BYTES: usize = 64 * 1024;

#[cfg(unix)]
fn state_directory() -> Result<PathBuf> {
    let path = env::var_os("OPS_STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".local/state/telegram-reader/ops"))
        })
        .context("Set OPS_STATE_DIR to a private, persistent directory")?;
    ensure!(path.is_absolute(), "OPS_STATE_DIR must be absolute");
    Ok(path)
}

/// Close alone can leave a flock held by a descriptor inherited between
/// fork and exec. Release it explicitly once command cleanup has completed.
#[cfg(unix)]
struct ServiceLock(File);

#[cfg(unix)]
impl Drop for ServiceLock {
    fn drop(&mut self) {
        if let Err(error) = FileExt::unlock(&self.0) {
            tracing::warn!(%error, "Cannot release service lock");
        }
    }
}

/// A receipt deduplicates one Telegram callback. A pending link also blocks
/// other operations for this service after a crash or a lost confirmation.
#[cfg(unix)]
struct Operation {
    _lock: ServiceLock,
    directory: File,
    pending: PathBuf,
    receipt: File,
}

#[cfg(unix)]
impl Operation {
    fn reserve(root: &Path, service: &str, callback: &str, kind: &str) -> Result<Self> {
        use std::{
            fs,
            io::Write,
            os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        };
        use uuid::Uuid;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .context("Cannot create OPS_STATE_DIR")?;
        let directory = File::open(root)?;
        let name = Uuid::new_v5(&Uuid::NAMESPACE_OID, service.as_bytes());
        let id = Uuid::new_v5(&name, callback.as_bytes());
        let lock = OpenOptions::new()
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(format!("{name}.lock")))
            .context("Cannot open operation lock in OPS_STATE_DIR")?;
        ensure!(lock.metadata()?.is_file(), "Invalid operation lock file");
        lock.try_lock_exclusive()
            .with_context(|| format!("Operation already in progress for {service}"))?;
        let lock = ServiceLock(lock);
        let pending = root.join(format!("{name}.pending"));
        ensure!(!pending.try_exists()?,
            "Previous outcome unknown for {service}. Reconcile {name}.pending in OPS_STATE_DIR before retrying");
        let path = root.join(format!("{id}.receipt"));
        let mut receipt = OpenOptions::new()
            .mode(0o600)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    anyhow::anyhow!("Duplicate callback. Inspect {id}.receipt in OPS_STATE_DIR")
                }
                _ => anyhow::Error::from(error)
                    .context("Cannot create operation receipt in OPS_STATE_DIR"),
            })?;
        writeln!(receipt, "{kind} {service:?} {id}")?;
        receipt.sync_all()?;
        fs::hard_link(&path, &pending)
            .context("Cannot persist pending operation in OPS_STATE_DIR")?;
        directory.sync_all()?;
        Ok(Self {
            _lock: lock,
            directory,
            pending,
            receipt,
        })
    }

    fn finish(mut self, status: &str) -> Result<()> {
        use std::io::Write;
        writeln!(self.receipt, "{status}")?;
        self.receipt.sync_all()?;
        std::fs::remove_file(self.pending)?;
        self.directory.sync_all()?;
        Ok(())
    }
}

impl Action<'_> {
    #[cfg(unix)]
    pub async fn run(self, spec: &CommandSpec, timeout: Duration) -> Result<CommandResult> {
        self.run_in(spec, timeout, None).await
    }

    #[cfg(unix)]
    async fn run_in(
        self,
        spec: &CommandSpec,
        timeout: Duration,
        directory: Option<&Path>,
    ) -> Result<CommandResult> {
        use std::process::Command;

        spec.validate()?;
        let mut cmd = match spec {
            CommandSpec::Shell(template) => {
                let mut command = Command::new("/bin/sh");
                command.args(["-c", template]);
                command
            }
            CommandSpec::Exec { program, args } => {
                let mut command = Command::new(program);
                command.args(args);
                command
            }
        };

        let operation = match self {
            Self::Restart { service, callback } => Some((service, callback, "restart")),
            Self::Backup {
                service,
                callback,
                cwd,
            } => {
                cmd.current_dir(cwd);
                Some((service, callback, "backup"))
            }
            Self::Status | Self::Logs(_) => None,
        }
        .map(|(service, callback, kind)| (service.to_owned(), callback.to_owned(), kind));
        let directory = directory.map(Path::to_owned);

        // This worker survives cancellation of its caller. Dropping the
        // receiver requests cleanup, including during Tokio runtime shutdown.
        let (cancel, keepalive) = tokio::sync::oneshot::channel::<()>();
        let worker = tokio::task::spawn_blocking(move || {
            let operation = if let Some((service, callback, kind)) = operation {
                let root = directory.map_or_else(state_directory, Ok)?;
                Some(Operation::reserve(&root, &service, &callback, kind)?)
            } else {
                None
            };
            supervisor::execute(cmd, timeout, cancel, operation)
        });
        let mut output = worker.await??;
        drop(keepalive);

        if let Self::Logs(filter) = self {
            let term = filter.to_lowercase();
            if !term.is_empty() {
                for stream in [&mut output.stdout, &mut output.stderr] {
                    *stream = stream
                        .lines()
                        .filter(|line| line.to_lowercase().contains(&term))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
        }
        Ok(output)
    }

    #[cfg(not(unix))]
    pub async fn run(self, _: &CommandSpec, _: Duration) -> Result<CommandResult> {
        bail!("Operational commands require Unix process groups")
    }
}

#[cfg(unix)]
mod supervisor {
    use super::*;
    use nix::fcntl::{fcntl, FcntlArg, OFlag};
    use nix::sys::signal::{killpg, Signal};
    use nix::unistd::Pid;
    use std::collections::VecDeque;
    use std::io::{self, Read};
    use std::os::fd::AsFd;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    struct Capture<R> {
        pipe: R,
        tail: VecDeque<u8>,
    }

    impl<R: AsFd + Read> Capture<R> {
        fn new(pipe: R) -> Result<Self> {
            fcntl(&pipe, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
            Ok(Self {
                pipe,
                tail: VecDeque::new(),
            })
        }

        // Continue draining after reaching the cap. Limit each turn so a
        // constantly writable pipe cannot starve the other pipe or deadline.
        fn drain(&mut self) -> io::Result<bool> {
            let mut chunk = [0; 8192];
            for _ in 0..16 {
                match self.pipe.read(&mut chunk) {
                    Ok(0) => return Ok(true),
                    Ok(n) => {
                        self.tail
                            .drain(..(self.tail.len() + n).saturating_sub(CAPTURE_BYTES));
                        self.tail.extend(&chunk[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            Ok(false)
        }

        fn text(mut self) -> String {
            let text = String::from_utf8_lossy(self.tail.make_contiguous());
            crate::text::suffix_bytes(&text, CAPTURE_BYTES).to_owned()
        }
    }

    pub(super) fn execute(
        mut cmd: Command,
        timeout: Duration,
        cancel: tokio::sync::oneshot::Sender<()>,
        operation: Option<Operation>,
    ) -> Result<CommandResult> {
        let started = Instant::now();
        cmd.process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match if cancel.is_closed() {
            Err(io::Error::other("Cancelled before launch"))
        } else {
            cmd.spawn()
        } {
            Ok(child) => child,
            Err(error) => {
                if let Some(operation) = operation {
                    operation.finish("not launched")?;
                }
                return Err(error.into());
            }
        };
        let group = Pid::from_raw(child.id() as i32);
        let outcome = (|| {
            let mut stdout = Capture::new(child.stdout.take().context("missing stdout pipe")?)?;
            let mut stderr = Capture::new(child.stderr.take().context("missing stderr pipe")?)?;
            loop {
                ensure!(!cancel.is_closed(), "Command cancelled; outcome unknown");
                ensure!(
                    started.elapsed() < timeout,
                    "Command timed out; outcome unknown"
                );
                // Do not reap the leader before both pipes close. A descendant
                // retaining a pipe will still be subject to the deadline and
                // the group ID cannot be reused until we reap the leader.
                let out_closed = stdout.drain()?;
                let err_closed = stderr.drain()?;
                if out_closed && err_closed {
                    if let Some(status) = child.try_wait()? {
                        return Ok(CommandResult {
                            code: status.code().unwrap_or(-1),
                            stdout: stdout.text(),
                            stderr: stderr.text(),
                        });
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        })();
        if outcome.is_err() {
            if let Err(error) = killpg(group, Signal::SIGKILL) {
                tracing::warn!(%error, "Cannot terminate command group");
                let _ = child.kill();
            }
            child.wait().context("Failed to reap interrupted command")?;
            if let Some(operation) = operation {
                tracing::warn!(receipt = %operation.pending.display(), "Interrupted operation outcome unknown, reconcile before retrying");
            }
        } else if let (Ok(result), Some(operation)) = (&outcome, operation) {
            ensure!(
                result.code >= 0,
                "Command terminated by signal. Reconcile unknown outcome in OPS_STATE_DIR"
            );
            operation
                .finish(&format!("exit {}", result.code))
                .context("Cannot confirm command result. Inspect OPS_STATE_DIR before retrying")?;
        }
        outcome
    }
}

/// Automatic restarts use the same persistent service lock and pending
/// marker as both bots. The scheduler has no Telegram callback ID.
pub(crate) enum MonitorOperations {
    Configured,
    #[cfg(test)]
    Temporary(tempfile::TempDir),
}

impl MonitorOperations {
    pub(crate) async fn restart_n8n(&self, command: &str) -> Result<CommandResult> {
        let request = uuid::Uuid::new_v4().to_string();
        let restart = Action::Restart {
            service: "n8n",
            callback: &request,
        };
        let spec = CommandSpec::Shell(command.to_owned());
        let timeout = Duration::from_secs(30);
        match self {
            Self::Configured => restart.run(&spec, timeout).await,
            #[cfg(all(test, unix))]
            Self::Temporary(dir) => restart.run_in(&spec, timeout, Some(dir.path())).await,
            #[cfg(all(test, not(unix)))]
            Self::Temporary(_) => bail!("Operational commands require Unix process groups"),
        }
    }
}

fn drain_timeout() -> Result<Duration> {
    deadline(
        env::var("OPS_DRAIN_SECONDS")
            .unwrap_or_else(|_| "30".into())
            .parse()
            .context("OPS_DRAIN_SECONDS")?,
    )
}

/// Stop scheduling checks on shutdown and allow the in-flight check to finish.
/// Dropping a late restart cancels its process and keeps the pending marker.
pub(crate) async fn monitor_until_shutdown(
    interval: Duration,
    stop: impl std::future::Future<Output = Result<()>>,
    mut check: impl AsyncFnMut() -> Result<()>,
) -> Result<()> {
    ensure!(!interval.is_zero(), "CHECK_INTERVAL must be positive");
    let drain = drain_timeout()?;
    tokio::pin!(stop);
    let mut delay = Duration::ZERO;
    loop {
        tokio::select! {
            biased;
            result = &mut stop => return result,
            _ = tokio::time::sleep(delay) => {}
        }
        let work = check();
        tokio::pin!(work);
        tokio::select! {
            biased;
            result = &mut work => result?,
            result = &mut stop => {
                result?;
                return tokio::time::timeout(drain, work).await
                    .context("Monitor shutdown timed out. Check OPS_STATE_DIR for pending operations")?;
            }
        }
        delay = interval;
    }
}

/// Drive monitoring in the same supervision scope as polling. The monitor
/// future is dropped before draining workers, including on startup failure.
pub async fn dispatch<S: Send + Sync + 'static>(
    bot: teloxide::Bot,
    handler: teloxide::dispatching::UpdateHandler<anyhow::Error>,
    state: S,
    monitor: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    use teloxide::{
        dispatching::Dispatcher, dptree, error_handlers::LoggingErrorHandler, update_listeners,
    };
    let drain = drain_timeout()?;
    let mut dispatcher = Dispatcher::builder(bot.clone(), handler)
        .dependencies(dptree::deps![state])
        .worker_queue_size(16)
        .distribution_function(|update| Some(update.chat().map_or(0, |c| c.id.0.rem_euclid(8))))
        .build();
    let shutdown = dispatcher.shutdown_token();
    let polling = async {
        let listener = update_listeners::polling_default(bot).await;
        dispatcher
            .try_dispatch_with_listener(listener, LoggingErrorHandler::new())
            .await
    };
    tokio::pin!(polling);
    let result = tokio::select! {
        biased;
        result = crate::runtime::shutdown() => result,
        result = monitor => {
            tracing::error!(ready = false, "Service monitor stopped unexpectedly");
            result.and_then(|_| Err(anyhow::anyhow!("Service monitor stopped unexpectedly")))
        }
        result = &mut polling => return result.context("Telegram polling stopped"),
    };
    if shutdown.shutdown().is_ok() {
        tokio::time::timeout(drain, polling)
            .await
            .context("Timed out draining operations. Check external outcomes before retrying")??;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_monitor_shutdown_drains_only_current_check() -> Result<()> {
        let stop = tokio::sync::Notify::new();
        let draining = tokio::sync::Notify::new();
        let mut completed = 0;
        monitor_until_shutdown(
            Duration::from_secs(60),
            async {
                stop.notified().await;
                draining.notify_one();
                Ok(())
            },
            async || {
                stop.notify_one();
                draining.notified().await;
                completed += 1;
                Ok(())
            },
        )
        .await?;
        assert_eq!(completed, 1);
        monitor_until_shutdown(Duration::from_secs(60), async { Ok(()) }, async || {
            bail!("must not start a check after shutdown")
        })
        .await
    }

    #[cfg(unix)]
    #[test]
    fn test_pending_restart_is_reconcilable_even_with_a_duplicated_descriptor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let reserve = |id| Operation::reserve(dir.path(), "n8n", id, "restart");
        let operation = reserve("first")?;
        // A concurrent fork can retain a copy until it execs. A duplicate
        // descriptor reproduces that window without timing a fork.
        let inherited = operation._lock.0.try_clone()?;
        assert!(reserve("second")
            .err()
            .context("overlap")?
            .to_string()
            .contains("in progress"));
        drop(operation);
        let error = reserve("third")
            .err()
            .context("pending restart was replayable")?;
        assert!(error.to_string().contains("unknown"), "{error:#}");
        drop(inherited);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_automatic_restart_requires_operator_resolution_after_signal() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("replayed");
        let monitor = MonitorOperations::Temporary(dir);
        let error = monitor.restart_n8n("kill -TERM $$").await.unwrap_err();
        assert!(error.to_string().contains("unknown"), "{error:#}");
        let error = monitor
            .restart_n8n(&format!("touch '{}'", marker.display()))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown"), "{error:#}");
        assert!(!marker.exists());
        Ok(())
    }

    #[tokio::test]
    async fn test_monitor_failure_stops_dispatch_before_polling() -> Result<()> {
        let bot = teloxide::Bot::new("123:local").set_api_url("http://127.0.0.1:1".parse()?);
        let handler = teloxide::dptree::endpoint(|| async { Ok(()) });
        let monitor = async { bail!("monitor failed") };
        let failure = dispatch(bot, handler, (), monitor).await.unwrap_err();
        assert_eq!(failure.to_string(), "monitor failed");
        Ok(())
    }

    #[test]
    fn test_allowlist_requires_every_id_to_be_positive() {
        for invalid in [
            "",
            " ",
            ",",
            "15,",
            ",15",
            "15,,16",
            "22,alice",
            "22,0",
            "-2",
            "+2",
            "18446744073709551616",
        ] {
            let error = AllowedUsers::parse(&[1], "EXTRA", Some(invalid)).unwrap_err();
            assert!(error.to_string().contains("EXTRA"), "{invalid:?}");
        }
        assert!(AllowedUsers::parse(&[], "EXTRA", None).is_err());
        assert!(AllowedUsers::parse(&[1, -1], "EXTRA", Some("2")).is_err());
        assert!(AllowedUsers::parse(&[0], "EXTRA", None).is_err());
        let users = AllowedUsers::parse(&[5], "EXTRA", Some(" 7, 7 ")).unwrap();
        assert!(users.allows(Some(5)));
        assert!(users.allows(Some(7)));
        assert!(!users.allows(None));
        assert!(!users.allows(Some(6)));
    }

    #[test]
    fn test_commands_reject_relative_executables_and_invalid_durations() {
        let relative = CommandSpec::Exec {
            program: "echo".into(),
            args: vec![],
        };
        assert!(relative.validate().is_err());
        assert!(CommandSpec::Shell("  ".into()).validate().is_err());
        for secs in [0., -1., f64::NAN, f64::INFINITY, f64::MAX] {
            assert!(deadline(secs).is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_logs_are_filtered_as_literal_text_and_shell_templates_are_unchanged() -> Result<()>
    {
        let command = CommandSpec::Shell("printf '%s\\n' 'Info one' 'ERROR two' | cat".into());
        let output = Action::Logs("error TWO")
            .run(&command, Duration::from_secs(3))
            .await?;
        assert_eq!(output.stdout, "ERROR two");
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("untrusted");
        let filter = format!("'; touch {}; #", marker.display());
        let output = Action::Logs(&filter)
            .run(&command, Duration::from_secs(3))
            .await?;
        assert!(output.stdout.is_empty());
        assert!(!marker.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_argv_preserves_quotes_and_caps_both_streams() -> Result<()> {
        let arg = "spaces; '$HOME'";
        let command = CommandSpec::Exec {
            program: "/usr/bin/printf".into(),
            args: vec!["%s".into(), arg.into()],
        };
        let output = Action::Status.run(&command, Duration::from_secs(3)).await?;
        assert_eq!(output.stdout, arg);
        let command = CommandSpec::Shell(
            "printf '%100000sEND' x; printf '%100000sERR' x >&2; exit 23".into(),
        );
        let output = Action::Status.run(&command, Duration::from_secs(3)).await?;
        assert_eq!(output.code, 23);
        assert!(output.stdout.len() <= CAPTURE_BYTES && output.stdout.ends_with("END"));
        assert!(output.stderr.len() <= CAPTURE_BYTES && output.stderr.ends_with("ERR"));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_timeout_kills_descendants_and_reaps_shell() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let command =
            CommandSpec::Shell("echo $$ > pid; (sleep 1; echo orphan > orphan) & wait".into());
        let service = uuid::Uuid::new_v4().to_string();
        let action = Action::Backup {
            service: &service,
            callback: "backup-timeout",
            cwd: dir.path(),
        };
        let err = action
            .run_in(&command, Duration::from_millis(300), Some(dir.path()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"));
        assert_reaped(dir.path())?;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!dir.path().join("orphan").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_restart_receipts_block_duplicate_and_ambiguous_callbacks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let action = |callback| Action::Restart {
            service: "example",
            callback,
        };
        let spec = CommandSpec::Shell("exec sleep 10".into());
        let error = action("secret-callback")
            .run_in(&spec, Duration::from_millis(100), Some(root))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown"), "{error:#}");

        let success = CommandSpec::Shell("echo done".into());
        let run = |callback| action(callback).run_in(&success, Duration::from_secs(3), Some(root));
        assert!(run("new")
            .await
            .unwrap_err()
            .to_string()
            .contains("unknown"));
        let pending = std::fs::read_dir(root)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().is_some_and(|ext| ext == "pending"))
            .context("missing pending marker")?;
        let content = std::fs::read_to_string(&pending)?;
        assert!(content.contains("restart") && !content.contains("secret-callback"));
        // Simulate explicit operator reconciliation. Retain the old receipt.
        std::fs::remove_file(pending)?;
        assert!(run("secret-callback")
            .await
            .unwrap_err()
            .to_string()
            .contains("Duplicate"));
        assert_eq!(run("new").await?.detail(), "done");
        assert!(run("new")
            .await
            .unwrap_err()
            .to_string()
            .contains("Duplicate"));

        let absent = CommandSpec::Exec {
            program: root.join("absent"),
            args: vec![],
        };
        assert!(action("not-launched")
            .run_in(&absent, Duration::from_secs(3), Some(root))
            .await
            .is_err());
        assert_eq!(run("next").await?.code, 0);
        Ok(())
    }

    #[cfg(unix)]
    fn assert_reaped(dir: &Path) -> Result<()> {
        use nix::sys::wait::{waitpid, WaitPidFlag};
        use nix::unistd::Pid;
        let pid = std::fs::read_to_string(dir.join("pid"))?
            .trim()
            .parse::<i32>()?;
        assert_eq!(
            waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG)),
            Err(nix::errno::Errno::ECHILD)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_cancellation_reaps_child_before_unlocking_service() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cwd = dir.path().to_owned();
        let service = uuid::Uuid::new_v4().to_string();
        let name = service.clone();
        let task = tokio::spawn(async move {
            let cmd = CommandSpec::Shell("echo $$ > pid; exec sleep 15".into());
            Action::Backup {
                service: &name,
                callback: "backup-cancel",
                cwd: &cwd,
            }
            .run_in(&cmd, Duration::from_secs(30), Some(&cwd))
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while std::fs::metadata(dir.path().join("pid")).map_or(true, |file| file.len() == 0) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let cmd = CommandSpec::Shell("echo done".into());
        let restart = || {
            Action::Restart {
                service: &service,
                callback: "restart-after-cancellation",
            }
            .run_in(&cmd, Duration::from_secs(1), Some(dir.path()))
        };
        let result = restart().await.unwrap_err();
        assert!(result.to_string().contains("in progress"));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let message = restart().await.unwrap_err().to_string();
                if message.contains("unknown") {
                    break;
                }
                assert!(message.contains("in progress"), "{message}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_reaped(dir.path())
    }

    #[test]
    fn test_allowed_users_load_state_directory_and_stderr_detail() -> Result<()> {
        if crate::test_support::isolated(&[
            ("OPS_TEST_ALLOWED_USERS", Some("42, 43")),
            ("OPS_STATE_DIR", None),
            ("HOME", Some("/tmp/ops-test-home")),
        ]) {
            let users = AllowedUsers::load(&[1], "OPS_TEST_ALLOWED_USERS")?;
            assert!(users.allows(Some(1)));
            assert!(users.allows(Some(42)));
            assert!(!users.allows(None));
            assert_eq!(
                state_directory()?,
                PathBuf::from("/tmp/ops-test-home/.local/state/telegram-reader/ops")
            );
        }

        let stderr_only = CommandResult {
            code: 2,
            stdout: "  \n".to_string(),
            stderr: "  boom  \n".to_string(),
        };
        assert_eq!(stderr_only.detail(), "boom");
        Ok(())
    }

    #[test]
    fn test_state_directory_prefers_ops_state_dir_when_set() -> Result<()> {
        if crate::test_support::isolated(&[("OPS_STATE_DIR", Some("/tmp/custom-ops-state"))]) {
            assert_eq!(state_directory()?, PathBuf::from("/tmp/custom-ops-state"));
        }
        Ok(())
    }
}

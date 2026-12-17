//! Utilities for tests of process-wide settings and relative paths.

use std::{cell::RefCell, env, fmt::Write, process::Command, rc::Rc, sync::Once, thread};
use tracing::log;

// Exercise the log backend used by tracing when the host installs no subscriber.
// The logger is process-wide, but each test captures only its own thread's records.
type LogBuffer = Rc<RefCell<String>>;
thread_local! {
    static LOGS: RefCell<Option<LogBuffer>> = const { RefCell::new(None) };
}

struct TestLogger;

impl log::Log for TestLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target().starts_with(env!("CARGO_CRATE_NAME")) && LOGS.with_borrow(Option::is_some)
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            LOGS.with_borrow(|logs| {
                let mut output = logs.as_ref().unwrap().borrow_mut();
                writeln!(output, "{}", record.args()).unwrap();
            });
        }
    }

    fn flush(&self) {}
}

/// Capture tracing events on this test thread until the returned guard is dropped.
pub(crate) fn capture_logs() -> TestLogs {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        log::set_logger(&TestLogger).expect("install test logger");
        log::set_max_level(log::LevelFilter::Debug);
    });
    let output = LogBuffer::default();
    TestLogs {
        previous: LOGS.replace(Some(output.clone())),
        output,
    }
}

pub(crate) struct TestLogs {
    previous: Option<LogBuffer>,
    output: LogBuffer,
}

impl TestLogs {
    pub(crate) fn text(&self) -> String {
        log::logger().flush();
        self.output.borrow().clone()
    }
}

impl Drop for TestLogs {
    fn drop(&mut self) {
        LOGS.replace(self.previous.take());
    }
}

/// Re-run just this test in a scratch directory with its own environment.
/// The parent checks the child's result and returns false. Only the child
/// should run the part of the test that needs isolation.
pub(crate) fn isolated(vars: &[(&str, Option<&str>)]) -> bool {
    isolated_output(vars).is_none()
}

/// Return the isolated test's terminal output to the parent for assertions.
pub(crate) fn isolated_output(vars: &[(&str, Option<&str>)]) -> Option<std::process::Output> {
    const MARKER: &str = "TELEGRAM_READER_ISOLATED_TEST";
    let thread = thread::current();
    let name = thread.name().expect("run on the Rust test thread");
    if env::var(MARKER).as_deref() == Ok(name) {
        return None;
    }

    let dir = tempfile::tempdir().expect("test directory");
    let mut command = Command::new(env::current_exe().expect("test binary"));
    command
        .args(["--exact", name, "--nocapture"])
        .env(MARKER, name)
        .env_remove("TELEGRAM_LOCK_FILE")
        .env(
            "TELEGRAM_SESSION_FILE",
            dir.path().join("telegram_session.session"),
        )
        .current_dir(dir.path());
    for (key, value) in vars {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    let output = command.output().expect("launch isolated test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated {name} failed ({})\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Some(output)
}

// Simulate an interrupted download after a successful HTTP status. Read the
// entire POST before closing so clients see a short body rather than a reset.
pub(crate) async fn truncated_endpoint(request_count: usize) -> std::io::Result<String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        for _ in 0..request_count {
            let (stream, _) = listener.accept().await?;
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            let mut line = String::new();
            while reader.read_line(&mut line).await? != 0 && !line.trim().is_empty() {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<u64>().expect("valid Content-Length");
                }
                line.clear();
            }
            tokio::io::copy(&mut (&mut reader).take(length), &mut tokio::io::sink()).await?;
            reader
                .get_mut()
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 100\r\n\r\npartial",
                )
                .await?;
        }
        Ok::<_, std::io::Error>(())
    });
    Ok(url)
}

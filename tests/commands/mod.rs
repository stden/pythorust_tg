//! Exercise the real CLI in a directory with no Telegram session.

mod test_active_chats;
mod test_export;
mod test_init_session;

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn run_cli(args: &[&str], input: &str) -> (tempfile::TempDir, Output) {
    let dir = tempfile::tempdir().expect("temporary CLI directory");
    std::fs::write(dir.path().join("config.yml"), "telegram: {api_id: 1}")
        .expect("write isolated config");
    let mut child = Command::new(env!("CARGO_BIN_EXE_telegram_reader"))
        .current_dir(dir.path())
        .env_remove("METRICS_ADDR")
        .env("TELEGRAM_PHONE", "+000")
        .env("TELEGRAM_SESSION_FILE", "missing.session")
        .env("TELEGRAM_LOCK_FILE", "test.lock")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start telegram_reader");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write confirmation");
    let output = child.wait_with_output().expect("wait for telegram_reader");
    assert!(!dir.path().join("missing.session").exists());
    assert!(!dir.path().join("test.lock").exists());
    (dir, output)
}

fn assert_missing_session(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Session file not found:") && stderr.contains("missing.session"),
        "{stderr}"
    );
}

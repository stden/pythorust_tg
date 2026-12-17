use super::{assert_missing_session, run_cli};

#[test]
fn active_chats_requires_a_session_and_releases_the_lock() {
    let (_, output) = run_cli(&["active-chats", "--limit", "5"], "");
    assert_missing_session(&output);
}

#[test]
fn active_chats_rejects_non_numeric_limits() {
    let (_, output) = run_cli(&["active-chats", "--limit", "many"], "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("--limit") && stderr.contains("many"),
        "{stderr}"
    );
}

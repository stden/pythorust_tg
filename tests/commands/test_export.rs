use super::{assert_missing_session, run_cli};

#[test]
fn export_requires_a_username() {
    let (_, output) = run_cli(&["export"], "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("<USERNAME>"), "{stderr}");
}

#[test]
fn export_rejects_a_negative_limit() {
    let (_, output) = run_cli(&["export", "test_user", "--limit=-1"], "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("--limit") && stderr.contains("-1"),
        "{stderr}"
    );
}

#[test]
fn export_does_not_create_default_output_without_a_session() {
    let (dir, output) = run_cli(&["export", "test_user"], "");
    assert_missing_session(&output);
    assert!(!dir.path().join("test_user.md").exists());
}

#[test]
fn export_does_not_create_custom_output_without_a_session() {
    let (dir, output) = run_cli(
        &["export", "test_user", "--limit", "10", "--output", "out.md"],
        "",
    );
    assert_missing_session(&output);
    assert!(!dir.path().join("out.md").exists());
}

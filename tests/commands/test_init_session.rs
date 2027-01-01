use super::run_cli;

fn assert_cancelled(input: &str) {
    let (_, output) = run_cli(&["init-session"], input);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("Отменено"), "{stdout}");
}

#[test]
fn init_session_cancels_on_end_of_input() {
    assert_cancelled("");
}

#[test]
fn init_session_cancels_on_refusal() {
    assert_cancelled("no\n");
}

#[test]
fn init_session_requires_uppercase_confirmation() {
    assert_cancelled("yes\n");
    assert_cancelled("Yes\n");
}

//! Run a test in a child process whose render deadline is a day long, for a
//! suite that needs a real render's answer however slow the machine is.
//! `MC_RENDER_TIMEOUT_MS` (3 s by default) is fixed by its first read, so the
//! test cannot raise it in its own process. Shared, as a `#[path]` module, by
//! api-maps and api-tiles.

/// Run the test `name` in a child process with the long deadline, and fail
/// if it fails there. `false` in the child itself, where the test then runs:
///
/// ```ignore
/// if long_render_deadline::ran_in_child("my_test") {
///     return;
/// }
/// ```
pub fn ran_in_child(name: &str) -> bool {
    const CHILD: &str = "MC_TEST_LONG_RENDER_DEADLINE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .env("MC_RENDER_TIMEOUT_MS", "86400000")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A name that matches no test passes with none run.
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{name} in its child process: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

//! Re-run just one test when it must change process-wide state.

use std::path::Path;
use std::process::{Command, Stdio};

/// Only the child should execute the test body. The parent keeps the optional
/// setup's temporary home alive until the child exits.
#[must_use]
pub fn in_child(test: &str, setup: impl FnOnce(&mut Command, &Path)) -> bool {
    const CHILD: &str = "PASEO_ISOLATED_TEST";
    const STARTED: &str = "entered isolated test body";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        println!("{STARTED}");
        return true;
    }

    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    setup(&mut command, home.path());
    let output = command
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, test)
        .stderr(Stdio::inherit())
        .output()
        .unwrap();
    // libtest also exits successfully when a stale --exact filter matches zero tests.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains(STARTED),
        "{test} did not run successfully ({})\n{stdout}",
        output.status
    );
    false
}

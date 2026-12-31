use std::{env, process::Command, thread};

// The Slint testing backend with an event loop can be initialized only once
// per process. Keep these cases in the normal test inventory and run each
// case in its own copy of this test binary.
pub(super) fn enter() -> bool {
    const CHILD_CASE: &str = "POSTROOM_SLINT_EVENT_LOOP_TEST";
    let thread = thread::current();
    let name = thread.name().expect("libtest case name");
    if let Ok(child) = env::var(CHILD_CASE) {
        assert_eq!(
            child, name,
            "isolated subprocess must select one exact test"
        );
        i_slint_backend_testing::init_integration_test_with_mock_time();
        return true;
    }

    let output = Command::new(env::current_exe().expect("test binary path"))
        .args(["--exact", name, "--include-ignored", "--nocapture"])
        .env(CHILD_CASE, name)
        .output()
        .expect("start isolated Slint test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "isolated test {name} did not pass ({})\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

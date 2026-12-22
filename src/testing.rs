//! Places where tests stop the real binary. Release builds have none.

/// Kills this process at a named step, once: the test names the step in
/// `OMQ_TEST_CRASH` and a file in `OMQ_TEST_CRASH_ONCE` that marks it done.
#[cfg(debug_assertions)]
pub fn crash_point(step: &str) {
    use std::env::var;
    if var("OMQ_TEST_CRASH").as_deref() != Ok(step) {
        return;
    }
    let Ok(marker) = var("OMQ_TEST_CRASH_ONCE") else {
        return;
    };
    let first = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
        .is_ok();
    if first {
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    }
}

#[cfg(not(debug_assertions))]
pub const fn crash_point(_step: &str) {}

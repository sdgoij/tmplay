//! The panic hook must restore the screen before the default hook prints.
//!
//! A panic cannot be observed from the same process safely, so the hook is
//! tested in a child running this test binary with an environment marker. The
//! child panics after installing the hook; the parent reads the child's stdout.

// A test may `expect` with a message; production code may not.
#![allow(clippy::expect_used)]

use std::process::Command;

use terminal::session::LEAVE_ALTERNATE;

const CHILD: &str = "TMPLAY_PANIC_HOOK_CHILD";

#[test]
fn the_panic_hook_writes_the_restore_sequence() {
    if std::env::var_os(CHILD).is_some() {
        return;
    }

    let executable = std::env::current_exe().expect("the test executable");
    let output = Command::new(executable)
        .args(["--exact", "panic_hook_child", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .expect("the panic-hook child");

    assert!(
        !output.status.success(),
        "the child should have panicked: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output
            .stdout
            .windows(LEAVE_ALTERNATE.len())
            .any(|window| window == LEAVE_ALTERNATE),
        "the hook did not write the restore sequence; stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn panic_hook_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }

    terminal::session::install_panic_hook();
    panic!("deliberate panic for the hook test");
}

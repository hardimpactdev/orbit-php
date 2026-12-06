#![cfg(target_os = "linux")]
//! The legacy `orbit-executor` binary still starts the SQLite read helper with the same argv as `orbit-agent`:
//! `<binary> sqlite-read`. The full read through the binary is tested in the agent's `tests/sqlite_read_helper.rs`.

use std::io::Write as _;
use std::process::{Command, Stdio};

#[test]
fn orbit_executor_runs_the_sqlite_read_helper() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_orbit-executor"))
        .arg(orbit_executor::SQLITE_READ_SUBCOMMAND)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the helper starts");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(br#"{"path":"relative.sqlite","owner":"nobody","mode":"tables","table":null,"sql":null}"#)
        .expect("the request is sent");
    let output = child.wait_with_output().expect("the helper ends");
    assert!(output.status.success(), "exit {:?}", output.status);
    assert_eq!(output.stdout, br#"{"error":"host.input_invalid"}"#);
}

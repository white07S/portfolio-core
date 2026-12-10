#![allow(
    clippy::unwrap_used,
    reason = "integration fixtures and assertions fail by panicking"
)]
//! The `audit-verify` command when it cannot check the log. No database is needed; what it
//! reports of a log is covered by the PostgreSQL tests.

use std::process::Command;

/// The exit status and the error output.
fn run(arguments: &[&str], url: Option<&str>) -> (Option<i32>, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_audit-verify"));
    command.args(arguments).env_remove("PROJECTIONS_DATABASE_URL");
    if let Some(url) = url {
        command.env("PROJECTIONS_DATABASE_URL", url);
    }
    let output = command.output().unwrap();
    assert!(output.stdout.is_empty());
    (output.status.code(), String::from_utf8(output.stderr).unwrap())
}

fn refused(message: &str) -> (Option<i32>, String) {
    (Some(2), format!("audit-verify: {message}\n"))
}

#[test]
fn a_log_that_cannot_be_checked_exits_with_2() {
    let stream = "01".repeat(16);
    let usage = refused("usage: audit-verify <stream id, 32 hex digits>");
    assert_eq!(run(&[], None), usage);
    assert_eq!(run(&[&stream, &stream], None), usage);
    let digits = refused("the stream id must be 32 hex digits");
    assert_eq!(run(&["01"], None), digits);
    assert_eq!(run(&[&"+1".repeat(16)], None), digits);
    assert_eq!(
        run(&[&stream], None),
        refused("PROJECTIONS_DATABASE_URL is not set")
    );
    // The URL, with its password, is not printed.
    assert_eq!(
        run(&[&stream], Some("postgres://auditor:secret@[")),
        refused("cannot connect to the database")
    );
}

//! The example of `examples/bars`, run by the tool and compared with the report beside it.

#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn example(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/bars")
        .join(name)
}

fn tool(arguments: &[&Path]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_example-backtest"))
        .args(arguments)
        .output()
        .unwrap()
}

fn succeeds(arguments: &[&Path]) {
    let output = tool(arguments);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_example(settings: &Path, journal: &Path) {
    let recording = example("recording");
    succeeds(&[
        Path::new("run"),
        &recording,
        settings,
        journal,
        Path::new("--verify"),
    ]);
}

#[test]
fn the_bar_example_gives_the_expected_report_from_its_journal_alone() {
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("journal.jsonl");
    run_example(&example("settings.toml"), &journal);

    // The same run writes the same bytes.
    let again = directory.path().join("again.jsonl");
    run_example(&example("settings.toml"), &again);
    assert_eq!(std::fs::read(&journal).unwrap(), std::fs::read(&again).unwrap());

    let report = directory.path().join("report");
    succeeds(&[Path::new("report"), &journal, &report]);
    for name in ["orders.csv", "fills.csv", "book.csv", "summary.json"] {
        assert_eq!(
            std::fs::read_to_string(report.join(name)).unwrap(),
            std::fs::read_to_string(example("expected").join(name)).unwrap(),
            "{name}"
        );
    }
}

#[test]
fn a_damaged_journal_is_not_reported_on() {
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("journal.jsonl");
    run_example(&example("settings.toml"), &journal);
    let mut text = std::fs::read_to_string(&journal).unwrap();
    text.truncate(text.len() - 10);
    std::fs::write(&journal, text).unwrap();

    let output = tool(&[Path::new("report"), &journal, &directory.path().join("report")]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("is not a turn"));
}

#[test]
fn a_registration_the_strategy_cannot_run_is_refused_before_the_run() {
    let directory = tempfile::tempdir().unwrap();
    let settings = std::fs::read_to_string(example("settings.toml")).unwrap();
    let narrowed = settings.replace("state_bytes = 88", "state_bytes = 87");
    assert_ne!(narrowed, settings);
    let path = directory.path().join("settings.toml");
    std::fs::write(&path, narrowed).unwrap();
    let journal = directory.path().join("journal.jsonl");

    let output = tool(&[Path::new("run"), &example("recording"), &path, &journal]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("at least 88"));
    assert!(!journal.exists());
}

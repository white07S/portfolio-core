//! The repository README's backtest quick start: its commands are read from the README and run
//! as written, with this build's tool in place of `cargo run`.

#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "tests fail by panicking")]

use std::path::Path;
use std::process::Command;

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

const HEADING: &str = "Backtest an example";
/// What gets a reader into the workspace; the test is already there.
const CHECKOUT: &str = "git clone https://github.com/white07S/portfolio-core\ncd portfolio-core/rust\n";
/// Stands in for Cargo and takes the one command the quick start gives it.
const CARGO: &str = r#"
cargo() {
    [ "$1 $2 $3 $4" = "run -p example-strategies --" ] || { echo "cargo $*" >&2; return 1; }
    shift 4
    "$TOOL" "$@"
}
"#;

/// The first `sh` block under the quick start's heading.
fn commands(readme: &str) -> String {
    let mut events = Parser::new(readme);
    assert!(
        events.any(|event| matches!(&event, Event::Text(text) if text.as_ref() == HEADING)),
        "no heading {HEADING}"
    );
    assert!(
        events.any(|event| matches!(
            &event,
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(language))) if language.as_ref() == "sh"
        )),
        "no sh block"
    );
    events
        .take_while(|event| !matches!(event, Event::End(TagEnd::CodeBlock)))
        .filter_map(|event| {
            if let Event::Text(text) = event {
                Some(text.into_string())
            } else {
                None
            }
        })
        .collect()
}

/// Runs `script` where `crates` is the workspace's and compares the report of `of`.
fn runs(script: &str, of: &str) {
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let directory = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(package.parent().unwrap(), directory.path().join("crates")).unwrap();

    let output = Command::new("sh")
        .args(["-euc", &format!("{CARGO}{script}")])
        .env("TOOL", env!("CARGO_BIN_EXE_example-backtest"))
        .current_dir(directory.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let expected = package.join("examples").join(of).join("expected");
    let report = directory.path().join("output").join(of).join("report");
    for name in ["orders.csv", "fills.csv", "book.csv", "summary.json"] {
        assert_eq!(
            std::fs::read_to_string(report.join(name)).unwrap(),
            std::fs::read_to_string(expected.join(name)).unwrap(),
            "{name}"
        );
    }
    // The last command shows the summary.
    let summary = std::fs::read_to_string(expected.join("summary.json")).unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).ends_with(&summary));
}

#[test]
fn the_readmes_quick_start_gives_the_expected_reports() {
    let readme = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../README.md");
    let block = commands(&std::fs::read_to_string(readme).unwrap());
    let script = block.strip_prefix(CHECKOUT).unwrap();
    runs(script, "bars");
    // The README: for the quote strategy, put `ticks` for `bars`.
    runs(&script.replace("bars", "ticks"), "ticks");
}

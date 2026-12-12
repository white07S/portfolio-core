//! The classifications source against made-up files and settings.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests fail by panicking and use small invented numbers"
)]

mod support;

use std::future::poll_fn;
use std::sync::Arc;
use std::time::Duration;

use accounting_file::{
    ClassificationsFault, ClassificationsFaultKind as Kind, ClassificationsSource, ClassificationsStartError,
};
use node::{AccountingInput, Input};
use node_runtime::{Arrivals, External};
use portfolio_engine::{Classification, ForeignClass};
use support::*;
use tokio::sync::mpsc;

const HEADER: &str = "execution,class,evidence\n";

fn start(
    file: &Written,
    portfolio: &portfolio_engine::Settings,
) -> Result<(ClassificationsSource, mpsc::Receiver<ClassificationsFault>), ClassificationsStartError> {
    let clock = Arc::new(TestClock::default());
    ClassificationsSource::start(&classifications_settings(file.path()), portfolio, clock)
}

fn bound() -> portfolio_engine::Settings {
    portfolio(&["foreign_evidence"])
}

async fn next(source: &mut ClassificationsSource) -> Classification {
    let external: External =
        tokio::time::timeout(Duration::from_secs(10), poll_fn(|cx| source.poll_input(cx)))
            .await
            .unwrap();
    let Input::Accounting(AccountingInput::Classification(classification)) = external.input() else {
        panic!("not a classification")
    };
    *classification
}

async fn fault(faults: &mut mpsc::Receiver<ClassificationsFault>) -> (Kind, Option<u64>) {
    let fault = tokio::time::timeout(Duration::from_secs(10), faults.recv())
        .await
        .unwrap()
        .unwrap();
    (fault.kind, fault.row)
}

#[tokio::test]
async fn rows_are_sent_in_the_files_order_and_rows_added_later_when_they_arrive() {
    let file = Written::new(&format!(
        "{HEADER}exec-2,pre_adopted,record-1#1\nexec-1,excluded,record-1#2\n"
    ));
    let (mut source, _faults) = start(&file, &bound()).unwrap();
    let first = next(&mut source).await;
    assert_eq!(
        (
            first.execution.to_string(),
            first.class,
            first.evidence.to_string()
        ),
        ("exec-2".into(), ForeignClass::PreAdopted, "record-1#1".into())
    );
    assert_eq!(next(&mut source).await.execution.as_str(), "exec-1");
    assert_eq!(first.scope.account().as_str(), "A1");

    std::fs::write(
        &file.path,
        format!(
            "{HEADER}exec-2,pre_adopted,record-1#1\nexec-1,excluded,record-1#2\nexec-3,excluded,record-1#3\n"
        ),
    )
    .unwrap();
    assert_eq!(next(&mut source).await.execution.as_str(), "exec-3");
}

#[tokio::test]
async fn a_row_with_an_unknown_class_a_bad_id_or_that_differs_from_its_twin_is_left_out_with_its_line() {
    let file = Written::new(&format!(
        "{HEADER}exec-1,maybe,r-1\n\
         bad id,excluded,r-2\n\
         exec-2,excluded,r-3\n\
         exec-2,pre_adopted,r-3\n\
         exec-4,excluded,r-4\n\
         exec-4,excluded,r-4\n\
         exec-5,excluded,\n"
    ));
    let (mut source, mut faults) = start(&file, &bound()).unwrap();
    // Only the execution of two equal rows is sent.
    assert_eq!(next(&mut source).await.execution.as_str(), "exec-4");
    let mut found = Vec::new();
    for _ in 0..5 {
        found.push(fault(&mut faults).await);
    }
    found.sort_by_key(|(_, row)| *row);
    assert_eq!(
        found,
        [
            (Kind::UnknownClass, Some(2)),
            (Kind::BadId, Some(3)),
            (Kind::Conflict, Some(4)),
            (Kind::Conflict, Some(5)),
            (Kind::BadEvidence, Some(8)),
        ]
    );
}

#[tokio::test]
async fn the_start_refuses_a_book_that_does_not_bind_the_tag_for_foreign_evidence() {
    let file = Written::new(HEADER);
    assert!(matches!(
        start(&file, &portfolio(&["adoption", "deposit"])),
        Err(ClassificationsStartError::NotBound)
    ));
    assert!(start(&file, &bound()).is_ok());
}

#[tokio::test]
async fn a_missing_file_is_a_fault_and_no_fault_carries_an_account() {
    let file = Written::new("");
    std::fs::remove_file(&file.path).unwrap();
    let (_source, mut faults) = start(&file, &bound()).unwrap();
    assert_eq!(fault(&mut faults).await, (Kind::Missing, None));
}

#[test]
fn no_fault_or_start_error_names_an_account_or_a_path_in_display_or_debug() {
    use ClassificationsStartError as Start;
    for kind in [
        Kind::Missing,
        Kind::Unreadable,
        Kind::TooLarge,
        Kind::Incomplete,
        Kind::Malformed,
        Kind::TooManyRows,
        Kind::UnknownClass,
        Kind::BadId,
        Kind::BadEvidence,
        Kind::Conflict,
        Kind::TaskEnded,
    ] {
        assert_plain(&kind.to_string());
        assert_plain(&format!("{kind:?}"));
    }
    for error in [
        Start::ZeroPollInterval,
        Start::ZeroRows,
        Start::NoBook,
        Start::NotBound,
        Start::NoRuntime,
    ] {
        assert_plain(&error.to_string());
        assert_plain(&format!("{error:?}"));
    }
}

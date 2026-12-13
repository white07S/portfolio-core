//! The movements and classifications files of a full profile: followed once the books have
//! opened, with what a reader refuses left out of the journal.

use std::sync::atomic::AtomicBool;

use node::{AccountingInput, Code};
use orders::{Execution, Fill};
use portfolio_engine::{AccountingId, AccountingRefusal, Difference, Refused, ReportResult, ReportSummary};
use tokio::task::JoinSet;

use super::*;
use crate::{ClassificationsFaultKind, MovementsFaultKind};

const MOVEMENTS: u16 = 5;
const CLASSIFICATIONS: u16 = 7;
const HEADER: &str = "id,kind,currency,amount,effective_at,evidence,counter_currency,counter_amount\n";
/// Effective long before the node's clock.
const DEPOSIT: &str = "m-1,deposit,USD,100,1970-01-01T00:00:00Z,e#1,,\n";
/// Effective forty minutes after the node's clock at its start.
const LATER: &str = "m-2,deposit,USD,7,1970-01-02T10:00:00Z,e#2,,\n";

impl<W: Wire> Node<W> {
    /// Give the document both files, with these rows, and bind their sources.
    fn follows(&mut self, movements: &str, classifications: &str) {
        self.movements(movements);
        self.classifications(classifications);
        for (name, source) in [("movements", MOVEMENTS), ("classifications", CLASSIFICATIONS)] {
            self.document[name] = json!({
                "path": self.secrets.path().join(format!("{name}.csv")), "source_tag": source,
                "venue": "XNAS", "account": "main", "poll_interval": 5, "max_rows": 10
            });
        }
        let bound = self.document["portfolio"]["books"][0]["accounting_sources"]
            .as_array_mut()
            .unwrap();
        bound.push(json!({"source": MOVEMENTS, "kinds": ["deposit", "conversion"]}));
        bound.push(json!({"source": CLASSIFICATIONS, "kinds": ["foreign_evidence"]}));
    }

    /// Replace the movements file in one step, so that a running reader never sees a part of it.
    fn movements(&self, rows: &str) {
        let path = self.secrets.path().join("movements.csv");
        let written = path.with_extension("new");
        fs::write(&written, format!("{HEADER}{rows}")).unwrap();
        fs::rename(written, path).unwrap();
    }

    fn classifications(&self, rows: &str) {
        let path = self.secrets.path().join("classifications.csv");
        fs::write(path, format!("execution,class,evidence\n{rows}")).unwrap();
    }
}

/// The files' readers, started as the node starts them, on `clock`.
fn files(
    node: &Node,
    driver: &Full,
    clock: Arc<dyn Clock + Send + Sync>,
    drains: &mut JoinSet<()>,
) -> Sources {
    let config = node.config();
    let sources = config.followed().start(&clock, &driver.status, drains).unwrap();
    Sources {
        sources,
        ..Sources::default()
    }
}

/// Every accounting input the journal admitted, in order, with its source.
fn admitted(turns: &[DurableTurn<CommandData>]) -> Vec<(u16, AccountingInput)> {
    external(turns)
        .into_iter()
        .filter_map(|(source, input)| match input {
            Input::Accounting(input) => Some((source, *input)),
            _ => None,
        })
        .collect()
}

/// The ids of the movements and conversions the journal admitted.
fn moved(turns: &[DurableTurn<CommandData>]) -> Vec<String> {
    admitted(turns)
        .into_iter()
        .filter_map(|(source, input)| {
            let id = match input {
                AccountingInput::Movement(movement) => movement.id(),
                AccountingInput::Conversion(conversion) => conversion.id(),
                _ => return None,
            };
            assert_eq!(source, MOVEMENTS);
            Some(id.as_str().to_owned())
        })
        .collect()
}

fn facts(turns: &[DurableTurn<CommandData>]) -> impl Iterator<Item = &Fact> {
    turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(fact) => Some(fact),
            _ => None,
        })
}

fn refusals(turns: &[DurableTurn<CommandData>]) -> Vec<Refused> {
    facts(turns)
        .filter_map(|fact| match fact {
            Fact::AccountingRefused(refused) => Some(*refused),
            _ => None,
        })
        .collect()
}

/// The book's cash, by currency code.
fn cash(driver: &Full) -> Vec<(String, Decimal)> {
    let scope = orders::Scope::new("XNAS", "main").unwrap();
    driver.runner.node().read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&scope).unwrap();
        book.cash()
            .iter()
            .map(|balance| (balance.currency().code().to_owned(), balance.amount()))
            .collect()
    })
}

fn usd(amount: i64) -> Vec<(String, Decimal)> {
    vec![("USD".into(), Decimal::from(amount))]
}

/// Let the readers read the files several times more, then take what they sent.
async fn settle(driver: &mut Full, sources: &mut Sources) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    run(driver, sources).await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn the_files_are_followed_only_after_the_books_have_opened() {
    let mut node = Node::new().await;
    node.adoptions(&"opening-1,ACME,1,10,1\n".repeat(8));
    node.follows(DEPOSIT, "exec-1,excluded,e#3\n");
    let mut driver = node.start().await;
    let mut drains = JoinSet::new();
    let mut sources = files(&node, &driver, node.clock.clone(), &mut drains);
    // Both readers have their rows waiting before the first turn.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let turns = until(&node, &mut driver, &mut sources, |turns| {
        admitted(turns).len() == 4
    })
    .await;
    let order: Vec<_> = admitted(&turns).iter().map(|(source, _)| *source).collect();
    assert_eq!(order[..2], [ADOPTIONS, ADOPTIONS]);
    assert!(order[2..].contains(&MOVEMENTS) && order[2..].contains(&CLASSIFICATIONS));
    assert_eq!(cash(&driver), usd(10_100));
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_movement_is_admitted_when_the_nodes_clock_reaches_its_time() {
    let mut node = Node::new().await;
    node.follows(&format!("{LATER}{DEPOSIT}"), "");
    let mut driver = node.start().await;
    let mut drains = JoinSet::new();
    let mut sources = files(&node, &driver, node.clock.clone(), &mut drains);
    until(&node, &mut driver, &mut sources, |turns| !moved(turns).is_empty()).await;
    settle(&mut driver, &mut sources).await;
    assert_eq!(moved(&journal(&node, &mut driver).await), ["m-1"]);
    assert_eq!(cash(&driver), usd(10_100));

    node.clock.0.store(NOW + 3_600_000_000_000, Ordering::SeqCst);
    let turns = until(&node, &mut driver, &mut sources, |turns| moved(turns).len() == 2).await;
    assert_eq!(moved(&turns), ["m-1", "m-2"]);
    assert_eq!(refusals(&turns), []);
    assert_eq!(cash(&driver), usd(10_107));
    assert_eq!(driver.status.borrow().last_movements_fault, None);
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_restart_reads_the_files_again_and_the_book_refuses_what_it_holds() {
    let row = |amount: i64, evidence: &str| {
        format!("c-1,conversion,USD,{amount},1970-01-01T00:00:00Z,{evidence},EUR,100\n")
    };
    let mut node = Node::new().await;
    node.document["portfolio"]["books"][0]["opening_cash"] = json!([
        {"currency": "USD", "scale": 2, "amount": "10000"},
        {"currency": "EUR", "scale": 2, "amount": "0"}
    ]);
    node.follows(&row(-110, "e#1"), "");
    let converted = vec![
        ("USD".into(), Decimal::from(9_890)),
        ("EUR".into(), Decimal::from(100)),
    ];
    let conversions = |turns: &[DurableTurn<CommandData>]| {
        facts(turns)
            .filter(|fact| matches!(fact, Fact::Conversion(_)))
            .count()
    };

    let mut driver = node.start().await;
    let mut drains = JoinSet::new();
    let mut sources = files(&node, &driver, node.clock.clone(), &mut drains);
    let turns = until(&node, &mut driver, &mut sources, |turns| !moved(turns).is_empty()).await;
    assert_eq!((conversions(&turns), cash(&driver)), (1, converted.clone()));
    // Changed while the node runs: the reader refuses the row, which the journal never sees.
    node.movements(&row(-120, "e#2"));
    shown(&driver, |status| {
        status
            .last_movements_fault
            .is_some_and(|fault| fault.kind == MovementsFaultKind::Conflict)
    })
    .await;
    let fault = driver.status.borrow().last_movements_fault.unwrap();
    assert_eq!((fault.source.get(), fault.row), (MOVEMENTS, Some(2)));
    settle(&mut driver, &mut sources).await;
    assert_eq!(moved(&journal(&node, &mut driver).await), ["c-1"]);
    driver.runner.into_journal().close().await.unwrap();

    // The same row again is one conversion.
    node.movements(&row(-110, "e#1"));
    let mut driver = node.start().await;
    let mut drains = JoinSet::new();
    let mut sources = files(&node, &driver, node.clock.clone(), &mut drains);
    let turns = until(&node, &mut driver, &mut sources, |turns| moved(turns).len() == 2).await;
    assert_eq!((conversions(&turns), cash(&driver)), (1, converted.clone()));
    let reasons: Vec<_> = refusals(&turns).iter().map(|refused| refused.reason).collect();
    assert_eq!(reasons, [AccountingRefusal::Duplicate]);
    driver.runner.into_journal().close().await.unwrap();

    // The id with other content, after a restart: the restored book refuses it.
    node.movements(&row(-120, "e#2"));
    let mut driver = node.start().await;
    let mut drains = JoinSet::new();
    let mut sources = files(&node, &driver, node.clock.clone(), &mut drains);
    let turns = until(&node, &mut driver, &mut sources, |turns| moved(turns).len() == 3).await;
    assert_eq!((conversions(&turns), cash(&driver)), (1, converted));
    let refused = *refusals(&turns).last().unwrap();
    assert_eq!(refused.reason, AccountingRefusal::Conflict);
    assert_eq!(refused.evidence.as_str(), "e#2");
    assert!(matches!(refused.id, AccountingId::Movement(id) if id.as_str() == "c-1"));
    let conflict = Reason::Finding(Code::AccountingConflict as u16);
    assert!(held(&driver).iter().any(|(reason, _)| *reason == conflict));
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_classification_excuses_no_difference_in_cash() {
    // What the venue says the account holds, after an execution the node does not know.
    for (venue_cash, agrees) in [(10_000, true), (9_990, false)] {
        let mut node = Node::new().await;
        node.follows("", "exec-1,excluded,e#3\n");
        let mut driver = node.start().await;
        let mut drains = JoinSet::new();
        let mut sources = files(&node, &driver, node.clock.clone(), &mut drains);
        until(&node, &mut driver, &mut sources, |turns| {
            !admitted(turns).is_empty()
        })
        .await;
        // It books nothing.
        assert_eq!(cash(&driver), usd(10_000));

        let currency = Currency::new("USD", 2).unwrap();
        let execution = Execution {
            scope: orders::Scope::new("XNAS", "main").unwrap(),
            instrument: InstrumentId::new("ACME").unwrap(),
            client_order_id: ClientOrderId::new("manual-1").unwrap(),
            side: OrderSide::Buy,
            fill: Fill {
                execution_id: ExecutionId::new("exec-1").unwrap(),
                quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
                price: Price::from_decimal(Decimal::from(10)).unwrap(),
                executed_at: Timestamp::from_unix_nanos(NOW),
            },
            currency,
        };
        let rows = vec![
            ReconciliationRow::Cash(Balance::new(Decimal::from(venue_cash), currency)),
            ReconciliationRow::Execution(execution),
        ];
        let mut driver = node.released_on(driver, rows).await;

        let turns = journal(&node, &mut driver).await;
        let summary: Vec<ReportSummary> = facts(&turns)
            .filter_map(|fact| match fact {
                Fact::BookReport(summary) => Some(*summary),
                _ => None,
            })
            .collect();
        let [summary] = summary[..] else {
            panic!("{summary:?}")
        };
        let expected = if agrees {
            ReportResult::Agreed
        } else {
            ReportResult::Differs
        };
        assert_eq!((summary.result, summary.excluded), (expected, 1));
        let cash_differs = facts(&turns).any(|fact| {
            matches!(fact, Fact::BookDifference(finding) if matches!(finding.difference, Difference::Cash { .. }))
        });
        assert_eq!(cash_differs, !agrees);
        // Execution compares the same report with its orders, and no classification speaks to
        // that: the start-up hold stays, whatever the books say.
        let execution_differs = facts(&turns).any(|fact| {
            matches!(
                fact,
                Fact::Rejected(error) if error.code == Code::OrderContradiction
            )
        });
        assert!(execution_differs);
        assert!(!super::opening::released(&driver));
        assert_eq!(cash(&driver), usd(10_000));
        driver.runner.into_journal().close().await.unwrap();
        node.db.close().await;
    }
}

/// A clock that ends the reader that asks it for the time once it is broken.
struct Breaks(Arc<Manual>, AtomicBool);

impl Clock for Breaks {
    fn now(&self) -> Timestamp {
        assert!(!self.1.load(Ordering::SeqCst), "the test ends this reader");
        self.0.now()
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn what_only_a_reader_refuses_is_shown_and_an_ended_reader_sends_no_more() {
    const BAD: &str = "m-9,gift,USD,1,1970-01-01T00:00:00Z,e#9,,\n";
    let mut node = Node::new().await;
    node.follows(&format!("{DEPOSIT}{BAD}"), "exec-1,gifted,e#3\n");
    let mut driver = node.start().await;
    let clock = Arc::new(Breaks(node.clock.clone(), AtomicBool::new(false)));
    let mut drains = JoinSet::new();
    let mut sources = files(&node, &driver, clock.clone(), &mut drains);
    until(&node, &mut driver, &mut sources, |turns| !moved(turns).is_empty()).await;
    shown(&driver, |status| {
        status.last_movements_fault.is_some() && status.last_classifications_fault.is_some()
    })
    .await;
    let classification = driver.status.borrow().last_classifications_fault.unwrap();
    assert_eq!(
        (
            classification.source.get(),
            classification.kind,
            classification.row
        ),
        (CLASSIFICATIONS, ClassificationsFaultKind::UnknownClass, Some(2))
    );
    let movement = driver.status.borrow().last_movements_fault.unwrap();
    assert_eq!(
        (movement.kind, movement.row),
        (MovementsFaultKind::UnknownKind, Some(3))
    );
    assert!(!driver.status.borrow().source_ended);

    clock.1.store(true, Ordering::SeqCst);
    node.movements(&format!("{DEPOSIT}{LATER}"));
    shown(&driver, |status| status.source_ended).await;
    let ended = driver.status.borrow().last_movements_fault.unwrap();
    assert_eq!((ended.kind, ended.row), (MovementsFaultKind::TaskEnded, None));
    assert!(!driver.status.borrow().ready());

    node.movements(&format!(
        "{DEPOSIT}m-3,deposit,USD,1,1970-01-01T00:00:00Z,e#4,,\n"
    ));
    settle(&mut driver, &mut sources).await;
    let turns = journal(&node, &mut driver).await;
    assert_eq!(admitted(&turns).len(), 1);
    assert_eq!(moved(&turns), ["m-1"]);
    assert_eq!(cash(&driver), usd(10_100));
    assert_eq!(driver.status.borrow().last_movements_fault, Some(ended));
    assert_eq!(
        driver.status.borrow().last_classifications_fault,
        Some(classification)
    );
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

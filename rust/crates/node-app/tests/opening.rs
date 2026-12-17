//! The opening of a full profile's stream: its adoptions are admitted alone, after `Start` and
//! before the start-up hold can be released, and never again after that release.

use ids::StrategyTag;
use node::{AccountingInput, Code};
use portfolio::{AdoptedLot, Adoption};
use portfolio_engine::{AccountingRefusal, Refused};

use super::*;
use crate::opening::Opening;

/// One lot of ACME owned by the strategy of this tag, or `lots` of them.
fn row(evidence: &str, quantity: i64, lots: usize, owner: u16) -> Adoption {
    let lot = AdoptedLot {
        quantity: Decimal::from(quantity),
        cost: Price::from_decimal(Decimal::from(10)).unwrap(),
        opened_at: None,
    };
    Adoption::new(
        orders::Scope::new("XNAS", "main").unwrap(),
        InstrumentId::new("ACME").unwrap(),
        EvidenceId::new(evidence).unwrap(),
        Some(StrategyTag(owner)),
        &vec![lot; lots],
    )
    .unwrap()
}

/// The evidence of every adoption the journal admitted, in order.
fn adopted(turns: &[DurableTurn<CommandData>]) -> Vec<String> {
    external(turns)
        .into_iter()
        .filter_map(|(source, input)| match input {
            Input::Accounting(AccountingInput::Adoption(row)) => {
                Some((source, row.evidence().as_str().to_owned()))
            }
            _ => None,
        })
        .map(|(source, evidence)| {
            assert_eq!(source, ADOPTIONS);
            evidence
        })
        .collect()
}

/// How many adoptions were applied, and why each other one was not.
fn facts(turns: &[DurableTurn<CommandData>]) -> (usize, Vec<AccountingRefusal>) {
    let mut applied = 0;
    let mut refused = Vec::new();
    for output in turns.iter().flat_map(|turn| turn.outputs()) {
        match output.payload() {
            OutputData::Fact(Fact::Adoption(_)) => applied += 1,
            OutputData::Fact(Fact::AccountingRefused(Refused { reason, .. })) => refused.push(*reason),
            _ => {}
        }
    }
    (applied, refused)
}

/// Cash, the lots of ACME, and what each strategy was attributed: tag, bought and sold.
fn holding(driver: &Full) -> (Decimal, usize, Vec<(u16, Decimal, Decimal)>) {
    let scope = orders::Scope::new("XNAS", "main").unwrap();
    driver.runner.node().read(|state| {
        let views = state.get().views();
        let book = views.portfolio.get().book(&scope).unwrap();
        let lots = book
            .position(&InstrumentId::new("ACME").unwrap())
            .map_or(0, portfolio::Position::open_lots);
        let attributed = views
            .risk
            .get()
            .positions()
            .map(|held| (held.strategy.0, held.bought.to_decimal(), held.sold.to_decimal()))
            .collect();
        (book.cash()[0].amount(), lots, attributed)
    })
}

pub(super) fn released<B: Broker>(driver: &Full<B>) -> bool {
    driver
        .runner
        .node()
        .read(|state| state.get().views().controls.get().startup_released())
}

fn release_command() -> Vec<u8> {
    operator(
        "release-early",
        OperatorCommand::ReleaseHold {
            source: HoldSource::Kernel,
            scope: OperatorScope::Node,
            reason: HoldReason::Startup,
        },
    )
}

fn sessions() -> Sources {
    let mut sources = Sources::default();
    sources.sources.push(local(4, [session("XNAS")]));
    sources.sources.push(local(11, [session("audit-log")]));
    sources
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn an_interrupted_opening_is_finished_before_anything_else_is_admitted() {
    let mut node = Node::new().await;
    node.adoptions(&"opening-1,ACME,1,10,1\n".repeat(8));
    node.publish("facts.operators", release_command());
    let mut driver = node.start().await;
    let mut sources = sessions();
    // `Start`, then the first seven lots. The process ends between the two parts.
    for _ in 0..2 {
        driver.step(&mut sources).await.unwrap();
    }
    let turns = journal(&node, &mut driver).await;
    assert_eq!(adopted(&turns), ["opening-1#1"]);
    assert_eq!(external(&turns).len(), 1);
    assert_eq!(holding(&driver).1, 7);
    assert!(node.acknowledged().is_empty());
    assert!(!released(&driver));
    driver.runner.into_journal().close().await.unwrap();

    let before = turns.len();
    let mut driver = node.start().await;
    let mut sources = sessions();
    run(&mut driver, &mut sources).await;
    let turns = journal(&node, &mut driver).await;
    assert_eq!(adopted(&turns), ["opening-1#1", "opening-1#1", "opening-1#2"]);
    assert_eq!(facts(&turns), (2, vec![AccountingRefusal::Duplicate]));
    // The two parts come first; the delivery and the local inputs follow them.
    let after = external(&turns[before..]);
    assert_eq!(after.len(), 5);
    assert!(
        after[..2]
            .iter()
            .all(|(_, input)| matches!(input, Input::Accounting(_)))
    );
    assert_eq!(node.acknowledged(), [1]);
    assert_eq!(
        holding(&driver),
        (
            Decimal::from(10_000),
            8,
            vec![(1, Decimal::from(8), Decimal::ZERO)]
        )
    );
    assert!(driver.opening.is_none());
    assert_eq!(driver.status.borrow().opening_stopped, None);
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_row_the_books_do_not_take_stops_the_opening_and_holds_the_node() {
    let cases = [
        // The same evidence with another quantity.
        (
            row("first", 1, 1, 1),
            row("first", 2, 1, 1),
            Code::AccountingConflict,
        ),
        // A strategy that is not registered.
        (row("first", 1, 1, 1), row("second", 1, 1, 9), Code::StrategyScope),
        // More lots than the book holds, which fails the turn.
        (
            row("first", 1, 7, 1),
            row("second", 1, 7, 1),
            Code::CapacityReached,
        ),
    ];
    for (first, bad, code) in cases {
        let mut node = Node::new().await;
        node.adoptions("opening-1,ACME,1,10,1\n");
        node.publish("facts.operators", release_command());
        let mut driver = node.start().await;
        // The load refuses such a file, so these rows take the place of what it read.
        driver.opening = Some(Opening::new(
            SourceTag::new(ADOPTIONS),
            vec![first, bad, row("last", 1, 1, 1)],
        ));
        let mut sources = sessions();
        run(&mut driver, &mut sources).await;

        assert_eq!(driver.status.borrow().opening_stopped, Some(code));
        let turns = journal(&node, &mut driver).await;
        let admitted = [first, bad].map(|row| row.evidence().as_str().to_owned());
        assert_eq!(adopted(&turns), admitted, "{code:?}");
        assert_eq!(external(&turns).len(), 2, "{code:?}");
        assert_eq!(facts(&turns).0, 1, "{code:?}");
        assert_eq!(holding(&driver).1, first.lots().len(), "{code:?}");
        assert!(node.acknowledged().is_empty());
        assert!(holds(&driver, Reason::Startup));
        assert!(!released(&driver));
        driver.runner.into_journal().close().await.unwrap();
        node.db.close().await;
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn the_first_release_closes_the_opening_for_good() {
    let mut node = Node::new().await;
    node.adoptions("opening-1,ACME,10,10,1\n");
    let driver = node.start().await;
    let holdings = [ReportedPosition {
        instrument: InstrumentId::new("ACME").unwrap(),
        quantity: Decimal::from(10),
        currency: Currency::new("USD", 2).unwrap(),
    }];
    // The release follows the whole opening, so the venue's report agrees with the book.
    let driver = node.released(driver, &holdings).await;
    assert!(released(&driver));
    let opened = (
        Decimal::from(10_000),
        1,
        vec![(1, Decimal::from(10), Decimal::ZERO)],
    );
    assert_eq!(holding(&driver), opened);
    driver.runner.into_journal().close().await.unwrap();

    let mut driver = node.start().await;
    run(&mut driver, &mut Sources::default()).await;
    assert!(holds(&driver, Reason::Startup));
    let turns = journal(&node, &mut driver).await;
    assert_eq!(adopted(&turns), ["opening-1#1"]);
    assert_eq!(facts(&turns), (1, vec![]));

    let mut sources = Sources::default();
    let late = Input::Accounting(AccountingInput::Adoption(row("late", 5, 1, 1)));
    sources.sources.push(local(ADOPTIONS, [late]));
    run(&mut driver, &mut sources).await;
    let turns = journal(&node, &mut driver).await;
    assert_eq!(facts(&turns), (1, vec![AccountingRefusal::OutsideOpening]));
    assert_eq!(holding(&driver), opened);
    assert_eq!(driver.status.borrow().opening_stopped, None);
    driver.runner.into_journal().close().await.unwrap();
    node.db.close().await;
}

//! Runs over recordings with the accounting files: positions adopted at the start, cash movements
//! taken at their times, and what the report and a replay make of them.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "tests fail by panicking and use small invented numbers"
)]

use std::path::Path;

use accounting_file::{AdoptionsStartError, ReadError, StartError};
use backtest::{
    AccountingFilesError, AccountingSettings, Backtest, DriverError, Finished, NodeSetup, Recording,
    RunSettings, Verify, read_recording, report, run,
};
use contracts::{ClientOrderId, OrderSide};
use data_engine::Value;
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId, StrategyTag};
use journal::MemoryStore;
use money::{Price, Quantity};
use node::{AccountingInput, CommandData, Fact, Input, OutputData, ReconciliationRow, VenueFact};
use node_runtime::RestoreFrom;
use rust_decimal::Decimal;
use serde_json::json;
use sim_venue::Script;
use strategy_engine::{Context as Called, Emitter, Event, Proposal, Strategy, StrategyFault};

#[allow(dead_code, reason = "the setup is shared with tests that use more of it")]
mod common;

use common::*;

/// The source the run takes the recording's accounting files under.
const ACCOUNTING: u16 = 9;

/// Buys one at the ask when the bid is 10.00 and sells one at the bid when it is 10.50.
struct Trader;

impl Strategy for Trader {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Called<'_>,
        _: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let Event::Observation(admitted) = context.event else {
            return Ok(());
        };
        let Value::Quote(quote) = admitted.observation.value else {
            return Ok(());
        };
        let (Some((bid, _)), Some((ask, _))) = (quote.bid, quote.ask) else {
            return Ok(());
        };
        let (id, side, limit) = match bid.to_decimal().to_string().as_str() {
            "10.00" | "10" => ("buy", OrderSide::Buy, ask),
            "10.50" | "10.5" => ("sell", OrderSide::Sell, bid),
            _ => return Ok(()),
        };
        out.place(proposal(id, side, 1, limit))?;
        Ok(())
    }
}

fn proposal(id: &str, side: OrderSide, units: i64, limit: Price) -> Proposal {
    Proposal {
        client_order_id: ClientOrderId::new(id).unwrap(),
        account: orders::Scope::new("V1", "A1").unwrap(),
        instrument: InstrumentId::new("ACME").unwrap(),
        side,
        quantity: Quantity::from_decimal(Decimal::from(units)).unwrap(),
        limit,
        phase: PhaseId {
            session: SessionId::new(1),
            occurrence: 1,
            phase: ExecutionPhase::Continuous,
        },
        deadline: clock::Timestamp::from_unix_nanos(8 * SECOND),
    }
}

/// Place a sell above the bid and try the same buy when the sell starts working and when it fills.
struct SellThenBuy {
    buy: i64,
}

impl Strategy for SellThenBuy {
    fn on_event<O: strategy_engine::Output>(
        &self,
        context: &Called<'_>,
        _: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let limit = price("10.50");
        match context.event {
            Event::Observation(admitted) => {
                if let Value::Quote(quote) = admitted.observation.value
                    && quote.bid.is_some_and(|(bid, _)| bid == price("10"))
                {
                    out.place(proposal("sell", OrderSide::Sell, 2, limit))?;
                }
            }
            Event::Order(order) if order.client_order_id.as_str() == "sell" => {
                let id = match order.status {
                    orders::Status::Working => "working",
                    orders::Status::PartiallyFilled => "partial",
                    orders::Status::Filled => "filled",
                    _ => return Ok(()),
                };
                out.place(proposal(id, OrderSide::Buy, self.buy, limit))?;
            }
            _ => {}
        }
        Ok(())
    }
}

/// `setup` with the book binding the accounting source for adoptions and the cash it takes.
fn bound(mut setup: NodeSetup) -> NodeSetup {
    setup.settings.portfolio["books"][0]["accounting_sources"] = json!([
        {"source": 8, "kinds": ["fee"]},
        {"source": ACCOUNTING, "kinds": ["adoption", "deposit", "dividend"]}
    ]);
    setup
}

fn settings(instruments: &[&str]) -> RunSettings {
    let mut settings = run_settings();
    settings.instruments = instruments.iter().map(|name| (*name).to_owned()).collect();
    settings.accounting = Some(AccountingSettings {
        source: ACCOUNTING,
        max_rows: 16,
    });
    settings
}

fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn try_run(
    name: &str,
    setup: &NodeSetup,
    settings: &RunSettings,
) -> Result<Finished<MemoryStore>, DriverError> {
    run_of(&read_recording(&fixture(name)).unwrap(), setup, settings, Trader)
}

/// A run over the quotes of the `accounting` fixture with these accounting files.
fn try_files(
    movements: Option<&str>,
    adoptions: Option<&str>,
    setup: &NodeSetup,
    settings: &RunSettings,
) -> Result<Finished<MemoryStore>, DriverError> {
    let movements = movements.map(|rows| {
        (
            "movements.csv",
            "id,kind,currency,amount,effective_at,evidence",
            rows,
        )
    });
    let adoptions = adoptions.map(|rows| ("adoptions.csv", "evidence,instrument,quantity,cost,owner", rows));
    let files: Vec<_> = [movements, adoptions].into_iter().flatten().collect();
    try_written(&files, setup, settings)
}

/// A run over the quotes of the `accounting` fixture with the files `(name, header, rows)`.
fn try_written(
    files: &[(&str, &str, &str)],
    setup: &NodeSetup,
    settings: &RunSettings,
) -> Result<Finished<MemoryStore>, DriverError> {
    let directory = tempfile::tempdir().unwrap();
    for name in ["recording.json", "quotes.csv"] {
        std::fs::copy(fixture("accounting").join(name), directory.path().join(name)).unwrap();
    }
    for (name, header, rows) in files {
        std::fs::write(directory.path().join(name), format!("{header}\n{rows}\n")).unwrap();
    }
    run_of(
        &read_recording(directory.path()).unwrap(),
        setup,
        settings,
        Trader,
    )
}

fn run_of(
    recording: &Recording,
    setup: &NodeSetup,
    settings: &RunSettings,
    strategy: impl Strategy,
) -> Result<Finished<MemoryStore>, DriverError> {
    block_on(run(Backtest {
        recording,
        node: setup,
        settings,
        script: Script::new(),
        strategies: vec![(StrategyTag(1), strategy)],
        detectors: &[],
        journal: store(setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
}

/// The error of the recording's accounting files that the run failed with.
fn failed(run: Result<Finished<MemoryStore>, DriverError>) -> AccountingFilesError {
    match run {
        Err(DriverError::Accounting(error)) => error,
        Err(error) => panic!("{error:?}"),
        Ok(_) => panic!("the run succeeded"),
    }
}

/// The files of the report: `summary.json` and the rows of `book.csv`.
fn reported(finished: &mut Finished<MemoryStore>) -> (serde_json::Value, Vec<String>) {
    let made = block_on(report(&mut finished.journal, runtime().limits)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    made.write(directory.path()).unwrap();
    let read = |name: &str| std::fs::read_to_string(directory.path().join(name)).unwrap();
    let summary = serde_json::from_str(&read("summary.json")).unwrap();
    (summary, read("book.csv").lines().map(str::to_owned).collect())
}

/// The rows of the reports the venue was asked for, as the node received them, and each result
/// of the books' comparison with one.
fn reports(journal: &mut MemoryStore) -> (Vec<(String, String)>, Vec<String>) {
    let mut rows = Vec::new();
    let mut results = Vec::new();
    for turn in turns_of(journal) {
        if let Input::Venue(VenueFact::ReconciliationRow { row, .. }) = &turn.input().payload().0 {
            rows.push(match row {
                ReconciliationRow::Cash(cash) => (
                    cash.currency().code().to_string(),
                    cash.amount().normalize().to_string(),
                ),
                ReconciliationRow::Position(position) => (
                    position.instrument.as_str().to_owned(),
                    position.quantity.normalize().to_string(),
                ),
                other => panic!("{other:?}"),
            });
        }
        for record in turn.outputs() {
            if let OutputData::Fact(Fact::BookReport(summary)) = record.payload() {
                results.push(format!("{:?}", summary.result));
            }
        }
    }
    (rows, results)
}

fn accounting_refusals(journal: &mut MemoryStore) -> usize {
    turns_of(journal)
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter(|record| matches!(record.payload(), OutputData::Fact(Fact::AccountingRefused(_))))
        .count()
}

/// Each accounting input of the journal, in order, with the time of its turn and what it was.
fn accounting_inputs(journal: &mut MemoryStore) -> Vec<(i64, &'static str)> {
    turns_of(journal)
        .iter()
        .filter_map(|turn| match &turn.input().payload().0 {
            Input::Accounting(AccountingInput::Adoption(_)) => {
                Some((turn.input().now().unix_nanos(), "adoption"))
            }
            Input::Accounting(AccountingInput::Movement(_)) => {
                Some((turn.input().now().unix_nanos(), "movement"))
            }
            _ => None,
        })
        .collect()
}

/// An adoption of three units (2 at 9.50 and 1 at 9.80), taken at 2 s, with the first quote, and
/// a deposit of 100 at 1.5 s, before it, and a dividend of 4.50 at 3 s, the instant of the quote that the strategy buys on.
/// One is bought at the ask of 10.02 and sold at the bid of 10.50, each with a fee of 0.01:
/// 1000 + 100 + 4.50 - 10.02 - 0.01 + 10.50 - 0.01 = 1104.96. The unit sold is the oldest lot,
/// so the profit realized is 10.50 - 9.50 = 1.00, and 3 units are held at the end.
#[test]
fn a_run_adopts_a_position_takes_cash_at_its_times_and_trades() {
    let setup = bound(setup());
    let mut finished = try_run("accounting", &setup, &settings(&["ACME"])).unwrap();
    assert_eq!(finished.not_applied, 0);

    // The adoption is taken once the node could be released, before its start-up hold is;
    // the dividend is in the book before the quote of its instant.
    assert_eq!(
        accounting_inputs(&mut finished.journal),
        [
            (3 * SECOND / 2, "movement"),
            (2 * SECOND, "adoption"),
            (3 * SECOND, "movement")
        ]
    );
    let turns = turns_of(&mut finished.journal);
    let at_three: Vec<_> = turns
        .iter()
        .filter(|turn| turn.input().now().unix_nanos() == 3 * SECOND)
        .map(|turn| matches!(turn.input().payload().0, Input::Accounting(_)))
        .collect();
    assert_eq!(&at_three[..2], [true, false]);
    assert!(turns.iter().any(|turn| {
        turn.outputs()
            .iter()
            .any(|record| matches!(record.payload(), OutputData::Fact(Fact::Adoption(_))))
    }));

    assert_eq!(accounting_refusals(&mut finished.journal), 0);
    // The venue holds nothing before an order: the report is the book, as the movement left it.
    let (rows, results) = reports(&mut finished.journal);
    let row = |name: &str, amount: &str| (name.to_owned(), amount.to_owned());
    assert_eq!(rows, [row("USD", "1100"), row("ACME", "3")]);
    assert_eq!(results, ["Agreed"]);

    // The open units cost 28.80 adopted, 10.02 bought, less 10.50 sold, plus 1.00 realized,
    // 29.32; at the last midpoint of 10.51 they are worth 31.53.
    let (report, book) = reported(&mut finished);
    let usd = &report["currencies"][0];
    assert_eq!(usd["unrealized_profit"], "2.21");
    assert_eq!(usd["ending_equity"], "1136.49");
    assert_eq!(usd["opening_cash"], "1000");
    assert_eq!(usd["ending_cash"], "1104.96");
    assert_eq!(usd["realized_profit"], "1");
    assert_eq!(usd["filled_quantity"], json!({"buy": "1", "sell": "1"}));
    assert_eq!(report["orders"], json!({"filled": 2}));
    assert_eq!(report["refusals"], json!({}));
    // The deposit, the adoption, the dividend, and each fill with its fee.
    assert_eq!(
        book,
        [
            "turn,time,currency,instrument,position,cash,reference_price,valuation_basis,equity",
            "5,1500000000,USD,,,1100,,,1100",
            "10,2000000000,USD,ACME,3,1100,9.99,midpoint,1129.97",
            "24,3000000000,USD,ACME,3,1104.5,9.99,midpoint,1134.47",
            "38,3001000000,USD,ACME,4,1094.48,10.01,midpoint,1134.52",
            "41,3001000000,USD,ACME,4,1094.47,10.01,midpoint,1134.51",
            "61,5001000000,USD,ACME,3,1104.97,10.51,midpoint,1136.5",
            "64,5001000000,USD,ACME,3,1104.96,10.51,midpoint,1136.49",
        ]
    );

    // Replayed from its own journal, the run ends in the same book.
    block_on(finished.verify(Verify {
        node: &setup,
        strategies: || vec![(StrategyTag(1), Trader)],
        detectors: &[],
        runtime: &runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap();
    let (node, _) = block_on(setup.replay(
        &mut finished.journal,
        vec![(StrategyTag(1), Trader)],
        &[],
        &runtime(),
        id(),
        id(),
        RestoreFrom::Genesis,
    ))
    .unwrap();
    let scope = orders::Scope::new("V1", "A1").unwrap();
    let (cash, held) = node.read(|state| {
        let views = state.get().views();
        let portfolio = views.portfolio.get();
        let book = portfolio.book(&scope).unwrap();
        let acme = InstrumentId::new("ACME").unwrap();
        (book.cash()[0].amount(), book.position(&acme).unwrap().quantity())
    });
    assert_eq!(cash, Decimal::from_str_exact("1104.96").unwrap());
    assert_eq!(held, Decimal::from(3));
}

/// Pins the cash check sentences in “When sale proceeds may be spent” in `docs/architecture.md`.
/// A later buy can spend each fill's proceeds from the booking turn. It can never spend
/// the proceeds of the working remainder.
#[test]
fn a_buy_can_spend_only_the_booked_part_of_a_sell() {
    let mut setup = bound(setup());
    setup.settings.portfolio["books"][0]["opening_cash"][0]["amount"] = json!("0");
    let mut recording = read_recording(&fixture("accounting")).unwrap();
    recording.accounting.movements = None;
    let mut settings = settings(&["ACME"]);
    settings.fees.per_unit = Decimal::ZERO;
    // Leave the very next turn to the sell's order notification.
    settings.fees.timing = backtest::FeeTimingSettings::After(100);

    // Only the last bid reaches the sell limit. Its size determines how much fills.
    for (filled, buy, status, expected) in [
        (2, 2, "filled", Ok(())),
        (1, 2, "partial", Err("cash_limit")),
        (1, 1, "partial", Ok(())),
    ] {
        let backtest::Event::Quote(last) = &mut recording.events.last_mut().unwrap().event else {
            panic!("expected a closing quote")
        };
        let (_, bid_size) = last.bid.as_mut().unwrap();
        let quantity = Quantity::from_decimal(Decimal::from(filled)).unwrap();
        *bid_size = quantity;
        let mut finished = run_of(&recording, &setup, &settings, SellThenBuy { buy }).unwrap();
        assert_eq!(finished.not_applied, 0);
        let turns = turns_of(&mut finished.journal);
        let mut booked = None;
        let mut buys = Vec::new();
        for (index, turn) in turns.iter().enumerate() {
            for output in turn.outputs() {
                match output.payload() {
                    OutputData::Fact(Fact::Portfolio(change)) if change.side == OrderSide::Sell => {
                        assert_eq!(change.filled, quantity);
                        assert_eq!(
                            change.cash.amount(),
                            Decimal::new(1050, 2) * Decimal::from(filled)
                        );
                        booked = Some(index);
                    }
                    OutputData::Fact(Fact::RiskRefused {
                        client_order_id,
                        refusal,
                        ..
                    }) => {
                        buys.push((index, client_order_id.as_str(), Err(refusal.check.code())));
                    }
                    OutputData::Command(CommandData::Place {
                        client_order_id,
                        side: OrderSide::Buy,
                        ..
                    }) => {
                        buys.push((index, client_order_id.as_str(), Ok(())));
                    }
                    _ => {}
                }
            }
        }
        let booked = booked.expect("sell booked");
        let [(before, id, result), after] = buys.as_slice() else {
            panic!("expected two buy decisions, got {buys:?}")
        };
        assert!(*before < booked);
        assert_eq!((*id, *result), ("working", Err("cash_limit")));
        assert_eq!(
            *after,
            (booked + 1, status, expected),
            "filled {filled}, buy {buy}"
        );
    }
}

#[test]
fn a_repeat_of_the_run_writes_the_same_bytes() {
    let setup = bound(setup());
    let mut first = try_run("accounting", &setup, &settings(&["ACME"])).unwrap();
    let mut second = try_run("accounting", &setup, &settings(&["ACME"])).unwrap();
    assert_eq!(bytes_of(&mut first.journal), bytes_of(&mut second.journal));
    assert_eq!(first.state, second.state);
}

#[test]
fn a_movement_dated_outside_the_recording_refuses_the_run() {
    let setup = bound(setup());
    let dated = |id: &str, at: &str| format!("{id},deposit,USD,1,1970-01-01T00:00:{at}Z,statement#{id}");
    let early = failed(try_files(
        Some(&dated("early", "00.999999999")),
        None,
        &setup,
        &settings(&["ACME"]),
    ));
    assert!(
        matches!(&early, AccountingFilesError::BeforeStart { id } if id == "early"),
        "{early:?}"
    );
    // The last quote is at 5 s.
    let late = failed(try_files(
        Some(&dated("late", "05.000000001")),
        None,
        &setup,
        &settings(&["ACME"]),
    ));
    assert!(
        matches!(&late, AccountingFilesError::AfterEnd { id } if id == "late"),
        "{late:?}"
    );
}

#[test]
fn movements_are_taken_from_the_start_to_the_last_event_and_at_one_instant_in_file_order() {
    let setup = bound(setup());
    // A withdrawal of more than was there before the deposit of its instant, and a deposit at
    // the start and at the last event.
    let movements = "last,deposit,USD,4,1970-01-01T00:00:05Z,s#1
first,deposit,USD,1,1970-01-01T00:00:01Z,s#2
second,deposit,USD,2,1970-01-01T00:00:01.5Z,s#3
third,withdrawal,USD,-3,1970-01-01T00:00:01.5Z,s#4";
    let mut bound_to_withdraw = setup;
    bound_to_withdraw.settings.portfolio["books"][0]["accounting_sources"][1]["kinds"] =
        json!(["deposit", "withdrawal"]);
    let mut finished = try_files(Some(movements), None, &bound_to_withdraw, &settings(&["ACME"])).unwrap();
    let taken: Vec<_> = turns_of(&mut finished.journal)
        .iter()
        .filter_map(|turn| match &turn.input().payload().0 {
            Input::Accounting(AccountingInput::Movement(movement)) => {
                Some((turn.input().now().unix_nanos(), movement.id().as_str().to_owned()))
            }
            _ => None,
        })
        .collect();
    let at = |nanos: i64, id: &str| (nanos, id.to_owned());
    assert_eq!(
        taken,
        [
            at(SECOND, "first"),
            at(3 * SECOND / 2, "second"),
            at(3 * SECOND / 2, "third"),
            at(5 * SECOND, "last")
        ]
    );
    assert_eq!(accounting_refusals(&mut finished.journal), 0);
}

#[test]
fn accounting_files_with_no_accounting_settings_refuse_the_run() {
    let setup = bound(setup());
    let mut without = settings(&["ACME"]);
    without.accounting = None;
    let refused = failed(try_run("accounting", &setup, &without));
    assert!(matches!(refused, AccountingFilesError::NoSettings));
}

#[test]
fn a_book_that_does_not_bind_the_source_refuses_either_file() {
    // The book of `setup` binds the venue's fees only.
    let adoptions = failed(try_files(
        None,
        Some("holding-1,ACME,2,9.50,1"),
        &setup(),
        &settings(&["ACME"]),
    ));
    assert!(
        matches!(
            adoptions,
            AccountingFilesError::Adoptions(AdoptionsStartError::NotBound)
        ),
        "{adoptions:?}"
    );
    let movements = failed(try_files(
        Some("dep-1,deposit,USD,100,1970-01-01T00:00:01.5Z,s#1"),
        None,
        &setup(),
        &settings(&["ACME"]),
    ));
    assert!(
        matches!(
            movements,
            AccountingFilesError::Movements(ReadError::Start(StartError::NotBound))
        ),
        "{movements:?}"
    );
    assert_eq!(
        movements.to_string(),
        "movements.csv: portfolio.books must bind backtest.accounting.source for a cash movement or a conversion"
    );
}

#[test]
fn a_movement_the_book_refuses_fails_the_run() {
    // The reader asks for a source bound for some cash kind; the book checks each row's.
    let mut setup = bound(setup());
    setup.settings.portfolio["books"][0]["accounting_sources"][1]["kinds"] = json!(["adoption", "deposit"]);
    let refused = failed(try_run("accounting", &setup, &settings(&["ACME"])));
    assert!(
        matches!(
            &refused,
            AccountingFilesError::MovementNotTaken { id, reason: "accounting_evidence_missing" }
                if id == "div-1"
        ),
        "{refused:?}"
    );
}

#[test]
fn an_adoption_the_book_refuses_fails_the_run() {
    // Strategy 2 is not registered.
    let refused = failed(try_files(
        None,
        Some("holding-1,ACME,2,9.50,2"),
        &bound(setup()),
        &settings(&["ACME"]),
    ));
    assert!(
        matches!(
            &refused,
            AccountingFilesError::AdoptionNotTaken { evidence, reason: "strategy_scope" }
                if evidence == "holding-1#1"
        ),
        "{refused:?}"
    );
}

#[test]
fn adoptions_left_undelivered_fail_the_run() {
    // ZETA never has a quote, so the start-up hold cannot be released.
    let refused = failed(try_files(
        None,
        Some("holding-1,ACME,2,9.50,1"),
        &bound(pair_setup("USD")),
        &settings(&["ACME", "ZETA"]),
    ));
    assert!(
        matches!(refused, AccountingFilesError::AdoptionsUndelivered { count: 1 }),
        "{refused:?}"
    );
}

#[test]
fn a_movement_in_a_turn_that_is_not_applied_fails_the_run() {
    // Movements and fees share the book's accounting capacity, here of one.
    let mut setup = bound(setup());
    setup.settings.portfolio["accounting_capacity"] = json!(1);
    setup.settings.portfolio["waiting_fee_capacity"] = json!(1);
    let refused = failed(try_run("accounting", &setup, &settings(&["ACME"])));
    assert!(
        matches!(
            &refused,
            AccountingFilesError::MovementNotTaken { id, reason: "turn_failed" } if id == "div-1"
        ),
        "{refused:?}"
    );
}

/// The settings are read only for the files; that a run without them writes the bytes it wrote
/// before the files existed is what the golden test shows.
#[test]
fn the_accounting_settings_alone_change_nothing() {
    let setup = bound(setup());
    let mut with = try_run("run", &setup, &settings(&["ACME"])).unwrap();
    let mut without = try_run("run", &setup, &run_settings()).unwrap();
    assert_eq!(bytes_of(&mut with.journal), bytes_of(&mut without.journal));
}

/// The run reconciles at 2 s and the report arrives 1 ms later. A deposit between the two is
/// after the report's cutoff, so the report does not agree and the release is refused; the run
/// tries again at the next quote, and the buy of that quote is never made. The one refusal is of
/// the sell at 5 s, which has nothing to sell.
#[test]
fn a_movement_while_the_start_up_report_is_awaited_delays_the_release() {
    let movements = "dep-1,deposit,USD,100,1970-01-01T00:00:02.0005Z,s#1";
    let mut finished = try_files(Some(movements), None, &bound(setup()), &settings(&["ACME"])).unwrap();
    let (_, results) = reports(&mut finished.journal);
    assert_eq!(results, ["Unaligned", "Agreed"]);
    let (report, _) = reported(&mut finished);
    assert_eq!(report["orders"], json!({}));
    assert_eq!(report["refusals"], json!({"risk_refused": 1}));
    assert_eq!(report["currencies"][0]["ending_cash"], "1100");
}

/// ZETA settles in a currency the book has no opening cash in, and is only adopted.
#[test]
fn a_position_adopted_in_a_currency_without_opening_cash_is_reported() {
    let mut setup = bound(pair_setup("EUR"));
    setup.settings.portfolio["books"][0]["opening_cash"]
        .as_array_mut()
        .unwrap()
        .pop();
    let mut finished = try_run("accounting_pair", &setup, &settings(&["ACME", "ZETA"])).unwrap();
    assert_eq!(finished.not_applied, 0);
    let (report, book) = reported(&mut finished);
    let eur = &report["currencies"][1];
    assert_eq!(eur["currency"], "EUR", "{report}");
    assert_eq!(eur["opening_cash"], "0");
    assert_eq!(eur["ending_cash"], "0");
    // Two units that cost 19.00 each, at the last midpoint of 19.98.
    assert_eq!(eur["unrealized_profit"], "1.96");
    assert_eq!(eur["ending_equity"], "39.96");
    assert!(book.iter().any(|row| row.contains(",EUR,ZETA,2,0,")), "{book:?}");
}

/// ZETA is adopted and ACME is bought and sold, so that one position is open at the end and two
/// instruments were booked: the summary names the position.
#[test]
fn an_adopted_instrument_counts_as_booked_in_the_summary() {
    let setup = bound(pair_setup("USD"));
    let mut finished = try_run("accounting_pair", &setup, &settings(&["ACME", "ZETA"])).unwrap();
    assert_eq!(finished.not_applied, 0);
    let (report, _) = reported(&mut finished);
    let positions = &report["currencies"][0]["positions"];
    assert_eq!(positions.as_array().unwrap().len(), 1, "{positions}");
    assert_eq!(positions[0]["instrument"], "ZETA");
    assert_eq!(positions[0]["quantity"], "2");
}

/// One conversion of 100 dollars into 90 euros at 1.5 s, before the first quote.
const CONVERSION: (&str, &str, &str) = (
    "movements.csv",
    "id,kind,currency,amount,effective_at,evidence,counter_currency,counter_amount",
    "fx-1,conversion,USD,-100,1970-01-01T00:00:01.5Z,s#1,EUR,90",
);

/// `setup` with euros beside the dollars, and the accounting source bound for `kinds`.
fn with_euros(kinds: &[&str]) -> NodeSetup {
    let mut setup = bound(setup());
    let book = &mut setup.settings.portfolio["books"][0];
    book["opening_cash"]
        .as_array_mut()
        .unwrap()
        .push(json!({"currency": "EUR", "scale": 2, "amount": "500"}));
    book["limits"]["currencies"] = json!(2);
    book["accounting_sources"][1]["kinds"] = json!(kinds);
    setup
}

#[test]
fn a_conversion_row_changes_both_balances_of_the_report() {
    let setup = with_euros(&["conversion"]);
    let mut finished = try_written(&[CONVERSION], &setup, &settings(&["ACME"])).unwrap();
    assert_eq!(finished.not_applied, 0);
    assert_eq!(accounting_refusals(&mut finished.journal), 0);
    let (report, _) = reported(&mut finished);
    let of = |code: &str| {
        report["currencies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|currency| currency["currency"] == code)
            .unwrap()
            .clone()
    };
    // 1000 - 100, then the buy at 10.02 and the sale at 10.50, each with a fee of 0.01.
    assert_eq!(of("USD")["ending_cash"], "900.46");
    assert_eq!(of("EUR")["ending_cash"], "590");
    // What was converted out counts as a fall of that currency's equity, with the 0.03 the buy lost
    // at the mark and in fees.
    assert_eq!(of("USD")["max_drawdown"], "100.03");
    assert_eq!(of("EUR")["max_drawdown"], "0");
}

#[test]
fn a_conversion_the_book_refuses_fails_the_run() {
    let setup = with_euros(&["deposit"]);
    let refused = failed(try_written(&[CONVERSION], &setup, &settings(&["ACME"])));
    assert!(
        matches!(
            &refused,
            AccountingFilesError::MovementNotTaken { id, reason: "accounting_evidence_missing" }
                if id == "fx-1"
        ),
        "{refused:?}"
    );
}

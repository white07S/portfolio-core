//! A run over a recording of two instruments of one account, in one currency: each has an order
//! that fills at its own instrument's prices, and the report values both positions.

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

use backtest::{
    Backtest, DriverError, Finished, NodeSetup, RunSettings, Verify, read_recording, report, run,
};
use contracts::{ClientOrderId, OrderSide};
use data_engine::Value;
use ids::{ExecutionPhase, PhaseId, SessionId, StrategyTag};
use journal::MemoryStore;
use money::Quantity;
use node_runtime::RestoreFrom;
use rust_decimal::Decimal;
use serde_json::json;
use sim_venue::Script;
use strategy_engine::{Context as Called, Emitter, Event, Proposal, Strategy, StrategyFault};

#[allow(dead_code, reason = "the setup is shared with tests that use more of it")]
mod common;

use common::*;

/// The run settings' latency, which a booking waits for the venue's report.
const LATENCY: i64 = 1_000_000;

/// Buys one of the instrument whose quote has a bid of exactly 10.00 or 20.00: ACME at its ask,
/// so it fills at once, and ZETA at its bid, below the ask, so a buy rests; sells ZETA at a bid
/// of 19.90.
struct Buyer;

impl Strategy for Buyer {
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
        let id = match bid.to_decimal().to_string().as_str() {
            "10.00" | "10" => "buy-acme",
            "20.00" | "20" => "buy-zeta",
            "19.90" | "19.9" => "sell-zeta",
            _ => return Ok(()),
        };
        out.place(Proposal {
            client_order_id: ClientOrderId::new(id).unwrap(),
            account: orders::Scope::new("V1", "A1").unwrap(),
            instrument: quote.header.instrument,
            side: if id == "sell-zeta" {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            },
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            limit: if id == "buy-acme" { ask } else { bid },
            phase: PhaseId {
                session: SessionId::new(1),
                occurrence: 1,
                phase: ExecutionPhase::Continuous,
            },
            deadline: clock::Timestamp::from_unix_nanos(8 * SECOND),
        })?;
        Ok(())
    }
}

/// The one-instrument setup with a second instrument, ZETA, settled in `currency`.
fn pair_setup(currency: &str) -> NodeSetup {
    let mut setup = setup();
    let settings = &mut setup.settings;
    settings.data["capacity"] = json!({"instruments": 2, "revisions": 1, "streams": 2});
    settings.data["streams"].as_array_mut().unwrap().push(json!({
        "source": 1, "instrument": "ZETA", "revision": 1, "kind": "quote",
        "continuity": "ingress_counter", "generation": 1, "baseline_sequence": 0,
        "venue": "V1", "max_age": 20 * SECOND,
        "bounds": {"min_price": "1", "max_price": "1000", "max_quantity": "1000"}
    }));
    settings.data["references"]
        .as_array_mut()
        .unwrap()
        .push(json!({"instrument": "ZETA", "source": 1, "field": "midpoint"}));
    settings.strategy["registrations"][0]["instruments"] = json!(["ACME", "ZETA"]);
    settings.risk["policies"][0]["instruments"] = json!(["ACME", "ZETA"]);
    if currency != "USD" {
        let policy = &mut settings.risk["policies"][0];
        let amount = |amount: &str| json!({"currency": currency, "scale": 2, "amount": amount});
        policy["max_order_notional"]
            .as_array_mut()
            .unwrap()
            .push(amount("500"));
        policy["period"]["notional"]
            .as_array_mut()
            .unwrap()
            .push(amount("5000"));
        policy["max_exposure"]["notional"]
            .as_array_mut()
            .unwrap()
            .push(amount("5000"));
        let book = &mut settings.portfolio["books"][0];
        book["opening_cash"].as_array_mut().unwrap().push(amount("1000"));
        book["limits"]["currencies"] = json!(2);
    }
    setup.definitions[0].instruments.push(
        serde_json::from_value(json!({
            "id": "ZETA", "tick": "0.01", "lot": "1", "min_notional": "0", "currency": currency,
            "scale": 2, "any_price_sign": false, "ticks": "0:0.01"
        }))
        .unwrap(),
    );
    setup
        .calendar
        .listings
        .push(serde_json::from_value(json!({"venue": "V1", "instrument": "ZETA", "session": 1})).unwrap());
    setup
}

fn pair_settings(instruments: &[&str]) -> RunSettings {
    let mut settings = run_settings();
    settings.instruments = instruments.iter().map(|name| (*name).to_owned()).collect();
    settings
}

fn try_run(
    fixture: &str,
    setup: &NodeSetup,
    settings: &RunSettings,
) -> Result<Finished<MemoryStore>, DriverError> {
    let recording = read_recording(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(fixture),
    )
    .unwrap();
    block_on(run(Backtest {
        recording: &recording,
        node: setup,
        settings,
        script: Script::new(),
        strategies: vec![(StrategyTag(1), Buyer)],
        detectors: &[],
        journal: store(setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
}

/// Runs the pair, replays it from genesis and from a snapshot and again from the setup, and
/// writes its report; the files are read by name.
struct Written {
    directory: tempfile::TempDir,
}

impl Written {
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.directory.path().join(name)).unwrap()
    }
}

fn run_pair(fixture: &str, setup: &NodeSetup, settings: &RunSettings) -> Written {
    let mut finished = try_run(fixture, setup, settings).unwrap();
    assert_eq!(finished.not_applied, 0);

    block_on(finished.verify(Verify {
        node: setup,
        strategies: || vec![(StrategyTag(1), Buyer)],
        detectors: &[],
        runtime: &runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap();
    block_on(setup.replay(
        &mut finished.journal,
        vec![(StrategyTag(1), Buyer)],
        &[],
        &runtime(),
        id(),
        id(),
        RestoreFrom::Genesis,
    ))
    .unwrap();

    let made = block_on(report(&mut finished.journal, runtime().limits)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    made.write(directory.path()).unwrap();
    Written { directory }
}

#[test]
fn two_instruments_fill_at_their_own_prices_and_the_report_values_both() {
    let written = run_pair("pair", &pair_setup("USD"), &pair_settings(&["ACME", "ZETA"]));

    // ACME fills at its ask on arrival. ZETA's order rests from 4 s at its bid of 20.00 across
    // ACME's quote at 5 s, whose ask of 10.52 is marketable for it, and fills at its own
    // instrument's next quote, at 6 s, and at that ask.
    let fills: Vec<Vec<String>> = written
        .read("fills.csv")
        .lines()
        .skip(1)
        .map(|line| line.split(',').map(str::to_owned).collect())
        .collect();
    let at = |row: &[String]| (row[1].clone(), row[2].clone(), row[5].clone(), row[8].clone());
    assert_eq!(
        fills.iter().map(|row| at(row)).collect::<Vec<_>>(),
        [
            (
                "buy-acme".to_owned(),
                "ACME".to_owned(),
                "10.02".to_owned(),
                "0.01".to_owned()
            ),
            (
                "buy-zeta".to_owned(),
                "ZETA".to_owned(),
                "20".to_owned(),
                "0.01".to_owned()
            ),
        ]
    );

    // Cash: 1000 - 10.02 - 20 - 2 * 0.01. After the last booking, the fee at 6 s plus the latency, the midpoints
    // were 10.51 and 19.98: each position has its own row and price, and the cash and equity of
    // the currency repeat, 969.96 + 10.51 + 19.98.
    let book = written.read("book.csv");
    let rows: Vec<&str> = book.lines().collect();
    let last = &rows[rows.len() - 2..];
    assert!(
        last[0].ends_with(",USD,ACME,1,969.96,10.51,midpoint,1000.45"),
        "{}",
        last[0]
    );
    assert!(
        last[1].ends_with(",USD,ZETA,1,969.96,19.98,midpoint,1000.45"),
        "{}",
        last[1]
    );

    let summary: serde_json::Value = serde_json::from_str(&written.read("summary.json")).unwrap();
    assert_eq!(summary["orders"], json!({"filled": 2}));
    let usd = &summary["currencies"][0];
    assert_eq!(usd["ending_cash"], "969.96");
    assert_eq!(usd["filled_quantity"], json!({"buy": "2", "sell": "0"}));
    assert_eq!(usd["filled_notional"], json!({"buy": "30.02", "sell": "0"}));
    assert_eq!(usd["unrealized_profit"], "0.47");
    assert_eq!(usd["ending_equity"], "1000.45");
    assert_eq!(usd["valued_at"], 6 * SECOND + LATENCY);
    assert_eq!(usd["valuation_basis"], "midpoint");
    assert_eq!(
        usd["positions"],
        json!([
            {"instrument": "ACME", "quantity": "1", "unrealized_profit": "0.49",
             "valued_at": 6 * SECOND + LATENCY, "valuation_basis": "midpoint"},
            {"instrument": "ZETA", "quantity": "1", "unrealized_profit": "-0.02",
             "valued_at": 6 * SECOND + LATENCY, "valuation_basis": "midpoint"}
        ])
    );
}

#[test]
fn instruments_in_two_currencies_are_booked_and_summarised_apart() {
    let written = run_pair("pair", &pair_setup("EUR"), &pair_settings(&["ACME", "ZETA"]));

    let fills = written.read("fills.csv");
    let currencies: Vec<&str> = fills
        .lines()
        .skip(1)
        .map(|line| line.split(',').nth(8).unwrap())
        .collect();
    assert_eq!(currencies.len(), 2);
    let summary: serde_json::Value = serde_json::from_str(&written.read("summary.json")).unwrap();
    let by_currency = |code: &str| {
        summary["currencies"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["currency"] == code)
            .unwrap_or_else(|| panic!("no {code} in {summary}"))
            .clone()
    };
    let (usd, eur) = (by_currency("USD"), by_currency("EUR"));
    assert_eq!(usd["filled_notional"], json!({"buy": "10.02", "sell": "0"}));
    assert_eq!(eur["filled_notional"], json!({"buy": "20", "sell": "0"}));
    assert_eq!(usd["ending_cash"], "989.97");
    assert_eq!(eur["ending_cash"], "979.99");
    // Each currency holds one position, and each names its instrument in the book.
    assert_eq!(usd["valued_at"], 6 * SECOND + LATENCY);
    assert_eq!(eur["valued_at"], 6 * SECOND + LATENCY);
    let book = written.read("book.csv");
    assert!(book.lines().any(|line| line.contains(",USD,ACME,")), "{book}");
    assert!(book.lines().any(|line| line.contains(",EUR,ZETA,")), "{book}");
}

#[test]
fn a_run_of_the_pair_written_twice_gives_the_same_bytes() {
    let (setup, settings) = (pair_setup("USD"), pair_settings(&["ACME", "ZETA"]));
    let (first, second) = (
        run_pair("pair", &setup, &settings),
        run_pair("pair", &setup, &settings),
    );
    for name in ["orders.csv", "fills.csv", "book.csv", "summary.json"] {
        assert_eq!(first.read(name), second.read(name), "{name}");
    }
}

#[test]
fn a_run_of_one_instrument_with_one_open_position_lists_no_positions() {
    // ZETA's order is refused by a venue that does not trade it.
    let written = run_pair("pair", &pair_setup("USD"), &pair_settings(&["ACME"]));
    let summary: serde_json::Value = serde_json::from_str(&written.read("summary.json")).unwrap();
    let usd = &summary["currencies"][0];
    assert!(usd["ending_equity"].is_string(), "{usd}");
    assert!(usd.get("positions").is_none(), "{usd}");
}

#[test]
fn a_summary_of_several_instruments_names_the_one_position_left_open() {
    // ZETA is bought at 6 s and sold at 7 s: one position is open at the end, ACME's, and the
    // figures of the currency span both instruments.
    let written = run_pair(
        "pair_closed",
        &pair_setup("USD"),
        &pair_settings(&["ACME", "ZETA"]),
    );
    let summary: serde_json::Value = serde_json::from_str(&written.read("summary.json")).unwrap();
    let usd = &summary["currencies"][0];
    assert_eq!(usd["filled_quantity"], json!({"buy": "2", "sell": "1"}));
    assert_eq!(usd["ending_cash"], "989.85");
    assert_eq!(
        usd["positions"],
        json!([{"instrument": "ACME", "quantity": "1", "unrealized_profit": "0.49",
                "valued_at": 7 * SECOND + LATENCY, "valuation_basis": "midpoint"}])
    );
}

#[test]
fn the_settings_name_the_instruments_in_a_list_of_distinct_ones() {
    let old = json!({
        "start": SECOND, "instrument": "ACME", "participation": "1",
        "fees": {"per_unit": "0.01", "rate": "0", "minimum": "0", "timing": "with_fill"},
        "latency": 1_000_000, "operator": 1, "operator_source": 6, "venue_source": 7, "fee_source": 8
    });
    assert!(serde_json::from_value::<RunSettings>(old).is_err());

    let setup = pair_setup("USD");
    for names in [&[][..], &["ACME", "ACME"][..]] {
        let refused = try_run("pair", &setup, &pair_settings(names)).err();
        assert!(
            matches!(refused, Some(DriverError::Setup(_))),
            "{names:?}: {refused:?}"
        );
    }
}

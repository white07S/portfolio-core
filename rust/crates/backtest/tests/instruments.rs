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

use backtest::{Backtest, NodeSetup, Verify, read_recording, report, run};
use contracts::{ClientOrderId, OrderSide};
use data_engine::Value;
use ids::{ExecutionPhase, PhaseId, SessionId, StrategyTag};
use money::Quantity;
use node_runtime::RestoreFrom;
use rust_decimal::Decimal;
use serde_json::json;
use sim_venue::Script;
use strategy_engine::{Context as Called, Emitter, Event, Proposal, Strategy, StrategyFault};

#[allow(dead_code, reason = "the setup is shared with tests that use more of it")]
mod common;

use common::*;

/// Buys one of the instrument whose quote has a bid of exactly 10.00 or 20.00, at its ask.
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
            _ => return Ok(()),
        };
        out.place(Proposal {
            client_order_id: ClientOrderId::new(id).unwrap(),
            account: orders::Scope::new("V1", "A1").unwrap(),
            instrument: quote.header.instrument,
            side: OrderSide::Buy,
            quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
            limit: ask,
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

/// The one-instrument setup with a second instrument, ZETA, in the same currency.
fn pair_setup() -> NodeSetup {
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
    setup.definitions[0].instruments.push(
        serde_json::from_value(json!({
            "id": "ZETA", "tick": "0.01", "lot": "1", "min_notional": "0", "currency": "USD",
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

#[test]
fn two_instruments_fill_at_their_own_prices_and_the_report_values_both() {
    let setup = pair_setup();
    let mut settings = run_settings();
    settings.instruments = vec!["ACME".to_owned(), "ZETA".to_owned()];
    let recording =
        read_recording(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pair")).unwrap();
    let mut finished = block_on(run(Backtest {
        recording: &recording,
        node: &setup,
        settings: &settings,
        script: Script::new(),
        strategies: vec![(StrategyTag(1), Buyer)],
        detectors: &[],
        journal: store(&setup),
        runtime: runtime(),
        strategy_id: id(),
        build_id: id(),
    }))
    .unwrap();
    assert_eq!(finished.not_applied, 0);

    // Replay: from genesis and from a snapshot, and from the manifest alone.
    block_on(finished.verify(Verify {
        node: &setup,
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
    let read = |name: &str| std::fs::read_to_string(directory.path().join(name)).unwrap();

    let fills: Vec<Vec<String>> = read("fills.csv")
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
                "20.04".to_owned(),
                "0.01".to_owned()
            ),
        ]
    );

    // Cash: 1000 - 10.02 - 20.04 - 2 * 0.01. After the last booking, the fee at 4 s, the
    // midpoints were 10.01 and 20.02: each position has its own row and price, and the cash
    // and equity of the currency repeat, 969.92 + 10.01 + 20.02.
    let book = read("book.csv");
    let rows: Vec<&str> = book.lines().collect();
    let last = &rows[rows.len() - 2..];
    assert!(
        last[0].ends_with(",USD,ACME,1,969.92,10.01,midpoint,999.95"),
        "{}",
        last[0]
    );
    assert!(
        last[1].ends_with(",USD,ZETA,1,969.92,20.02,midpoint,999.95"),
        "{}",
        last[1]
    );

    let summary: serde_json::Value = serde_json::from_str(&read("summary.json")).unwrap();
    assert_eq!(summary["orders"], json!({"filled": 2}));
    let usd = &summary["currencies"][0];
    assert_eq!(usd["ending_cash"], "969.92");
    assert_eq!(usd["filled_notional"], json!({"buy": "30.06", "sell": "0"}));
    assert_eq!(usd["unrealized_profit"], "1.47");
    assert_eq!(usd["ending_equity"], "1001.45");
    assert_eq!(usd["valued_at"], 5 * SECOND);
    assert_eq!(usd["valuation_basis"], "midpoint");
    assert_eq!(
        usd["positions"],
        json!([
            {"instrument": "ACME", "quantity": "1", "unrealized_profit": "0.49",
             "valued_at": 5 * SECOND, "valuation_basis": "midpoint"},
            {"instrument": "ZETA", "quantity": "1", "unrealized_profit": "0.98",
             "valued_at": 5 * SECOND, "valuation_basis": "midpoint"}
        ])
    );
}

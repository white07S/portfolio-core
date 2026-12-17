//! Replay acceptance of the engine chain. Each trace runs the production chain under the commit
//! runner with fake ports, takes a snapshot on its way, and is then restarted twice: from that
//! snapshot and from genesis alone. Each restore checks the turns it replays against what the
//! engines decide again, must reach the live state byte for byte, and both must go on alike. The
//! harness also requires that no turn allocates.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::result_large_err,
    reason = "tests fail by panicking and use small invented numbers"
)]

#[path = "../../node/tests/chain/mod.rs"]
mod chain;
mod harness;

use chain::common::{self, account, instrument};
use chain::{BAR_GRACE_MS, BAR_MS, BARS, GRACE_MS, Setup, data, ms, usd};
use contracts::ClientOrderId;
use controls_engine::{DecisionCode, Reason as HoldReason, SOURCE_DIVERGENCE, TradingState};
use data_engine::{BarInterval, Observation, Value};
use harness::{
    AUCTION_NOW, BUY_NOW, FEED, Process, REOPENED_NOW, SELL_NOW, commands, filled, filled_of, run,
};
use market_data::{Bar, Quote, SourceTag};
use money::Size;
use node::{
    AccountingInput, Approval, Code, CommandData, Engine, Fact, Input, MarketData, OutputData, Reason, Scope,
    VenueFact,
};
use node_runtime::{Dispatched, RestoreFrom, SendResult, Transport};
use orders::{CommandOutcome, OrderEvent, Status};
use portfolio::{AdoptedLot, Adoption, Balance, CashMovement, ExecutionFee, MovementKind};
use risk_engine::RiskScope;
use rust_decimal::Decimal;

type Outputs = Vec<OutputData<CommandData>>;

/// Restart the process that `history` leaves behind from its snapshot and from genesis, and let
/// both go on with `tail`.
fn accepted(history: impl Fn() -> Process, tail: impl Fn(&mut Process) -> Outputs) {
    let [snapshot, genesis] = [RestoreFrom::LatestSnapshot, RestoreFrom::Genesis].map(|from| {
        let live = history();
        let state = live.document();
        let mut process = live.restart(from);
        assert_eq!(process.document(), state, "{from:?}");
        let mut released = process.drain();
        released.extend(tail(&mut process));
        (released, process.document())
    });
    assert_eq!(snapshot.0, genesis.0);
    assert_eq!(snapshot.1, genesis.1);
}

fn facts(outputs: &Outputs) -> impl Iterator<Item = &Fact> {
    outputs.iter().filter_map(|output| match output {
        OutputData::Fact(fact) => Some(fact),
        OutputData::Command(_)
        | OutputData::Notice(_)
        | OutputData::StrategyRecord(_)
        | OutputData::HoldRequest(_) => None,
    })
}

fn decided(outputs: &Outputs, code: DecisionCode) -> bool {
    facts(outputs).any(|fact| matches!(fact, Fact::Evidence(evidence) if evidence.decision == code))
}

/// Whether data asked controls to halt ACME for missing records.
fn asked_for_a_gap_halt(outputs: &Outputs) -> bool {
    outputs.iter().any(|output| {
        matches!(output, OutputData::HoldRequest(request)
            if request.source == Engine::Data
                && request.scope == Scope::Instrument(instrument("ACME"))
                && request.reason == Reason::Fault(Code::IngressGap))
    })
}

/// A bar of the stream of `source` that closes at `close` milliseconds.
fn bar(source: u16, sequence: u64, close: i64, price: &str) -> Observation {
    let at = close * 1_000_000;
    let price = data::price(price);
    let bar = Bar::new(
        data::header(source, at, at),
        data::at((close - BAR_MS) * 1_000_000),
        price,
        price,
        price,
        price,
        Size::ZERO,
    );
    data::record(Value::Bar(bar, BarInterval(1)), 1, sequence)
}

impl Process {
    fn snapshot(&mut self) {
        run(self.runner.store_snapshot()).unwrap();
    }

    /// One source's bar, delivered at its close, or now if that is later.
    fn bar(&mut self, source: u16, sequence: u64, close: i64, price: &str) -> Outputs {
        let observation = bar(source, sequence, close, price);
        let input = Input::Market(MarketData::Observation(observation));
        let at = self.clock.0.get().max(close);
        self.push_from(SourceTag::new(source), at, input);
        self.drain()
    }

    /// The agreeing bars of both sources.
    fn bars(&mut self, sequence: u64, close: i64) {
        for source in BARS {
            self.bar(source, sequence, close, "10");
        }
    }

    /// A quote of the second instrument, whose stream has its own sequence.
    fn other_quote(&mut self, sequence: u64, at: i64, bid: &str) -> Outputs {
        let nanos = at * 1_000_000;
        let header = market_data::Header::new(instrument("OTHER"), FEED, data::at(nanos), data::at(nanos));
        let quote = Quote::new(header, data::level(bid), data::level("10"));
        let observation = data::record(Value::Quote(quote), 7, sequence);
        self.step(at, Input::Market(MarketData::Observation(observation)))
    }

    fn trading_of(&self, name: &str) -> TradingState {
        self.runner.node().read(|state| {
            let controls = state.get().views().controls;
            controls.get().state_at(RiskScope::Instrument(instrument(name)))
        })
    }

    /// Let every timer due by `at` fire.
    fn pass(&mut self, at: i64) -> Outputs {
        self.clock.0.set(at);
        self.drain()
    }

    /// The first account's cash, applied fees and waiting fees.
    fn book(&self) -> [Decimal; 3] {
        self.runner.node().read(|state| {
            let views = state.get().views();
            let books = views.portfolio.get();
            let book = books.book(&account()).unwrap();
            [
                book.cash().iter().map(|cash| cash.amount()).sum(),
                book.applied_fees().iter().map(|fees| fees.amount()).sum(),
                book.waiting_amount(usd()).unwrap().amount(),
            ]
        })
    }
}

fn gapped() -> Process {
    let mut process = Process::active();
    // A source without sequences of its own, numbered at ingress, is an eligible reference.
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
    // One number of the ingress counter never arrives.
    process.quotes += 1;
    let gapped = process.quote(210, BUY_NOW);
    assert!(asked_for_a_gap_halt(&gapped), "{gapped:?}");
    assert_eq!(commands(&gapped), 0);
    assert_eq!(process.trading_of("ACME"), TradingState::Halted);
    process.snapshot();
    // A good tick afterwards does not clear the gap.
    assert_eq!(commands(&process.quote(220, BUY_NOW)), 0);
    process
}

#[test]
fn a_gap_in_unsequenced_data_holds_across_restarts() {
    accepted(gapped, |process| {
        let released = process.quote(400, BUY_NOW);
        assert_eq!(commands(&released), 0);
        released
    });
}

fn barred() -> Setup {
    Setup {
        sessions: true,
        bars: true,
        ..Setup::default()
    }
}

fn over_the_weekend() -> Process {
    let mut process = Process::activated(barred());
    for (sequence, close) in (1..).zip([500, 1_000, 1_500, 2_000, 2_500, 3_000]) {
        process.bars(sequence, close);
    }
    // Closed from 3000 to 6000: neither the quote nor the bars are missed.
    process.pass(5_900);
    assert!(process.holds().is_empty(), "{:?}", process.holds());
    assert_eq!(commands(&process.quote(5_900, BUY_NOW)), 0);
    // The last close before it is current until the next expected one.
    assert_eq!(commands(&process.quote(6_100, REOPENED_NOW)), 1);
    process.snapshot();
    // One source's next bar does not arrive.
    process.bar(BARS[0], 7, 6_500, "10");
    process.pass(6_500 + BAR_GRACE_MS - 1);
    assert!(process.holds().is_empty(), "{:?}", process.holds());
    let missed = process.pass(6_500 + BAR_GRACE_MS);
    assert!(asked_for_a_gap_halt(&missed), "{missed:?}");
    assert_eq!(process.trading_of("ACME"), TradingState::Halted);
    process
}

#[test]
fn a_weekend_is_no_gap_and_a_missed_bar_is_one() {
    accepted(over_the_weekend, |process| {
        let released = process.quote(6_800, REOPENED_NOW);
        assert_eq!(commands(&released), 0);
        released
    });
}

fn at_the_auction() -> Process {
    let mut process = Process::activated(Setup {
        sessions: true,
        ..Setup::default()
    });
    assert_eq!(commands(&process.quote(1_600, AUCTION_NOW)), 1);
    process.snapshot();
    // It is not sent before the cut-off at 2200, so it never is.
    process.clock.0.set(2_200);
    let held = process.dispatch();
    assert!(matches!(held, Dispatched::Held { .. }), "{held:?}");
    process.drain();
    assert_eq!(process.status("a"), Some(Status::NeverSent));
    let late = process.quote(2_200, AUCTION_NOW);
    assert_eq!(commands(&late), 0);
    assert!(decided(&late, DecisionCode::AuctionCutoff), "{late:?}");
    assert_eq!(process.sent(), 0);
    process
}

#[test]
fn an_order_past_the_auction_cut_off_is_neither_cleared_nor_sent() {
    accepted(at_the_auction, |process| {
        let released = process.quote(2_400, AUCTION_NOW);
        assert_eq!(commands(&released), 0);
        released
    });
}

/// The snapshot is taken while one side of a comparison waits for the other.
fn diverging() -> Process {
    let mut process = Process::activated(Setup {
        compared: true,
        ..barred()
    });
    process.bars(1, 500);
    assert_eq!(commands(&process.quote(520, BUY_NOW)), 1);
    process.bar(BARS[0], 2, 1_000, "10");
    process.snapshot();
    process
}

#[test]
fn a_divergence_between_restored_and_arriving_bars_halts_the_instrument() {
    // The restart halts the node; the finding is the instrument's own hold beside it.
    accepted(diverging, |process| {
        let released = process.bar(BARS[1], 2, 1_000, "11");
        assert!(
            facts(&released).any(|fact| matches!(fact, Fact::Finding(_))),
            "{released:?}"
        );
        assert!(process.holds().contains(&HoldReason::Finding(SOURCE_DIVERGENCE)));
        released
    });
    let mut live = diverging();
    live.bar(BARS[1], 2, 1_000, "11");
    assert_eq!(live.holds(), [HoldReason::Finding(SOURCE_DIVERGENCE)]);
    assert_eq!(commands(&live.quote(1_010, BUY_NOW)), 0);
}

fn fee(id: &str, execution: &str) -> Input {
    let fee = ExecutionFee::new(
        account(),
        ids::FeeId::new(id).unwrap(),
        ids::ExecutionId::new(execution).unwrap(),
        Balance::new(Decimal::ONE, usd()),
        ms(299),
        ids::EvidenceId::new("statement-1").unwrap(),
    )
    .unwrap();
    Input::Accounting(AccountingInput::Fee(fee))
}

fn deposit(id: &str) -> Input {
    let movement = CashMovement::new(
        account(),
        ids::MovementId::new(id).unwrap(),
        MovementKind::Deposit,
        Balance::new(Decimal::from(100), usd()),
        ms(299),
        ids::EvidenceId::new("statement-2").unwrap(),
    )
    .unwrap();
    Input::Accounting(AccountingInput::Movement(movement))
}

/// When the fee that waits from 300 is overdue.
const DUE: i64 = 300 + GRACE_MS;

fn waiting_for_a_fill() -> Process {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    process.step(201, filled("a", "exec-1", 201));
    process.quote(250, BUY_NOW);
    process.step(300, fee("fee-1", "exec-2"));
    process.step(310, deposit("deposit-1"));
    let booked = [Decimal::from(1_090), Decimal::ZERO, Decimal::ONE];
    assert_eq!(process.book(), booked);
    // The same fee and movement again change nothing.
    process.step(320, fee("fee-1", "exec-2"));
    process.step(321, deposit("deposit-1"));
    assert_eq!(process.book(), booked);
    process.snapshot();
    process
}

#[test]
fn a_waiting_fee_keeps_its_deadline_and_late_fills_and_fees_are_applied() {
    accepted(waiting_for_a_fill, |process| {
        let mut released = process.pass(DUE - 1);
        assert!(!process.holds().contains(&HoldReason::FeeOverdue));
        released.extend(process.pass(DUE));
        assert!(process.holds().contains(&HoldReason::FeeOverdue));
        released.extend(process.step(DUE + 10, filled("b", "exec-2", DUE + 10)));
        released.extend(process.step(DUE + 11, fee("fee-1", "exec-2")));
        // Booked once, and the halt stands until the account is reconciled.
        let booked = [Decimal::from(1_079), Decimal::ONE, Decimal::ZERO];
        assert_eq!(process.book(), booked);
        assert!(process.holds().contains(&HoldReason::FeeOverdue));
        // A late fee, first seen long after the restored ledger booked its fill, is debited at
        // once without waiting, and its redelivery is not debited again.
        let booked = [Decimal::from(1_078), Decimal::from(2), Decimal::ZERO];
        released.extend(process.step(DUE + 12, fee("fee-2", "exec-1")));
        assert_eq!(process.book(), booked);
        released.extend(process.step(DUE + 13, fee("fee-2", "exec-1")));
        assert_eq!(process.book(), booked);
        assert!(process.holds().contains(&HoldReason::FeeOverdue));
        released
    });
}

/// Long one of both instruments, then without a current price of the second.
fn unmarked() -> Process {
    let mut process = Process::activated(Setup {
        sessions: true,
        second: true,
        ..Setup::default()
    });
    process.other_quote(2, 150, "10");
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
    process.step(201, filled("a", "exec-1", 201));
    assert_eq!(commands(&process.other_quote(3, 210, BUY_NOW)), 1);
    process.step(211, filled_of("OTHER", "b", "exec-2", 211));
    // The second instrument's quote ages out: it alone halts.
    process.pass(600);
    assert_eq!(process.trading_of("OTHER"), TradingState::Halted);
    assert_eq!(process.trading(), TradingState::Active);
    // New exposure is refused on an unknown total, which leaves the node reducing only.
    assert_eq!(commands(&process.quote(600, BUY_NOW)), 0);
    assert_eq!(process.trading(), TradingState::ReduceOnly);
    process.snapshot();
    // A reduction of the marked instrument leaves the unknown contribution as it was.
    assert_eq!(commands(&process.quote(610, SELL_NOW)), 1);
    process
}

#[test]
fn an_unknown_aggregate_still_lets_a_reduction_through() {
    accepted(unmarked, |process| {
        let released = process.quote(700, BUY_NOW);
        assert_eq!(commands(&released), 0);
        released
    });
}

/// The snapshot is taken while the order waits; the approval and the fill follow it.
fn approved() -> Process {
    let mut process = Process::activated(Setup {
        each_order: true,
        ..Setup::default()
    });
    let asked = process.quote(200, BUY_NOW);
    assert_eq!(commands(&asked), 0);
    let request = facts(&asked)
        .find_map(|fact| {
            #[allow(clippy::wildcard_enum_match_arm, reason = "one fact is looked for")]
            match fact {
                Fact::Approval(request) => Some(*request),
                _ => None,
            }
        })
        .expect("an approval fact");
    process.snapshot();
    let approval = Approval {
        request_id: request.request_id,
        approved: true,
        scope: request.scope,
        principal: common::APPROVER,
        expires_at: ms(700),
    };
    assert_eq!(commands(&process.step(210, Input::Approval(approval))), 1);
    process.step(220, filled("a", "exec-1", 220));
    assert_eq!(process.status("a"), Some(Status::Filled));
    assert_eq!(process.reservations(), 0);
    process
}

#[test]
fn an_approved_and_filled_order_replays_without_being_sent_again() {
    accepted(approved, |process| {
        let mut released = process.pass(800);
        // The dispatcher is handed what the journal still owes, and must not send it.
        process.dispatch();
        released.extend(process.drain());
        assert_eq!(process.status("a"), Some(Status::Filled));
        assert_eq!(process.sent(), 0);
        released
    });
}

fn unanswered() -> Process {
    let mut process = Process::active();
    process.quote(200, BUY_NOW);
    let Dispatched::Sent { record } = process.dispatch() else {
        panic!("eligible")
    };
    process.snapshot();
    let transport = Transport::Called(CommandOutcome::Unknown);
    let result = SendResult { record, transport };
    process.runner.release_mut().port_mut().results.push_back(result);
    process.dispatch();
    process.drain();
    assert_eq!(process.status("a"), Some(Status::PendingNew));
    process
}

#[test]
fn a_send_of_unknown_outcome_is_reconciled_after_a_restart_and_not_repeated() {
    accepted(unanswered, |process| {
        process.dispatch();
        let mut released = process.drain();
        assert_eq!(process.dispatch(), Dispatched::Idle);
        assert_eq!(process.reservations(), 1);
        // The venue answers about the order, then its report has it working.
        let at = process.clock.0.get() + 10;
        let acknowledged = VenueFact::Order {
            scope: account(),
            client_order_id: ClientOrderId::new("a").unwrap(),
            event: OrderEvent::Acknowledged,
        };
        released.extend(process.step(at, Input::Venue(acknowledged)));
        process.release_startup(Some("a"));
        released.extend(process.drain());
        assert!(!process.holds().contains(&HoldReason::Startup));
        assert_eq!(process.status("a"), Some(Status::Working));
        assert_eq!(process.sent(), 0);
        released
    });
}

/// The first order is filled, and a second one takes its place in a table of one before the
/// snapshot. Neither command has been handed to the port.
fn reclaimed() -> Process {
    let mut process = Process::activated(Setup {
        one_order: true,
        ..Setup::default()
    });
    assert_eq!(commands(&process.quote(200, BUY_NOW)), 1);
    process.step(201, filled("a", "exec-1", 201));
    assert_eq!(process.status("a"), Some(Status::Filled));
    assert_eq!(commands(&process.quote(400, BUY_NOW)), 1);
    assert_eq!(process.status("a"), None);
    assert_eq!(process.status("b"), Some(Status::PendingNew));
    process.snapshot();
    process
}

#[test]
fn a_late_fill_and_fee_of_a_reclaimed_order_are_not_applied_after_a_restart() {
    accepted(reclaimed, |process| {
        let booked = process.book();
        // The first order's place was never sent. The restarted process gives it back, which
        // is reported.
        let returned = process.dispatch();
        assert!(matches!(returned, Dispatched::Returned { .. }), "{returned:?}");
        let mut released = process.drain();
        assert!(
            facts(&released).any(|fact| matches!(fact, Fact::Rejected(_))),
            "{released:?}"
        );
        assert_eq!(process.status("b"), Some(Status::PendingNew));
        let at = process.clock.0.get() + 10;
        // A repeat of the booked fill changes no balance and halts the account.
        released.extend(process.step(at, filled("a", "exec-1", 201)));
        assert_eq!(process.book(), booked);
        assert!(!process.holds().is_empty());
        // Its fee can no longer be confirmed: it waits, falls overdue and is never applied.
        released.extend(process.step(at + 10, fee("fee-1", "exec-1")));
        released.extend(process.pass(at + 10 + GRACE_MS));
        assert!(process.holds().contains(&HoldReason::FeeOverdue));
        let [cash, applied, waiting] = process.book();
        assert_eq!([cash, applied], [booked[0], booked[1]]);
        assert_eq!(waiting, Decimal::ONE);
        released
    });
}

fn lot(quantity: i64, cost: i64) -> AdoptedLot {
    AdoptedLot {
        quantity: Decimal::from(quantity),
        cost: money::Price::from_decimal(Decimal::from(cost)).unwrap(),
        opened_at: None,
    }
}

fn adoption(scope: orders::Scope, evidence: &str, lots: &[AdoptedLot]) -> Input {
    let evidence = ids::EvidenceId::new(evidence).unwrap();
    let owner = Some(common::ME);
    Input::Accounting(AccountingInput::Adoption(
        Adoption::new(scope, instrument("ACME"), evidence, owner, lots).unwrap(),
    ))
}

fn refused_as(outputs: &Outputs, code: Code) -> bool {
    facts(outputs).any(|fact| {
        matches!(fact, Fact::AccountingRefused(refused) if node::accounting_code(refused.reason) == code)
    })
}

/// A new stream that adopted 10 of ACME for its first account, whose venue reports them, and
/// whose start-up hold was then released; the snapshot is taken in between.
fn adopted() -> Process {
    let mut process = Process::new(Setup::default());
    process.drain();
    let venue = ids::VenueId::new("V1").unwrap();
    process.step(
        100,
        Input::Venue(VenueFact::SessionStatus {
            venue,
            connected: true,
        }),
    );
    process.quote(100, "10");
    process.step(101, adoption(account(), "holding-1", &[lot(6, 10), lot(4, 11)]));
    process.snapshot();
    // A redelivery is a duplicate and changes nothing.
    let again = process.step(102, adoption(account(), "holding-1", &[lot(6, 10), lot(4, 11)]));
    assert!(refused_as(&again, Code::DuplicateAccounting));
    let position = node::ReconciliationRow::Position(portfolio::ReportedPosition {
        instrument: instrument("ACME"),
        quantity: Decimal::from(10),
        currency: usd(),
    });
    process.report_with(account(), "report-1", 110, Some(position));
    process.report(orders::Scope::new("V1", "A2").unwrap(), "report-2", 111);
    let release = node::OperatorCommand::ReleaseHold {
        source: Engine::Kernel,
        scope: Scope::Node,
        reason: Reason::Startup,
    };
    process.step(112, Process::operator(release, "release-1"));
    assert_eq!(process.trading(), TradingState::Active);
    process
}

#[test]
fn adoptions_replay_alike_from_genesis_and_from_a_snapshot() {
    accepted(adopted, |process| {
        let quantity = process.runner.node().read(|state| {
            let views = state.get().views();
            let book = views.portfolio.get().book(&account()).unwrap();
            book.position(&instrument("ACME")).unwrap().quantity()
        });
        assert_eq!(quantity, Decimal::from(10));
        // The stream's opening is over, whichever way the process came back.
        let other = orders::Scope::new("V1", "A2").unwrap();
        let outputs = process.step(130, adoption(other, "holding-2", &[lot(1, 10)]));
        assert!(refused_as(&outputs, Code::AdoptionOutsideOpening), "{outputs:?}");
        outputs
    });
}

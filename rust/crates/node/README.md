# node

The composition layer of a trading node: its closed message sets, fixed-size turn errors, the
state built from the engines' partitions, the emitters the engines write to and the turn that
runs them, with the fault path of a failed turn, and the timers: which turn comes next and what
happens at the end of a calendar's coverage. It does no I/O;
[`node-runtime`](../node-runtime/README.md) stores the turns. See
[the design](../../../docs/architecture.md#node).

## What you supply

| Trait | You name |
|---|---|
| `Chain` | the engine-owned intent, passed order, cleared order and order command, and how to tell a command's id and whether it cancels |
| `Partitions` | each engine's state type, a `cache::State`; controls' type is also a `ControlsState` |

Give a proof private fields and no public constructor, so that only the engine that checks an
order can build it. An engine declares a small output trait and names neither this crate nor the
bus; your composition implements that trait for the engine's emitter.

```rust
use cache::{Banks, State};
use clock::Timestamp;
use journal::{RecordSeq, TurnId};
use node::{
    Chain, Code, ControlsState, HoldChange, HoldRequest, Input, LifecycleInput, Mailbox, NodeState,
    Partitions, StateConfig, TradingState,
};

#[derive(Default)]
struct Count(u64);
impl State for Count {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self::default())
    }
    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
    }
}

#[derive(Default)]
struct Holds {
    fault: Option<Code>,
}
impl State for Holds {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self::default())
    }
    fn copy_from(&mut self, source: &Self) {
        self.fault = source.fault;
    }
}
impl ControlsState for Holds {
    fn apply_fault_hold(&mut self, code: Code, _now: Timestamp) -> HoldChange {
        self.fault = Some(code);
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: TradingState::Halted,
        }
    }
    fn fault_hold(&self) -> Option<Code> {
        self.fault
    }
}

struct Example;
impl Chain for Example {
    type Intent = u64;
    type Passed = ();
    type Cleared = ();
    type Command = ();
    fn is_cancel((): &()) -> bool {
        false
    }
    fn command_id((): &()) -> ids::CommandId {
        // A real command carries its own id.
        ids::CommandId::new("command-1").unwrap()
    }
}
impl Partitions for Example {
    type Data = Count;
    type Strategy = Count;
    type Risk = Count;
    type Controls = Holds;
    type Execution = Count;
    type Portfolio = Count;
}

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let config = StateConfig::<Example> {
    timers: 16,
    calendars: [].into(),
    data: (),
    strategy: (),
    risk: (),
    controls: (),
    execution: (),
    portfolio: (),
};
let mut banks = Banks::<NodeState<Example>>::try_new(&config)?;
let mut mailbox = Mailbox::<Example>::new(64)?;

banks.reset();
mailbox.begin(TurnId::new(RecordSeq::FIRST)?, Input::Lifecycle(LifecycleInput::Start))?;
while let Some(_delivery) = mailbox.deliver() {
    banks.with_working(|state| {
        // One engine's write handle, with read views of the other partitions.
        let (mut strategy, views) = state.strategy();
        strategy.get_mut().0 += views.data.get().0 + 1;
    });
}
banks.commit();
# Ok(())
# }
```

## The production chain

`ProductionChain` and `Production` compose the six engines of this workspace, so you need not
write `Engines` yourself. You supply the strategy implementations and the configuration of each
partition; the controls configuration carries the risk policies:

```rust,ignore
let (controls, emitters) = controls.issue_emitters(); // the one bundle of this node
let state = StateConfig { timers, calendars, data, strategy, risk, controls, execution, portfolio };
let engines = Production::try_new(
    &state,
    emitters,
    vec![(StrategyTag(1), strategy)], // ascending tags
    Some(audit_monitor_tag),        // `None` while the audit log is off
)?;
let node = Node::try_new(NodeConfig {
    subscriptions: Production::<MyStrategy>::subscriptions()?,
    state,
    messages, outputs, timer_burst_limit, timer_late_after,
})?;
```

What it does in a turn:

- **Order of the chain.** Data and accounting update first; risk's reservations, controls'
  detectors and the holds follow; then intents are checked, cleared and staged, and every staged
  command is checked again before it leaves. A reservation is released when its order is refused
  clearance, is not recorded by execution, is never sent, or ends at the venue.
- **Strategies** read their own orders, their accounts' books and the positions risk attributes to
  them. Order facts reach them from their notification timer in a later turn.
- **Approvals.** A granted approval runs risk's recheck in the same turn; a denial, expiry,
  withdrawal or failed recheck closes the waiting order.
- **Holds.** `Start` and `Stop` place the start-up hold again. An operator's
  `ReleaseHold { source, scope, reason }` releases the one hold that a `Fact::Hold` names that
  way and no other; a command that names no hold is rejected. `Engine::Controls` names
  operators' holds, kills and what controls places for the engines and its detectors. Controls
  decides each release with its own evidence.
- **Data holds.** The data engine's hold for a stale quote or trade (`Code::StaleData`) belongs
  to the register's reference data control. Controls releases it once the data no longer shows a
  stale quote or trade, and `ReleaseHold` is refused for it. Every other data hold is an
  operator's. See
  [the causes](../../../docs/architecture.md#controls-permission-procedure-and-evidence).
- **Operator roles.** Every operator command needs a role in its scope
  ([the list](../../../docs/architecture.md#controls-permission-procedure-and-evidence)). Without
  it the node publishes `Fact::OperatorRefused` and does nothing else the command asked for.
- **Fresh and once.** An `OperatorInput` carries `expires_at`, the time its request was signed to
  expire. Controls refuses a reconcile or a release at a turn whose time is not before it, and
  records `Fact::OperatorRefused` with `OperatorRefusal::Expired`; a halt, a kill and a cancel are
  carried out whenever they arrive and are judged by their role alone. A reconcile or a release
  whose expiry lies further ahead of the turn's time than `controls.command_lifetime_ms` (one hour
  by default) is refused as `LifetimeTooLong`, rejected with `InvalidInput`, and not remembered.
  Controls remembers the id, content and expiry of each reconcile and release it admits, until
  that expiry (at most `controls.capacity.commands` of them, which must be positive): the same id
  with the same content and expiry is recorded as `OperatorRefusal::Duplicate` and changes
  nothing; with another content or expiry it is refused as `Conflict` and the turn rejects it with
  `Code::DuplicateConflict`; with the memory full it is refused as `CapacityReached` and rejected
  with `Code::CapacityReached`. So a reconcile or a release is carried out at most once *while it
  is valid*: after its expiry the same id signed again is a new command, and is taken. A command is
  remembered when it is admitted, not when it has had an effect, so one that its own conditions
  refuse stays remembered and a retry needs a new command id. The memory is part of the saved
  controls state.
- **Reconciliation** for the start-up hold and the fault hold: every account's books agree with
  a report whose cutoff is after the hold was last placed, and no order's outcome is unknown (a
  place not yet answered, or a command of unknown outcome). A report restored by a restart, or
  made before the fault, releases nothing.
- **Execution's order report**, for the same two holds: execution's own comparison of the latest
  report of every account ended complete and agreeing, with a cutoff after the hold was last
  placed (`release_order_report_not_agreed`). A report that is still being compared, that
  dropped rows beyond `execution.capacity.report_rows` or that differs counts for nothing, even
  where the books agree. It must also be the report the books last agreed with, by its request
  id: the books' agreement with one report and execution's with another are evidence for nothing.
  Execution compares one report at a time and asking for another ends the
  earlier one incomplete, so wait for each account's result before asking for the next.
- **Failed inputs**, for the fault hold: every account's books and order report agree with a
  report asked for after the turn that last failed (`release_fault_inputs_unresolved`). A report
  asked for before it, or at the same reading of the clock, does not count.
- **A lost session or an ingress gap** halts the node: `SessionStatus { connected: false }` of
  the node's venue places `Reason::SessionLost`, and `LifecycleInput::IngressGap` places
  `Reason::IngressGap`, both `Engine::Kernel` holds at `Scope::Node`. No place is cleared or
  dispatched; cancels are not blocked, and nothing is resent or cancelled by itself. A
  `ReleaseHold` is refused until, for the session, the venue is reported connected again since
  the last loss and the last `Start` (`release_session_not_restored`), and, for both, every
  account's books agree with a report asked for after that report (for the gap, after the last
  gap), with no order of unknown outcome (`release_interruption_not_reconciled`). Ask for that
  report with `OperatorCommand::Reconcile`. "After" is strict, by the clock's readings: a report
  asked for at the same reading as the reconnect or the gap does not count, so ask again at a
  later reading. A session that is not up when the node starts counts as lost.
- **Activation** (releasing the start-up hold) requires that reconciliation, a usable or closed
  reference for every instrument, a connected session as last reported by
  `VenueFact::SessionStatus`, the approved activation of every scope with `EachActivation`, and,
  with the audit log enabled, a healthy reading of its monitor since `Start`
  (`release_startup_audit_log` otherwise).

Limits of this composition: one venue (a second one, among the books or in `execution.venues`,
is refused as `TooManyVenues`); at most `MAX_PRODUCTION_BOOKS` (16) books; a strategy's modify
intent is refused as `unsupported_intent`.

Risk enforces the policies the controls configuration was checked against
(`controls_engine::Config::policies`). `try_new` refuses a registration that may trade an
instrument on an account no node or account rule covers (`NoBaselinePolicy`).

A risk refusal is published as `risk_refused`, followed by `Fact::RiskRefused` with the check, the
rule and its scope, and the measured value, cap and unit where the check has them. An approved
order that fails its recheck publishes the same fact beside `ApprovalRecheckFailed`. When risk
cannot judge an order at all, the turn is rolled back: `capacity_reached` for a full table,
`arithmetic_overflow` for an amount that does not fit, `risk_state` for a state that contradicts
the node.

The chain is `Durable`: the commit runner drives it, and `node_runtime::restore` rebuilds it from
its latest snapshot and the turns after it, or from the journal alone. Give it the same
configuration and strategies as before. The identity of the controls emitters belongs to the
process and is not saved, so build the node and `Production` from a newly issued bundle. The
first turn after a restore halts the node, and the runner then asks for waiting work, such as the
rest of a kill's sweep, by itself.

## The turn

Implement `Engines` over your engines and give `Node::try_new` the capacities and the
subscriptions. `Node::step` runs one `ReceivedInput` on a copy of the committed state and returns
a `Candidate` with the outputs. Record them durably, then call `commit`; dropping the candidate
discards the turn.

- Delivery is breadth first. Subscribers of an input or fact are called as validators, data,
  strategy, risk, controls, execution, portfolio, whatever the order of `subscribe`.
- An intent goes to `check`, a passed order to `clear` and a cleared order to `place`. These need
  no subscription.
- A strategy can subscribe only to `DataFact`, `PortfolioFact` and `TimerInput`. It is not given
  refused data, or the firing of a timer that is not a strategy timer. Which strategy of several
  owns a timer is not checked.
- Before each strategy call, controls applies the pending hold requests (`apply_hold`); before
  the first one of a turn it also runs `preventative`.
- Commands wait until the queue is empty and every hold request is applied. Controls then
  `permit`s or refuses each one, reading its state without changing it. A hold request made there,
  or any later delivery to a subscriber, has them all judged again. A refusal publishes a
  `Fact::Command`. A command for which `Chain::is_cancel` is true is not judged.
- Outputs are facts, notices, strategy records and hold requests in delivery order, then the released commands.

## Controls

`controls_engine::ControlsState` can be controls' partition: it holds the fault hold, and a
`ControlsEmitter` is the output of its detectors, which publishes each finding as `Fact::Finding`,
each hold change as `Fact::Hold` and the evidence of that change as `Fact::Evidence`. A
composition can publish evidence of its own with `ControlsEmitter::evidence`. Size `outputs` and
`messages` for three facts per finding. Call `ControlsState::arm_detectors` and `observe` from
`controls`, and `fire_detector` when `controls_timer_owner` names the timer's detector. A finding
made on a delivery after a command was staged has the command judged again. Subscribe controls
only to what your detectors read.

An audit log's health arrives as a session status of the venue `AUDIT_LOG_VENUE`
(`audit-log`) under the source tag you bind to its monitor. Subscribe controls to
`Tag::VenueInput` and give each `audit_log_health` reading to `ControlsState::audit_log`
([audit log holds](../projections-postgres/README.md#holds)).

## Broken limits

Admission judges an order. A mark, a fill, a fee or a cash movement can put what was already
admitted past a limit with no order to refuse. In a turn that carried an accepted market record, a
booked fill, a fee fact (waiting, overdue or applied), a cash movement or a conversion, the node
calls
`Engines::breaches`: before the next intent is checked, or else once nothing is left to deliver.
It needs no subscription.

1. There, call `risk_engine::RiskState::breaches` with your rules, marks and the books of every
   account, and give each result to `RiskEmitter::excess` with controls' view. It judges the position and exposure
   caps of every rule at its scope, and each account's cash as admission does: the book's cash
   less the waiting fees, then less the reservations. A value at its cap is not broken.
2. A broken limit publishes `Fact::Breach` (rule, scope, instrument, measured value, cap, unit,
   reference price and cause) and asks for reduce-only at that scope. A gross value that cannot be
   known, because an instrument has a defective or missing reference, asks for a halt of every
   such instrument and reduce-only at the rule's scope. A closed stream does neither. When the
   instruments that have a reference are already above the cap, the report says `partial`: the
   measured value is their part, and the total is at least that.
3. From `Engines::apply_hold`, when `breach_hold` names a request, place it with
   `Reason::Breach` and `ReleaseRule::Operator`, with the emitter of the rule it names
   (`Emitters::take_rule`). Cash is no rule's: use the emitter of a register control that risk
   enforces.

A limit that stays broken is reported once. While the hold of a rule (or of an account's cash) is
in force at a scope, `excess` repeats neither the report nor the request, so a breach that lasts
takes no room in later turns. One hold covers every measure of its rule at its scope.

Nothing releases such a hold by itself, and `release_by_operator` refuses it. An operator releases
it with `ControlsState::release_breach`, giving it `StandingLimits`: your rules, marks and the
books of every account. It refuses with `ReleaseError::LimitBroken` while a limit of that rule is
broken at the scope (for cash: that account's), or while the rule's value cannot be known, also
because a stream is closed. After a release, the next judgment that still finds an excess reports
and asks again. Under reduce-only a proven reduction still passes, except that cash which is
already short refuses every order, as at admission. Each newly broken measure takes a fact and a
hold request of the turn, so size `messages` and `outputs` for your rules, instruments and
accounts; a full queue fails the turn.

## Kill switch

`OperatorCommand::Kill` is the input; `OperatorCommand::Halt` cancels nothing.

1. From `Engines::controls`, give it to `controls_engine::ControlsState::kill` with
   `risk_scope(scope)`, then `sweep_approvals`. It publishes the halt as `Fact::Hold`, with
   `Reason::Kill`, only for an authorised principal.
2. Subscribe `Engine::Execution` to `Tag::HoldFact`. When `killed_scope` names a scope, call
   `execution_engine::ExecutionState::kill`. It publishes `Fact::Sweep` and no command.
3. While a committed `Fact::Sweep` has `due` over zero, have the runner admit
   `LifecycleInput::SweepContinue`, and call `ExecutionState::sweep` for it. Do the same after a
   restart or a failed sweep turn.
4. Release the hold with `ControlsState::release_kill`, giving it the execution view.

The rules are in [`execution-engine`](../execution-engine/README.md#kill-switch).

## Timers and calendars

`Node::select(now, external_queued)` says what the next turn consumes: `Selection::Timer` (admit
the firing as `Input::Timer`, with that `now`), `Selection::External` (your oldest queued input)
or `Selection::Idle`. A due timer comes first, in `(deadline, timer_id, generation)` order, but at
most `timer_burst_limit` consecutive timer turns go ahead of a queued external input. The count is
`Kernel::timer_burst`; market, venue, operator, approval and accounting inputs reset it, lifecycle inputs
leave it alone. A `Start` or `Stop` turn asks controls for a node-wide halt with
`Reason::Startup` or `Reason::Shutdown`. An `InputFault` turn, for a parked input, asks for one with
`Reason::Fault` and its code, and gives a critical notice. `Kernel::last_now` is the time of the last turn, and is
part of a snapshot. Reserved lifecycle and fault work is yours to run before asking. To sleep until
there is something to do, read `Kernel::timers.next_deadline()` from the committed state.

The strategy and controls emitters have `schedule_timer(local, deadline)` and
`cancel_timer(local)`. Each engine has its own ids (`strategy_timer(local)`,
`controls_timer(local)`), so one cannot move another's. The node applies a request when it is
delivered and publishes `Fact::TimerScheduled` or `Fact::TimerCancelled`; the timer can be
selected once that turn is committed. Timers are one-shot. A deadline that is not later than the
turn's `now`, or a request for a suspended timer, gives `Fact::Rejected` with `InvalidInput`; a
full timer table fails the turn.

A timer turn consumes its timer. A firing that does not name an armed, due timer fails the turn
with `InvariantViolation`. One later than `timer_late_after` also gives a `TimerLate` warning.

`StateConfig::calendars` are your `timers::Calendar`s; engines read them from the `kernel` view.
The node arms `coverage_timer(index)` at the end of each one's coverage, so size `timers` to
include them. When it fires, with or without market data, the node asks controls for a node-wide
halt with reason `Fault(CalendarUnavailable)`; `apply_hold` receives it before any strategy call
and before commands are released. A coverage that ended before the node started is due at once.
Replacing a calendar needs a restart and a new manifest.

## A failed turn

An engine's error, or a full queue or output list, discards every change and output of the turn.
The candidate's `disposition` is then `NotApplied` and `fault` says why. Keep the input for
reconciliation; record and commit the candidate like any other. On the committed state:

- the firing of a timer input is suspended, so it is not selected again;
- controls places the node-wide halt of `HoldRequest::fault` in its own partition.

The node keeps no hold of its own. Your controls partition implements `ControlsState`:

- `apply_fault_hold(code, now)` places the halt, or updates it on a later fault, and returns the
  `HoldChange`. It cannot fail and must not allocate: reserve its slot when the partition is
  built, apart from the room for other holds.
- `fault_hold()` returns the code while the halt is in force.

While it is in force, a command other than a cancel is not released and `permit` is not asked:
the node publishes a refused `Fact::Command` with that code. The node releases no hold; release
belongs to controls and needs reconciliation. In [the production chain](#the-production-chain)
an operator asks for it with `OperatorCommand::Reconcile` and then releases the hold.

The candidate has exactly three outputs, from `Engine::Kernel`: a critical `Notice` with the
error's code, scope and ids, the `HoldRequest` and the `Fact::Hold` change that controls returned.
Their room does not depend on the `outputs` setting. No subscriber is called with them.

## Records and snapshots

The node turns its messages and state into `journal`'s version-1 documents outside the turn. It
stores nothing itself. Implement `Persist` for every partition and `Durable` for your chain:

- `Persist` saves a partition as plain serde data and restores it, checking its own rules and
  capacities. `Durable::command_data` is the record of a command. There is no way back from a
  record to a command or a proof: replay runs your engines again and compares records.
- `Recorder::record(&candidate)` makes the `journal::Turn` of a candidate and the input it was
  stepped with. Encode it with `journal::Codec`, append it, then `recycle` it: the recorder
  holds storage for one turn and refuses another until it has it back.
- `decode_turn` reads a stored turn and `received_input` gives the input to replay, with its
  recorded time and identity.
- `Node::snapshot` writes the committed state, at its committed position, into data reserved once
  with `Node::empty_data`. `decode_snapshot` and `Node::restore` load it into a node with the same
  configuration: all of it or, on a refusal, nothing.

`decode_turn` and `decode_snapshot` accept only the exact bytes the codec writes, so another
spelling, an omitted field or reordered fields are refused. Recording, encoding, snapshot saving
and restoring allocate nothing after construction; decoding may allocate. A saved timer must be a
strategy, controls, data or portfolio timer, or the end of a configured calendar's coverage at that time.
`restore` cannot know whether the position is a committed turn end or whether the node's
configuration is the manifest's: check both before you call it.

For data of your own that holds node values, `node::wire` has `code`, `ScopeDef` and
`HoldRequestDef` for `#[serde(with = "...")]`.

## Messages

`Input`, `Output` and `Message` are closed enums. Values are fixed-size and hold no pointers.
Each envelope (`ReceivedInput`, `OutputEnvelope`, `Delivery`) is at most 512 bytes with at most
16-byte alignment; an engine type that breaks this does not compile. The compiler cannot check
that your engine types hold no heap data: keep them plain.

`TurnError` is a closed `Code` with a `Scope` and the ids to correlate it. `Code::wire_name`
is the stable name under which a code is persisted.

## Configuration

`NodeConfig` takes `timer_late_after`, how late a firing may be without a warning;
`timer_burst_limit` (`None` is 64); `messages`, the most messages one turn may append, its input included, and
`outputs`, the most outputs of one turn (each at least 1, at most `u32::MAX`), the
`subscriptions` and a `StateConfig` with the timer capacity and every partition's own
configuration, and the calendars, which may be empty. All but the burst limit are required. Nothing allocates after construction. `Mailbox::new` takes the
same message capacity if you drive a mailbox yourself.

## Dispatch guard

`DispatchGuard` is the read-only check made immediately before a committed command is sent, over
its record, the committed views, the send time and the runner's stop latch. It answers
`Eligible` or `NeedsDisposition`. [`node-runtime`](../node-runtime/README.md#dispatch) calls it.

For [the production chain](#the-production-chain), `Production::dispatch_guard` gives it. A cancel
goes if the partition still holds it as staged and its deadline has not passed; no hold, approval,
stale price or stop latch keeps it back. A place goes only if all of this still stands:

| Check | Code when it does not |
|---|---|
| no stop latch | `ingress_gap` |
| the order exactly as staged: no send result, fill or venue fact since | `stale_clearance` |
| its deadline | `command_expired` |
| the reservation, rule version, instrument revision and book revision it was cleared with | `stale_clearance` |
| the calendar's coverage | `calendar_unavailable` |
| a usable reference price, unless the scope is reducing only | `stale_data` |
| reconciliation, no hold, and the phase's entry interval and cut-off | `trading_halted` |
| no restriction since it was cleared, and its approval or activation still in force | `stale_clearance` |

A command certainly not sent returns as `LifecycleInput::DeliveryCheck`: one the guard held, or,
in a shadow run, one the orders port withheld (`node_runtime::ShadowOrders`, with the code
`shadow_withheld`). The chain publishes a `Fact::Rejected` with the command id, the client order id
and the code, and records the command as never sent: a place closes as `NeverSent` and releases its reservation, and the strategy is told; a
cancel is forgotten and its order stays as it was.

A command nothing reports a send of returns as `LifecycleInput::DeliveryFailed`: the port answered
`NotSent`, or it was left by an earlier process or beyond the capacity. The chain never takes that
as proof that nothing was sent. It records the outcome as unknown, as for a lost reply: the
reservation stays, the account is halted and the venue is asked about the command by its ids. An
acknowledgement or fill then settles it. "Not found" settles it only for a venue declared
`absence_is_final` in [`execution.venues`](../execution-engine/README.md#retrying): the place
closes as `NeverSent`, or the cancel counts as refused. Without that guarantee the command stays
unknown, and the start-up hold with it, until the venue reports it.

## Data admission

`MarketData::Observation` carries a record for [`data-engine`](../data-engine/README.md). Call
`data_engine::admit` (and `select_revision` for `MarketData::InstrumentRevision`) from
`Engines::data` with `ReceivedInput::source` and `now`; the data emitter is its `Output`. It
publishes `DataFact::Admitted`, `DataFact::Refused` (never given to a strategy) or
`DataFact::Accepted` for a selected revision, and asks for holds with `hold_code`. Use
`data_engine::DataState` as the data partition; it is `Persist`.

For [adjusted bars](../data-engine/README.md#adjusted-bars), the manifest's
`data.streams[].bar_price_step` governs admission, recovery and snapshot restore. Strategies
receive the admitted prices unchanged. Use a separate stream for `data.references`. The order
grid and the journal's observation format stay the same.

A later generation of a stream starts with `MarketData::Recovery`, passed to `data_engine::recover`;
it publishes `DataFact::Recovered`. Time moves quality without a record: the data emitter's
`Output::timer` arms or cancels the engine's one timer, `data_timer(0)`, only when its deadline
changes. Call `data_engine::check` with `ReceivedInput::now` for every `Input::Timer` the data
engine receives (subscribe it to `Tag::TimerInput`), and once at start, for
`LifecycleInput::Start` (subscribe it to `Tag::LifecycleInput`): until then a stream that never
delivers arms no timer. It publishes
`DataFact::Quality` for closure, expiry, a missed bar or an uncovered time, and asks for holds
with `Code::StaleData`, `Code::CalendarUnavailable` or `Code::IngressGap`. The snapshot keeps
each stream's last verdict and the armed deadline.

## Booking fills

For every `Input::Venue(VenueFact::Execution(..))` the node calls `Engines::fill`, whatever is
subscribed, before any subscriber hears of the input. Execution gets its own write handle and
`node::Books`: admit the execution to your `orders::ExecutionLedger` and, if it is new, call
`Books::apply` with the order. That is `orders::NewExecution::apply` over
[`portfolio-engine`](../portfolio-engine/README.md)'s `PortfolioState`, which must be your
portfolio partition: ledger, order and book change together or not at all. When `fill` returns,
the node publishes what was booked as `Fact::Portfolio`, with the position, cash, realized profit
and revision read from the book, then each fee the booking applied as `Fact::Fee`.

Subscribers of the input, and of the facts that follow it, therefore read the booked state. A
refusal changes and publishes nothing; return it as a `TurnError` (`booking_code` gives the code)
to take the fault path, which also undoes everything the turn had changed. `Books` is made only
by the node and `apply` consumes it, so no other call can write the books and a call books at
most one execution. Do not book from `Engines::execution`.

`PortfolioState` is `Persist` (`PortfolioSnapshot`): a snapshot keeps each book's cash,
positions, lots and revision, its remembered fees, cash movements and conversions, their totals, its
adoptions and the waiting fees with their original deadlines.

## Fees and cash movements

`Input::Accounting` carries a fee, a cash movement, a conversion of cash or a `Confirmation` that an execution was
booked. Subscribe `Engine::Portfolio` to
`Tag::AccountingInput` and `Tag::TimerInput`; from `Engines::portfolio`, give an input to
`portfolio_engine::accounting`, with the turn's `source` and execution's ledger, and a firing that
`portfolio_timer_book` names to `portfolio_engine::fee_timer`. The portfolio emitter is their
`Output`: it publishes `Fact::Fee`, `Fact::Movement`, `Fact::Conversion` and
`Fact::AccountingRefused`, arms
`portfolio_timer(book)` and asks controls for an account halt, with the reason
`fee_execution_overdue` or `accounting_conflict`. `accounting_code` gives the code of a refusal.
Size `timers` for one timer per book. An error of
either call fails the turn; for a book's refusal, `booking_code(&BookingError::Book(error))` gives
the code. The rules are in
[`portfolio-engine`](../portfolio-engine/README.md#fees-and-cash-movements).

**Adoption.** `Input::Accounting` also carries an `Adoption`: the positions an account already
holds in one instrument, for a new stream that starts while the account is not flat. The
production chain gives `portfolio_engine::accounting` the `AdoptionTerms`: the stream is in its
opening while `ControlsState::startup_released` is false, which is saved with the controls
partition (its saved form is version 2) and which a restart does not clear; the instrument's rules
come from the revision data has selected; an owner is accepted if `StrategyState::registered`
says the strategy may trade the instrument on the account. An accepted adoption is published as
`Fact::Adoption`, with `BreachCause::Adoption` for risk's judgment of limits. Risk subscribes to
it (`Tag::AdoptionFact`): the quantity an adoption that names an owner added is added to that
strategy's attributed position of the instrument, so the strategy can reduce it; one without an
owner stays unattributed. Such an adoption can also fail its turn when risk's table is full or
the total does not fit. A refusal has the codes
`adoption_outside_opening`, `adoption_position_held`, `unknown_instrument`, `strategy_scope` or
`invalid_input`; too many lots fail the turn with `capacity_reached`, a code only an adoption has
for a full book. Its rules are in
[`portfolio-engine`](../portfolio-engine/README.md#adopting-positions-an-account-already-holds).
An adoption carries at most `MAX_ADOPTED_LOTS` (7) lots inline, so that every input keeps its fixed
size and a turn allocates nothing; an instrument held in more lots is adopted by several adoptions,
each appending its lots. Its fact does not carry them.

Risk needs no subscription for these: it reads the book, and deducts the waiting fees from cash.
A fee or withdrawal is booked even when it breaks a limit; [the restriction](#broken-limits)
follows.

**Strategies.** Subscribe `Engine::Strategy` to `Tag::FeeFact`, `Tag::MovementFact` and
`Tag::ConversionFact` and deliver them as `strategy_engine::Event::Fee`, with `fee_owner` as the
owner, `Event::Movement` and `Event::Conversion`. An applied fee carries the order of the execution that applied it, so its
owner is known even after the execution ledger has dropped that execution, for as long as the
partition holds the order ([reclaiming](../execution-engine/README.md#capacity)); without an
owner it reaches no strategy.

**An overdue fee's hold.** From `Engines::apply_hold`, when `overdue_fee_account` names an
account, place a hold in controls with the emitter of a register control that the portfolio
engine enforces: `Reason::FeeOverdue`, `Restriction::Halt`, `ReleaseRule::Operator` at that
account. Controls publishes it as `fee_execution_overdue`. A late fill books the fee and
releases nothing. To release it, call `ControlsState::release_overdue_fees` with your
`AccountAccounting`: `overdue_fees_resolved` answers for the book, and your reconciliation says
whether the account has agreed since the time it is given.

**A fee for an execution the ledger has dropped.** While the partition holds the order, give the
retained record of the booked execution to `ExecutionState::association`, and send `confirmation` of the result as an
`Input::Accounting` from a source bound for `confirmation`.

## Account reports

The portfolio engine compares a venue's report with the books
([how](../portfolio-engine/README.md#reports)). The composition maps the node's values:

- On `Fact::VenueQuery` of a report, `requested_report` gives what to pass to `report_begin`.
  Subscribe `Engine::Portfolio` to `Tag::QueryFact`, `Tag::VenueInput`, `Tag::TimerInput` and
  `Tag::LifecycleInput`.
- Give each `VenueFact::ReconciliationRow` to `report_row` through `account_row`, and the end
  marker to `report_end` through `account_end`. The end marker's `Completeness` says of orders,
  executions, positions and cash, each by itself, whether the report lists them all. The books
  take the last three and agree only where all three are listed; execution takes orders and
  executions.
- On `LifecycleInput::ReportContinue` call `report_continue`. A timer named by
  `report_timer_book` goes to `report_timer`.
- `BookAccounting` is the `AccountAccounting` that controls reads before it releases an overdue
  fee's hold.

The books publish `Fact::BookReport` and `Fact::BookDifference`, apart from execution's
`Fact::Reconciliation` of orders for the same request.

## Strategies

`strategy_engine::deliver` runs one registered strategy; call it from `Engines::strategy` with
the strategy emitter, which is its `Output` when your `Chain::Intent` converts from
`strategy_engine::Intent`. A strategy's timer `local` is `strategy_timer(timer_number(tag, local))`;
route a firing with `split_timer_number`. Refusals are notices scoped to the strategy under
`refusal_code`; a hold request has `Reason::Strategy`. Use `strategy_engine::StrategyState` as the
strategy partition; it is `Persist`.

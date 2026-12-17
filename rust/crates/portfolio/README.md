# portfolio

Pure, deterministic fill and fee accounting for one venue/account. No clocks, connections or storage.
A fill reaches a `Book` only through `orders::NewExecution::apply`, which updates the order,
the book's positions, cash, FIFO cost basis and realized profit, and the
`orders::ExecutionLedger`, or none of them if the order or the book refuses. The book accepts partial fills,
late fills after cancellation and overfills in full.

## Apply and replay

```rust
use std::time::Duration;
use clock::Timestamp;
use contracts::{ClientOrderId, CommandId, ExecutionId, OrderSide};
use instruments::{InstrumentSpec, PriceSign};
use money::{Currency};
use orders::{Admission, Execution, ExecutionLedger, Fill, Order, PlaceOrder, Scope};
use ids::{ExecutionPhase, InstrumentId, PhaseId, SessionId};
use portfolio::{Balance, Book, Limits};
use rust_decimal::Decimal;

let usd = Currency::new("USD", 2)?;
let spec = InstrumentSpec::new(Decimal::new(1, 2), Decimal::ONE,
    Decimal::ZERO, usd, PriceSign::Positive)?;
let scope = Scope::new("example-venue", "ACC-0001")?;
let opening = vec![Balance::new(Decimal::from(1000), usd)];
let limits = Limits { positions: 16, lots_per_position: 64, currencies: 4, accounting_identities: 64, waiting_fees: 16 };
let mut book = Book::new(scope.clone(), limits, opening.clone())?;
let execution = Execution {
    scope, instrument: InstrumentId::new("EXAMPLE")?,
    client_order_id: ClientOrderId::new("order-1")?, side: OrderSide::Buy,
    fill: Fill { execution_id: ExecutionId::new("trade-1")?,
        quantity: spec.quantity(Decimal::from(2))?,
        price: spec.price(Decimal::from(100))?,
        executed_at: Timestamp::from_unix_millis(1_000) }, currency: usd,
};
let now = Timestamp::from_unix_millis(2_000);
let place = PlaceOrder::new(CommandId::new("place-1")?, execution.client_order_id,
    execution.scope, execution.instrument, execution.side, execution.fill.quantity, None,
    PhaseId { session: SessionId::new(1), occurrence: 1, phase: ExecutionPhase::Continuous },
    5_000);
let mut order = Order::new(&place);
let mut ledger = ExecutionLedger::new(10_000, Duration::from_secs(86_400))?;
let Admission::New(new) = ledger.admit(execution.clone(), now)? else {
    return Err("expected a new execution".into());
};
new.apply(&mut order, &mut book)?;
assert!(matches!(ledger.admit(execution.clone(), now)?, Admission::Duplicate));
assert_eq!(book.cash()[0].amount(), Decimal::from(800));
let position = book.position(&execution.instrument).ok_or("missing position")?;
assert_eq!(position.lots().next(),
    Some((Decimal::from(2), execution.fill.price, Some(execution.fill.executed_at))));
// Replay goes through a ledger too, with the time each fill was first handled.
let mut replay = Book::new(scope, limits, opening)?;
let mut replayed = ExecutionLedger::new(10_000, Duration::from_secs(86_400))?;
let mut replayed_order = Order::new(&place);
if let Admission::New(new) = replayed.admit(execution, now)? {
    new.apply(&mut replayed_order, &mut replay)?;
}
assert_eq!(order, replayed_order);
assert_eq!(book, replay);
assert_eq!(ledger, replayed);
# Ok::<(), Box<dyn std::error::Error>>(())
```

Duplicates are detected by the ledger, not by the book. Its key is **venue + account +
execution id**, not order id. The adapter supplies a canonical `ExecutionId`: if the venue's ids
repeat per day or instrument, encode those fields in the id. An identical record is a duplicate;
different contents under the same key are a conflict. A fill the order or the book refuses
leaves both unchanged and the id new; keep the input and error
in the caller's unapplied event log and halt/reconcile. This library has no durable storage.
Persist accepted events atomically with the application's state, and replay them in their
original acceptance order, with the same opening cash. Positions the account already holds,
whose fills are not known, are [adopted](#adopting-existing-positions).

A snapshot reader can instead call `Book::restore` with saved cash, for each position its
`quantity`, `realized_profit`, `filled` (whether a fill was booked on it) and `lots` (`RestoredPosition`; the cost basis follows from the
lots), and a `RestoredAccounting`: `saved_fees()` with the admission time and deadline of each
waiting one, `movements()`, `conversions()`, `applied_fees()`, `movement_totals()` and
`adoptions()`. It checks the limits, the
order of the identities, that the lots add up and that the saved movements and conversions, and
the saved fees that are not waiting, add up to the totals; a refusal changes nothing. Cash and realized profit
are taken as saved. `net_income(currency)` is realized profit less applied
fees plus interest and dividends less charges.

Each instrument nets to one signed quantity. `Position::lots()` yields
`(Decimal, Price, Option<Timestamp>)` in booking order. The quantity is unsigned.
A fill opens a lot at its price and exact `executed_at`, even if that time precedes an
earlier lot's time or lies ahead of the clock. An adopted lot keeps its recorded time or
`None` when unknown.
A close consumes the oldest lots first and leaves the price and time of any remainder
intact. A reversal opens the excess at the reversing fill's price and time.
Pass the same triples to `RestoredPosition::lots` when restoring a book.

Negative prices
are supported when the supplied `money::Price` allows them. Transfers, corporate actions,
contract multipliers and tax accounting are outside this API; cash is opening cash plus signed
price-times-quantity for accepted fills. Instruments must already be normalized into these
units. For each currency, realized profit minus signed open cost basis plus the cost basis
adopted (zero without an adoption) equals cash minus opening cash. All operations use `money`'s exact checked arithmetic. Overflow or implicit
rounding is refused; **there is no rounding site in this crate**. `Balance` holds unrounded
currency-aware totals; the caller uses `Money::settle(total, currency, explicit_mode)` at its
settlement boundary. A currency code must keep the same scale throughout a book.

## Adopting existing positions

`Book::adopt(&adoption, &spec)` takes the lots an account already holds in one instrument, as a
position without a fill history. An `Adoption` has the book's scope, the instrument, an
`EvidenceId` for the record that shows the holding, an optional owning `StrategyTag` and the
lots, oldest first, at most `MAX_ADOPTED_LOTS` (7) so that an input keeps its fixed size: each an
`AdoptedLot` with a signed quantity, a unit cost and `opened_at: Option<Timestamp>`.
Use `None` if the opening instant is unknown. `Adoption::lots()` yields these values in
order with normalized quantities. A change to the time alone under the same evidence id
is a conflict. An instrument held in
more lots is adopted by several adoptions, each with its own evidence id, each appending its lots
after those already adopted; merging lots could not keep every cost basis exact, and nothing here
rounds. It changes the
position and its lots only. Cash, realized profit, orders and executions are untouched, except
that a book without a balance in the instrument's settlement currency gets one with zero in it,
because a position needs a currency to be held in.

It is all or nothing, and a refusal changes nothing:

| Adoption | Result |
|---|---|
| No lots or more than seven (`Adoption::new`), a zero one, of both signs, or a quantity off the lot grid of `spec`; a further adoption of another sign or owner than the earlier ones | `ApplyError::InvalidAdoption` |
| The instrument's position was not made by adoptions alone: a fill opened it, or it was opened and closed again (flat, but with its entry); a position carries a mark that a fill was booked, and a sale at cost does not clear it | `ApplyError::PositionHeld` |
| More lots than `Limits::lots_per_position` in all, or no room for another position | `ApplyError::CapacityReached` |
| New | `Applied`; the lots follow those already adopted, and the cost basis grows by theirs |
| Same evidence, same contents, and the position still holds those lots where they were put, also after a later adoption of the instrument | `Duplicate`: nothing changes |
| Same evidence, other contents, or the position no longer holds those lots | `ApplyError::AccountingConflict`; the original stands |

Unit costs are the record's own and are checked against nothing but being prices. The book does
not know whether it is the opening of an account: the caller decides when to accept an adoption.
It remembers each applied adoption's evidence id, instrument, owner and which lots of the position
are its own (where they start and how many), at most one per lot the book can hold, and these are
part of copy, restore and equality. A wrong adoption is not corrected in its stream: a new stream
is needed.

## Fees

An `ExecutionFee` has its own `FeeId`, the `ExecutionId` it names, a nonnegative exact amount,
an effective time and an `EvidenceId`. `Book::admit_fee(fee, now, grace, association)` does
one of these, all or nothing:

| Fee | Result |
|---|---|
| New, and `association` (an `ExecutionConfirmation`: `from_ledger` asks the ledger, which records only applied executions; `from_evidence` is the caller's assertion naming an `EvidenceId`. An execution that was merely admitted gives none) confirms the execution | `Applied`: debits cash and adds to `applied_fees()` through the same checked path as a fill |
| New, no confirmation | `Waiting { deadline }`, deadline `now + grace`; cash and totals unchanged, `waiting_amount(currency)` counts it |
| Same id, identical contents | `Duplicate`: nothing changes, the deadline does not restart |
| Same id, different contents | `ApplyError::AccountingConflict`; the original stands |

A fee never reapplies its fill and never changes quantity, lots or gross profit. Identity is
checked before the association, so a duplicate stays a duplicate after the ledger has dropped
its fill. A fee dated after `now` is `NotEffective`; one in another scope is `ScopeMismatch`.

Booking a fill (`NewExecution::apply`) applies every fee waiting for that execution, overdue
ones too, in fee-id order, in the same all-or-nothing step: if the fill or any fee fails, the
fill, the fees and the waiting entries are as before. Read `waiting_for(execution)` beforehand
to know which fees it will apply. For an execution booked earlier, `confirm_execution` does
the same from retained evidence. `expire_fees(now, f)` marks waiting fees whose deadline is
`now` or earlier overdue, once, in deadline then fee-id order, and calls `f` for each; an
overdue fee stays deducted until its execution is booked. `next_fee_deadline()` is the one
deadline to arm a timer for. The book holds no clock: `now` and `grace` are arguments.

For each currency, `cash - opening cash = realized profit - signed open cost basis +
adopted cost basis - applied fees`, where the adopted cost basis is what the adoptions brought in
(each lot's signed quantity times its cost, summed; fixed once adopted, zero for a book that
adopted nothing), since an adoption adds cost basis without cash. Waiting fees are not in it: they are an availability deduction, not a posting.
Copy, restore and equality include the identities, waiting entries and totals.

## Cash movements

A `CashMovement` has its own `MovementId`, a `MovementKind`, a signed exact amount in one
currency, an effective time and an `EvidenceId`. The kind fixes the sign: `Deposit` and
`Dividend` are positive, `Withdrawal` and `Charge` negative, `Interest` either; zero, or a
sign that does not fit the kind, is `ApplyError::InvalidCashMovement`.
`Book::admit_movement(movement, now)` posts the amount to cash and to the category total of its
currency, all or nothing, through the same checked path as fills and fees:

| Movement | Result |
|---|---|
| New | `Applied`; cash may go negative |
| Same id, identical contents | `Duplicate`: nothing changes |
| Same id, different contents (another kind, amount, currency, time or evidence) | `ApplyError::AccountingConflict`; the original stands |

A fee and a movement may share a text id: they are different identities. A movement dated after
`now` is `NotEffective`; one in another scope is `ScopeMismatch`. `movement_totals()` gives, per
currency, `deposits`, `withdrawals`, `dividends` and `charges` as nonnegative totals,
`interest` and `conversions` signed, and `net()`. Deposits and withdrawals are capital flows, not profit. The
identity per currency is `cash - opening cash = realized profit - signed open cost basis +
adopted cost basis - applied fees + net movements`. Replaying the same history with repeats gives an equal
book; in another order it gives the same cash and the same totals of each currency. The totals are
listed in the order their currencies were first touched, and equality compares that list, so two
books that first touched two currencies in different orders are not equal. Copy, restore and
equality include the movements and totals.

## Conversions

A `CashConversion` is cash of one currency turned into cash of another, as one fact: its id (a
`MovementId`), the amount sold (negative), the amount bought (positive, another currency), an
effective time and an `EvidenceId`. A zero amount, another sign or one currency for both is
`ApplyError::InvalidConversion`. `Book::admit_conversion(conversion, now)` applies both legs or
neither, with the outcomes of a movement: `Applied`, `Duplicate`, `AccountingConflict` (other
contents under the id, or the id of a movement) and `NotEffective`. The book must already hold a
cash balance of both currencies, else `ApplyError::CurrencyNotHeld`: one of its opening cash,
where an amount of zero is enough, or one that an earlier fill, fee, movement or adoption brought
in. To convert into a currency the account starts without, open it with zero.

A conversion is neither a withdrawal and a deposit nor income: each currency's
`MovementTotals::conversions()` is the signed total of what conversions added or took, a term of
`net()` and so of the cash identity, and `net_income` leaves it out.

## Capacity

`Book::new` takes `Limits`, all required and above zero, and reserves their memory:

| Limit | Bounds |
|---|---|
| `positions` | instruments with a position; one that returns to flat keeps its place and realized profit |
| `lots_per_position` | open FIFO lots in each position |
| `currencies` | cash currencies, those of the opening cash included; applied-fee and movement totals use the same |
| `accounting_identities` | fees (applied and waiting), cash movements and conversions the book remembers, together; none is ever evicted |
| `waiting_fees` | fees waiting for their execution, overdue ones included; at most `accounting_identities` |

There is no default. Lot memory grows with `positions * lots_per_position`, for each book.
A fill or fee that would exceed a limit is refused with `ApplyError::CapacityReached`, naming the
limit, and changes nothing: nothing is evicted or merged to make room. The lot limit applies to
what is open after the fill, so a fill that closes lots can succeed in a full position.

After construction, booking a fill, admitting a fee, `expire_fees`, `confirm_execution` and `copy_from` (between two books with the same limits) do
not allocate. `clone` does, and so do snapshots and the allocating `reconcile`, which builds its report
outside the accounting storage; the bounded `Comparison` below does not. Replay with the same limits: smaller ones can refuse a fill that was
accepted before.

## Reconcile

Use `Report::Missing` until a report arrives and `Report::Incomplete` until **both** positions
and cash are complete. Neither is flat or reconciled. Only then construct `Snapshot::new`:

```rust
use std::time::Duration;
use orders::{ExecutionLedger, Scope};
use portfolio::{Book, Limits, Snapshot, Report, Reconciliation, ForeignPolicy};
let scope = Scope::new("example-venue", "ACC-0001")?;
let limits = Limits { positions: 16, lots_per_position: 64, currencies: 4, accounting_identities: 64, waiting_fees: 16 };
let book = Book::new(scope.clone(), limits, vec![])?;
let ledger = ExecutionLedger::new(10_000, Duration::from_secs(86_400))?;
assert_eq!(book.reconcile(&ledger, Report::Missing)?, Reconciliation::Missing);
let snapshot = Snapshot::new(scope, vec![], vec![], vec![])?;
assert!(book.reconcile(&ledger, Report::Complete(&snapshot))?.is_reconciled());
let result = book.reconcile_with(&ledger, Report::Complete(&snapshot), |_execution_id| {
    ForeignPolicy::Foreign
})?;
assert!(result.is_reconciled());
# Ok::<(), Box<dyn std::error::Error>>(())
```

A report that arrives row by row is staged with `Snapshot::with_capacity` and `push_position`,
`push_cash`, `push_execution` and `push_unattributed`, which allocate nothing.

An execution that cannot be told as the node's is an `Unattributed` row, its id and time alone,
given to `Snapshot::with_unattributed` or `push_unattributed`. It changes no book. The comparison
looks its id up in the ledger: a held id is foreign whatever the policy says, any other is what
the policy makes of it. Each one is returned in `unattributed` with that `ForeignPolicy`.

Position and cash rows are `ReportedPosition` and `Balance`. Duplicate rows/ids (an execution id
is listed once, with or without attribution), inconsistent currency scales and executions from
another scope are rejected. An omitted row in a complete snapshot
means zero; compare both directions to catch untracked venue holdings. A snapshot belongs to
exactly one scope. The caller must align the snapshot cutoff with the book, and supply actual
cash balances in the same units; the library cannot establish freshness or completeness itself.
Cost basis is maintained locally; reconciliation compares signed positions and cash, not a
venue's potentially different cost convention.

The execution list is the venue's explicit window of executions, not a claim of all historical
fills: absent historical executions are not differences. Executions are looked up in the
ledger. Unknown ones, including those it has dropped as older than its horizon, are returned as
`foreign_executions`; changed contents for known ids are typed `Difference::ConflictingExecution`
values. All differences and foreign executions must block new exposure. A successful comparison
never mutates or repairs the book.

`reconcile_with` accepts a narrow `Fn(&ExecutionId) -> ForeignPolicy` hook for otherwise foreign
executions. `Excluded` means outside the application's accounting scope; `PreAdopted` means
already accounted for outside what the ledger holds, with durable evidence supplied by
the caller. Both are returned separately for audit. The hook cannot suppress position/cash
mismatches, hide conflicting ids, or apply executions. Persist the policy decisions with the
report for reproducible recovery. There are no deployment-specific exclusions or default
adoptions. Trading gates, storage transactions and venue adapters belong to the caller.

### Bounded comparison

`reconcile` and `reconcile_with` collect the output of one `Comparison`, a resumable cursor
that holds only its place. `Comparison::advance(&book, &ledger, &snapshot, max_rows, policy, visit)`
visits at most `max_rows` rows (book and reported positions, book and reported cash, reported
executions with and without attribution) and calls `visit` with a `Finding` borrowed from them, so it allocates nothing.
It returns `Progress::More` until every row has been visited. A row yields at most two findings.
The book, ledger and snapshot must stay unchanged between calls; start a new `Comparison` after
any change. Findings come in the order `reconcile_with` lists them, so both give the same result.

This crate is first released in v0.2.0.

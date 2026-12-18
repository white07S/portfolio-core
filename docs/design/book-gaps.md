# Holdings left out of a book, conversion orders, lot opening times, a strategy's record and spendable proceeds

**Status: accepted** with the answers recorded in [The maintainer's answers](#the-maintainers-answers). No code yet. This page is the design of five additions that a user meets when
the full profile runs on an account that is already in use. It builds on the
[node library design](node-library.md), uses its [release plan](node-library.md#release-plan)
form, and links the entries of [Not built yet](../architecture.md#not-built-yet) that each part
would close. Those entries are not changed by this page. Every statement about what the library
does today names the file it was read in, at the current `main`. All examples use made-up
values.

| Part | Gap | Mechanism proposed | Built when |
|---|---|---|---|
| [A](#a-a-holding-the-node-does-not-trade) | A held contract that no strategy may touch cannot be reported | Name it in configuration as **left out**; no instrument is created | Slices A1–A2 |
| [B](#b-cash-in-another-currency) | Nothing converts cash by an order | A currency pair is an instrument, traded by an ordinary limit order | Slices B1–B3 |
| [C](#c-how-long-a-lot-has-been-held) | A lot has no time | An opening time on every lot | Slices C1–C2 |
| [D](#d-what-a-strategy-decided) | A decision leaves no record | A fixed-size record the strategy emits, committed with its turn | Slice D1 |
| [E](#e-when-proceeds-may-be-spent) | The text is silent on cash between fill and settlement | Document the rule that exists; add a settlement lag only for a venue that needs it | Slice E1 (documents); E2 is not built now |

The slices are numbered in [Slices and release boundary](#slices-and-release-boundary).

## What the library does today

These are the facts the five parts start from.

- **The report maps only listed contracts.** `orders_client.contracts` pairs a connector contract
  id with a node instrument ([`ContractSetting`](../../rust/crates/connector-client/src/settings.rs)).
  `QueryClient::position` returns no row for a holding whose contract is not configured, and the
  positions of the report are then not complete
  ([`query_client/answer.rs`](../../rust/crates/connector-client/src/query_client/answer.rs)).
  The portfolio compares every book position with the report, and every nonzero reported position
  the book does not hold is a difference, so an incomplete report never agrees
  ([`reconcile.rs`](../../rust/crates/portfolio/src/reconcile.rs)). The startup hold is released
  only after agreement
  ([node library, proof before a place leaves](node-library.md#proof-before-a-place-leaves)).
  This is the entry "Booking a trade made by hand" of [Not built yet](../architecture.md#not-built-yet).
- **A conversion is an accounting row.** `CashConversion` moves cash between two currencies as one
  fact with two legs and never touches a position or a lot
  ([`portfolio/src/conversion.rs`](../../rust/crates/portfolio/src/conversion.rs)). The only
  source is a row of kind `conversion` in the movements file
  ([`accounting-file/src/movements.rs`](../../rust/crates/accounting-file/src/movements.rs)).
  A strategy has no way to ask for one: its emitter has place, modify, cancel, timers, notices
  and holds only ([`strategy-engine/src/emit.rs`](../../rust/crates/strategy-engine/src/emit.rs)).
- **A lot is a quantity and a price.** `Position::lots` yields `(Decimal, Price)`
  ([`portfolio/src/position.rs`](../../rust/crates/portfolio/src/position.rs)). An adoption row
  has the columns evidence, instrument, quantity, cost and owner
  ([`accounting-file/src/adoptions.rs`](../../rust/crates/accounting-file/src/adoptions.rs)).
- **A strategy's decision leaves no record of its own.** A refused intent commits as a coded
  disposition, a notice is a level and an optional order id, and a decision to do nothing commits
  nothing ([`strategy-engine/src/emit.rs`](../../rust/crates/strategy-engine/src/emit.rs)). A strategy
  sees order facts without a quantity or a price, and no fill fact
  ([architecture, Strategy](../architecture.md#strategy-restricted-deterministic-callbacks);
  "A fill fact for a strategy" in Not built yet).
- **Cash.** A fill books cash at the fill. Risk requires booked cash, minus known waiting fees
  and the worst-case debits of its reservations, to cover a buy's debit, and it does not credit
  the proceeds of another working order
  ([`risk-engine/src/check.rs`](../../rust/crates/risk-engine/src/check.rs), `cash`).
- **Replay.** The replay revision is 3 and is written into each stream's manifest
  ([`node-app/src/config/chain.rs`](../../rust/crates/node-app/src/config/chain.rs)). A key that is
  absent from the configuration is left out of the manifest so that an older manifest keeps its
  bytes (the same file, `adoptions_sha256`). A change to a manifest value needs a new stream
  ([release plan](node-library.md#release-plan)).

## A. A holding the node does not trade

### Problem

An account holds a contract on purpose. No strategy may trade it and no rule of the node concerns
it. Today the report cannot contain it (above), so the positions are incomplete, the book never
agrees with the venue, and the startup hold of that account cannot be released.

### The mechanism

**Leave the contract out by configuration.** A new list names, for one book, a contract the node
neither lists nor trades and the quantity expected to be held. The node still asks for it in the
report and checks it, but gives it no identity inside the chain:

- it has **no `InstrumentId`**, no entry in `node.instruments`, no calendar, no data stream and
  no mark, so no strategy, rule, reservation, risk cap or order can name it;
- the query client recognises its contract id in a position row and turns the row into a
  *left-out observation*, which the portfolio compares with the configured quantity instead of
  with a book position;
- the observation is the only place the contract appears in the journal, as a report finding.

#### Alternatives considered

| Alternative | Why not |
|---|---|
| **List the contract as an instrument that no rule lets anyone trade** | It makes the contract a real instrument. It then needs a spec, a calendar, a mark and a data stream; it appears in a strategy's views; a position in it counts toward an account-scope risk cap and a reduce-only proof ([`risk-engine/src/check.rs`](../../rust/crates/risk-engine/src/check.rs), `reduces`, `positions`, `exposure`). "No rule lets anyone trade it" is a property of every present and future registration and rule, so a missing rule opens the door. A guarantee that holds by absence of a name cannot be broken by a wrong rule. |
| **Ignore unknown rows in the report** | Quantity changes and trades in the contract would be invisible, and a wrong contract id would pass as "left out". The report must be complete to agree; ignoring rows makes completeness meaningless. |
| **Adopt it with an owner of no strategy** | An adoption gives the position a book entry and lots, so it counts toward the account's position and exposure ([adoption source](../architecture.md#adoption-source)). That is exactly what must not happen. |
| **Net it out by a manual number in the book** | A second kind of book arithmetic with no evidence. |

### Configuration

New key under `orders_client`, next to `contracts`
([`connector-client/src/settings.rs`](../../rust/crates/connector-client/src/settings.rs)). It is
read by the same strict decoder; unknown keys are refused.

The [configuration schema](../../rust/crates/connector-client/config-schema.json) defines
`orders_client.left_out`, an array that defaults to empty. Each entry gives a positive integer
`conid`, a configured `book` (venue and account), the reported `currency` code and the signed
`quantity` as exact decimal text. Zero is refused because the account holds no such position.
See the [example manifest](../guides/example-manifest.json).

**Start-up refuses** (before any task starts, naming the key and no value):

- a `conid` that is also in `orders_client.contracts` or in a data stream, or listed twice for one
  book;
- a `book` that is not in `portfolio.books`;
- a left-out entry in a data-only configuration, or in a full configuration without
  `orders_client` (there is no report to check it against);
- a currency code that does not parse.

Values that differ between deployments are the three keys above. **Nothing that guards safety is
a setting**: there is no key that allows an order in a left-out contract, no key that counts it
toward a strategy, and no key that turns the check of its quantity off.

### The guarantees

- **No order can be placed in a contract that is left out, by any path.** A place needs an
  `InstrumentId` of the node's set: the emitter takes one ([`Proposal`](../../rust/crates/strategy-engine/src/emit.rs)),
  risk and execution look it up, and the connector's place command names the instrument by that
  id, never by contract id ([`connector-wire/src/orders.rs`](../../rust/crates/connector-wire/src/orders.rs)).
  A left-out contract has no id, so no code path can form the command. The refusal at start-up
  (disjoint from `contracts`) is what keeps the connector's own mapping from giving it one.
  **Test:** the whole set of refusals above, plus a property test over every place-building
  path in the production chain that no command names a left-out contract.
- **A left-out holding never counts toward a strategy's position, a reduce-only proof or a risk
  cap.** Risk reads positions from `Book` ([`risk-engine/src/holdings.rs`](../../rust/crates/risk-engine/src/holdings.rs)); the left-out
  quantity is not in a `Book`. **Test:** a book with a left-out contract of a large quantity
  gives a strategy the same position, the same `reduces` result and the same cap measurement as
  a book without it.

### What a venue report must contain

For a book to agree, the positions kind must be complete as today, and, for each left-out entry
of that book:

1. a position row for the contract, with the configured currency and **exactly the configured
   quantity**, is present;
2. no execution row of the report names the contract (below);
3. the currency's cash row is unaffected: the cash of the left-out holding is the account's cash
   and is booked or reported as it is today.

A missing row, another quantity or another currency is a new finding, `left_out_mismatch`, with
the contract id **not** in the text (the existing finding codes carry no amount or account:
[architecture, refusals and findings](../architecture.md#portfolio-accounting-and-venue-truth)).
It blocks agreement exactly as `position_mismatch` does.

### When the quantity changes, or the contract is traded

- **The venue's quantity changes** (a sale, a corporate action, a transfer): the report no longer
  matches the configuration, `left_out_mismatch` blocks agreement and the account keeps its
  hold. The way forward is the existing one for a change the book cannot represent: reconcile
  outside the node and **open a new stream with the new quantity** ([New stream procedure](node-library.md#release-plan)).
  There is no operator command that acknowledges a new quantity inside a stream (Q1): a changed
  quantity is always a new stream.
- **The contract appears in an execution:** a wire execution carries its contract id and the
  `instrument` of the place command that made it, if any
  ([`connector-wire/src/execution.rs`](../../rust/crates/connector-wire/src/execution.rs)); the
  query client lists one without an instrument as an unattributed execution that the books judge
  ([`answer.rs`](../../rust/crates/connector-client/src/query_client/answer.rs), `execution_row`).
  An execution whose contract id is a left-out entry is a finding of its own, `left_out_traded`, and not excusable by a
  classification: the node does not book the trade, and the cash it moved would be a second
  difference. The account holds until a new stream, as above.
- **The operator sees** the finding codes in the report result and the notice, the hold of the
  account, and a status line per left-out entry (configured, last reported quantity, agrees or
  not), through the same status the full profile already offers. No amount is in a notice.

### Effect on the journal

| Item | Effect |
|---|---|
| Replay revision | **Raise to 4.** The comparison of a report is part of replay: the same manifest and the same report can now give a different result. |
| Snapshot | The shape is unchanged. Mid-report, the session's existing defect marker saves a pending mismatch or other row defect and whether a trade was already reported. Its new values are `left_out_mismatch`, `left_out_traded`, `left_out_mismatch_and_traded`, `duplicate_row_and_traded`, `foreign_scope_and_traded` and `currency_and_traded`. A build lacking these values cannot read a snapshot containing one. The account hold persists in controls. The list stays in the manifest's `sections` and status readings are process-local. |
| Manifest | `orders_client.left_out` is part of `sections`. With an empty or absent list the manifest bytes are unchanged (the rule of `adoptions_sha256`). |
| Earlier streams | Not resumed: revision 4, shared by A, C and D, with E1 (B is revision 5; see [Effect on existing streams](#effect-on-existing-streams-and-replay)). A stream that uses none of the parts does not keep revision 3 either (Q3): one bump, new streams. |
| Rollback | Back to a v0.7.0 binary and its own stream; the stream written at revision 4 is refused by it. |

### Tests

In the page's convention ([test setup](node-library.md#optional-publication-and-the-full-profile)):

- **Start-up:** each refusal above, on a loaded configuration, with the key in the error and no value.
- **Query client, with the fake connector:** a position row of a left-out contract with the exact
  quantity gives a complete positions kind; another quantity, currency or a missing row gives
  `left_out_mismatch`; a left-out row never becomes a `ReportedPosition`.
- **Portfolio:** a book with a left-out contract agrees with a matching report and its strategy
  views, reduce-only proof and caps are identical to the same book without it.
- **Execution of the contract:** `left_out_traded`, no booking, the hold stays after a release attempt
  until a fresh stream.
- **Zero place calls** for a left-out contract at a recording orders port, repeated at the test
  connector.

## B. Cash in another currency

### Problem

Money arrives in one currency and instruments trade in another. The conversion exists only as a
row of the movements file that the operator writes after doing the conversion by hand outside
the node. A strategy cannot ask the venue to convert.

### The mechanism

**A currency pair is an instrument, traded by an ordinary limit order. Its fill books a
conversion.** Nothing in the order path is new: the pair has a spec, a tick and a lot, a strategy
proposes a limit order, risk reserves it, controls clears it, execution stages it and the
connector places it. What is new is only what the portfolio does with the fill.

#### Alternatives considered

| Alternative | Why not |
|---|---|
| **A conversion command of its own** (a new intent, a new command type, a new fact) | It would duplicate everything an order already has: idempotency, a reservation, approval, a dispatch guard, an unknown outcome, a lookup after restart, a fill with a price and a fee, and a place in the dispatch guard's proofs ([proof before a place leaves](node-library.md#proof-before-a-place-leaves)). Each would need its own tests and its own failure analysis. Venues also fill conversions the way they fill orders, with partial fills and a limit price. |
| **Keep the conversion in the movements file only** | It stays a manual step outside the node, which is the gap. It remains available. |
| **Market conversion at the venue's rate** | The emitter has no market order, because an unbounded price cannot satisfy a reservation and a collar ([architecture, Strategy](../architecture.md#strategy-restricted-deterministic-callbacks)). Not changed here. |

### The instrument

A pair is one definition in `node.instruments` with two new fields: `base` (the currency the
quantity is in) and the existing `currency` (the quote currency, which is the spec's settlement
currency in [`InstrumentSpec`](../../rust/crates/instruments/src/spec.rs)). A definition without
`base` is an ordinary instrument, unchanged.

- **Quantity** is in the base currency. Its `lot` is the smallest convertible amount.
- **Direction.** A buy of the pair buys base and pays quote; a sell sells base and receives
  quote. This is the only convention, so there is no second direction to confuse.
- **Limit and tick.** The limit is in quote currency per one unit of base, on the pair's `tick`.
  A buy's limit is the highest rate the strategy pays; a sell's is the lowest it accepts. The
  tick is the venue's, like any instrument's tick, and is set by the definition, never defaulted.

| Key | Type | Meaning | Default |
|---|---|---|---|
| `node.instruments[].definitions[].base` | currency code | Makes the instrument a pair; the quantity is in this currency. Must differ from `currency`. | absent (an ordinary instrument) |
| `node.instruments[].definitions[].base_scale` | integer 0–9 | Decimal places of the base currency, as `scale` is for `currency`. | required with `base` |

**Start-up refuses** a `base` equal to `currency`, a `base_scale` without `base`, a pair whose
`lot` is finer than the base scale, and a registration of a pair for a strategy that does not
list both currencies among its book's currencies.

### Risk: notional caps

Risk judges an order's notional in the instrument's settlement currency
([`check.rs`](../../rust/crates/risk-engine/src/check.rs)). For a pair that is the quote
currency, as today: notional = limit × quantity. The existing caps apply in that currency and
unchanged:

- **Cash.** A buy debits the quote notional, as for any instrument. A sell **debits the base
  quantity**, and today's `cash` check debits only a negative notional on a sell. For a pair the
  sell's debit is checked against the **base** currency's cash: the same rule applied to the
  currency that leaves, which the pair knows. *Without this a sell could convert cash that is not
  there.* The reservation stores the currency of its debit already
  ([`reservation.rs`](../../rust/crates/risk-engine/src/reservation.rs)).
- **Position rules and exposure caps** do not apply to a pair: a pair never opens a position (below).
  A rule that should still bound conversions, such as a largest amount in one order, is `max_order_notional`
  or the rate and period windows of risk, which already count orders of the instrument.
- The collar and the reference price use the pair's own mark. A pair has data like any
  instrument, or the order is refused for an unmarked reference.

### What the portfolio books at a fill

**Two cash balances and a fee, no position, no lot.** A fill of a pair for quantity q at price p
books `CashConversion::new(...)`: sold = −q·p of quote and bought = +q of base (reversed for
a sell). The fee is booked as any execution fee, in its own currency
([`portfolio/src/fee.rs`](../../rust/crates/portfolio/src/fee.rs)). The conversion id is derived
from the execution id, so a redelivered fill is a duplicate by the book's existing identity rules
and is not booked twice. The fill booking of `portfolio-engine`
([`fill.rs`](../../rust/crates/portfolio-engine/src/fill.rs)) is the one place that decides: it
checks `base` on the spec and takes the conversion path instead of changing a position. A position of a pair can therefore
never exist, so no strategy can be long a pair and nothing about it reaches a reduce-only proof or a position cap.

Today a conversion enters the book through the accounting input `AccountingInput::Conversion`
and its evidence id ([`accounting-file/src/movements.rs`](../../rust/crates/accounting-file/src/movements.rs)).
For a fill the evidence is the execution itself.

### What shadow does

Shadow withholds the place like any other order ([F6a](node-library.md#f6a-run-strategies-in-shadow)):
the command is committed, never sent, and closed as never sent in a later turn. Cash is not
changed because no fill arrives. A shadow run therefore shows the conversion order and its
reservation but not its effect on cash; this is stated, not hidden.

### What the simulator does

[`SimVenue`](../../rust/crates/sim-venue/README.md) fills a continuous order at the touch against
a bar or a quote ([`sim-venue/src/venue.rs`](../../rust/crates/sim-venue/src/venue.rs)). A pair gets
the same market with the pair's own bars, so its fill happens at the pair's rate and the
portfolio books the conversion. The simulator's report lists the pair's cash in both currencies
and no position row. No new simulator rule is needed beyond an instrument with `base`.

### The least the connector contract has to carry

Nothing specific to a broker enters the core's types. The wire already has what is needed:

- the place command names the instrument by its node id, a side, a quantity and a limit
  ([`CommandRequest::Place`](../../rust/crates/connector-wire/src/orders.rs)); the connector maps
  the pair's instrument id to its own contract exactly as it does for any instrument
  (`orders_client.contracts`);
- executions report the instrument, a quantity, a price and a currency
  ([`orders::Execution`](../../rust/crates/orders/src/ledger.rs)), and the positions of a report
  carry a security type string ([`connector-wire/src/execution.rs`](../../rust/crates/connector-wire/src/execution.rs));
- the **one addition**: a connector must **not** report a pair as a position row. A conversion's
  effect is in the account ledger's cash rows, which the report already reads. The contract text
  says so, and the query client drops a row whose contract is a configured pair, with a
  finding if its quantity is not zero. *No new field and no broker name enters a core type.*

### Configuration summary

The two keys under `node.instruments` above. Everything else is the configuration of an
ordinary instrument, a calendar and a data stream for the pair.

### Effect on the journal

| Item | Effect |
|---|---|
| Replay revision | Raise to 5, in the later release (see [Two boundaries](#two-boundaries)); a fill of a pair now changes cash and not a position. |
| Snapshot | Unchanged shape: the book already keeps conversions and their ids. |
| Manifest | `base` and `base_scale` are in the instrument definitions; with none present the bytes are unchanged. |
| Earlier streams | Not resumed: a stream at revision 3 or 4 is closed out and a new stream is started (Q3), as in A. |
| Rollback | As in A. |

### Tests

- **Instruments:** `base` equal to `currency`, missing `base_scale`, a lot finer than the base
  scale are refused; an ordinary instrument parses as before.
- **Risk:** a sell of a pair is refused when the base cash is short and passes when it is not;
  the order's debit is in the right currency; the notional caps count in the quote currency; a
  pair is exempt from position rules.
- **Portfolio:** a fill books both balances and a fee, never a position or lot; a redelivered fill
  is one conversion; a partial fill books in parts whose sum is the whole.
- **Shadow:** the order is withheld, the reservation freed, no cash changes, zero command requests.
- **Simulator and fake connector, with PG and JS:** place, fill by a script, restart in between,
  lose the answer after the venue acts, and check one conversion and one fee.
- **Report:** the pair never appears as a position row; its cash rows agree.

## C. How long a lot has been held

### Problem

A rule that depends on a lot's age (a minimum holding period, a tax rule) cannot be written. A
lot has a quantity and a price, and an adopted lot has no time.

### The mechanism

**An opening time on every lot.** A lot records the time it was opened: the time of the fill
that opened it (the execution's time, as booked) or the opening time of an adopted lot. A
strategy reads it through the book view it already has
([`strategy-engine/src/views.rs`](../../rust/crates/strategy-engine/src/views.rs)):
`Position::lots` yields the time with the quantity and the price.

#### Alternatives considered

| Alternative | Why not |
|---|---|
| **Deliver a fill fact to the strategy, which keeps its own ages** | The strategy would rebuild the book's FIFO and fall out of step with it on partial closes, adoptions and a redelivered execution, and "a fill fact for a strategy" is a separate open item of [Not built yet](../architecture.md#not-built-yet) with its own risk: a callback with a fill price and quantity is a new input to every strategy's state and its replay. The book already owns the lots and their order, so the age belongs with them. |
| **A time kept only in the adoption file** | An opened lot would still have no time. |

### Changes

- `Lot` gains an opening time. A fill that opens a lot stamps it with the **execution's time**;
  a partial close shortens the oldest lot and keeps its time; a reversal opens a new lot at the
  time of the fill. FIFO order is not changed. `Lot` and `Position` are in
  [`portfolio/src/position.rs`](../../rust/crates/portfolio/src/position.rs).
- The adoption file gets a column, `opened_at` (RFC 3339), read by the same CSV reader. The row of
  a lot says when it was opened ([`accounting-file/src/adoptions.rs`](../../rust/crates/accounting-file/src/adoptions.rs)).
  A file without the column, or with an empty cell, adopts the lot with **no known opening
  time**, and a rule that needs one must treat it as unknown (it is the strategy's decision
  whether unknown means old or means refuse; the library does not guess).
  The column is optional (Q2): an existing adoptions file keeps working.
- The time is exact to the instant: signed nanoseconds, as the journal already writes them
  ([architecture, journal format](../architecture.md#journal-format-storage-and-delivery)). Only
  what an execution carries is trusted: the node's clock is not substituted. A fill dated ahead
  is booked as stated ([Not built yet](../architecture.md#not-built-yet), "A bound on an execution's time").

| Key | Type | Meaning | Default |
|---|---|---|---|
| adoptions file column `opened_at` | RFC 3339 text, optional | When the lot was opened. | empty = unknown |

There is no node setting. The size of an adoption grows by one time for each of at most
seven lots; the fixed size of the input and the limit of 16 KiB per record
([journal format](../architecture.md#journal-format-storage-and-delivery)) are checked by the
size tests (`just decision-sizes`).

### Effect on the journal

| Item | Effect |
|---|---|
| Replay revision | Raise to 4. A lot's content, the snapshot's state and `Adoption` input all change. |
| Snapshot | **The state of a book changes shape**: each saved lot has a time. A snapshot written before cannot be decoded as the new one; the reader refuses an unknown version rather than defaulting. A stream resumes only by replay from genesis under the matching revision, which revision 3 does not offer, so the stream is a new one. |
| Adoption input | A new field with an explicit "unknown"; the digest of the adoption inputs in the manifest (`adoptions_sha256`) covers it, so an opening changed to add times is a changed opening and needs a new stream. |
| Earlier streams | **Not resumed.** The lot time cannot be recovered for lots already open. |
| Rollback | A v0.7.0 binary with its own stream. |

### Tests

- **Portfolio:** an opening fill stamps the lot; a partial close keeps the time of the remaining
  lot; a close across several lots removes the oldest first; a reversal opens at the fill's
  time; a duplicate fill changes nothing.
- **Adoption:** with and without the column, an empty cell, a malformed time, the digest changes
  when a time changes, and a redelivered adoption is a duplicate while a changed time is a
  conflict.
- **Views:** a strategy reads lots with times; a copy and restore of the book is equal.
- **Sizes:** an adoption of seven lots fits the fixed input size.

## D. What a strategy decided

### Problem

When a strategy's intents are refused, or it decides to do nothing, the journal does not say what
it decided. A shadow run cannot be compared with an expected decision, and an operator cannot read
the reason later.

### The mechanism

**A fixed-size record the strategy emits, committed with its turn.** The emitter gets one more
call, `record`, taking a small closed value; the node commits it as an output of the turn like
any other, with the strategy's tag and the turn's time. It is journalled, replayed and readable
with the existing reader ([`Config::open_reader`](../../rust/crates/node-app/README.md#read-a-stopped-nodes-journal)).

#### Alternatives considered

| Alternative | Why not |
|---|---|
| **Notices** | A notice is a level and an optional client order id ([`NoticeLevel`](../../rust/crates/strategy-engine/src/emit.rs)): there is no field for a reason, a number or an inputs. It is also for delivery to a destination, where it can be filtered, delayed or dropped, which a record of the decision must never be. A "decided to do nothing" has no order id. |
| **Free text** | Unbounded and not comparable; a decision turn works within fixed sizes ([architecture, decision turn](../architecture.md#the-decision-turn)) and a journal record is limited to 16 KiB. |
| **Derive the decision from state snapshots** | A snapshot is taken on demand, not per turn. |

### The record

A record is a fixed number of fields, all numbers or closed codes, no text:

- `code`: a strategy's own unsigned 16-bit decision code, meaning defined by the strategy's
  documentation (for example 1 = "no signal");
- `order`: an optional client order id the decision concerns;
- `values`: up to four signed 64-bit integers for the numbers the strategy wants kept (an
  indicator value in its own scaled units, a count);
- `instrument`: optional instrument id.

The emission counts toward the same per-callback emission limit as any output
(the emitter's budget in [`emit.rs`](../../rust/crates/strategy-engine/src/emit.rs)) so a record cannot exceed the bounds of a turn. A strategy that
emits none leaves its journal as it is: the record is opt-in.

**Not decisions of the library.** The record is not authority: it books nothing, proves nothing
and is not an input of any other engine. It is a fact in the journal and nothing else.

See [Recording a decision](../../rust/crates/strategy-engine/README.md#recording-a-decision)
and the [configuration schema](../../rust/crates/strategy-engine/config-schema.json) for
`strategy.registrations[].record`.

This is a **per-registration** setting because the volume of records is a deployment's choice. It
guards no safety: a record cannot change any decision.

### Shadow

A shadow run records exactly as a live one, because the record is an output of the turn and not a
command. It is the way to compare a shadow run with an expected decision: read the records of
the turns after the run and compare codes and values.

While the node runs, [query `projection_strategy_record`](../../rust/crates/strategy-engine/README.md#recording-a-decision)
by stream and strategy tag. The current projector writes one row per committed decision,
ordered by journal position (`seq`) when read with `ORDER BY seq`. D2 changes only the
read side. The journal and audit chain stay unchanged.

### Effect on the journal

| Item | Effect |
|---|---|
| Replay revision | Raise to 4. A new output kind exists. |
| Snapshot | Unchanged shape. |
| Records | A new output kind with its own message version; a reader that does not know it refuses it, as the journal's rule says for unknown tags. |
| Earlier streams | Not resumed, even where no strategy emits a record: revision 4 is shared by A, C and D (Q3), so a new stream is started, as in A. |
| Rollback | A binary that does not know the kind refuses a stream that holds one. Rollback needs a new stream. |

### Tests

- **Strategy engine:** a record is emitted, counted toward the emission limit, refused when `record` is off, and
  never changes the dispositions of other emissions in the same callback.
- **Node:** the record commits with its turn, survives restart and replay byte for byte, and
  appears in the reader.
- **Shadow comparison:** a scripted strategy that decides nothing for three bars leaves three
  records that a test reads and compares with the expected codes.
- **Sizes and allocations:** `just decision-sizes` and `just decision-allocations` pass with the new output.

## E. When proceeds may be spent

### Problem

Risk does not credit the proceeds of a working sell. A strategy that sells and then buys needs
to know when the proceeds are cash it may spend, and the documents do not say what the book's
cash means between a fill and its settlement.

### What the library does today

A fill books its cash **at the fill**: the book's cash is the balance as the venue's own ledger
reports it, and the report comparison checks exactly that
([`portfolio/src/reconcile.rs`](../../rust/crates/portfolio/src/reconcile.rs); the cash row of
`query_client` is the ledger's cash, "exactly as the broker states it":
[`answer.rs`](../../rust/crates/connector-client/src/query_client/answer.rs)). So **once a sell is
filled and booked, its proceeds are in booked cash and a later buy may spend them** under the cash
check. Only the proceeds of an order that is *still working* are not credited
([`check.rs`](../../rust/crates/risk-engine/src/check.rs), `cash`). The architecture page says
"do not credit unsettled proceeds of another working order" and settlement conventions "are not
silently approximated" ([architecture, Portfolio](../architecture.md#portfolio-accounting-and-venue-truth)),
but does not say what a user may rely on. That is the documents' gap.

### Alternatives considered

| Alternative | Why not |
|---|---|
| **A rule inside the book: proceeds count after a configured lag** | It is a convention the venue decides (some settle later, some allow trading against unsettled funds, some restrict it by account type). A number in the book would be right for one venue and wrong for another, and would put an unverifiable clock into the cash that is compared with the report, so the book would disagree with the venue's cash on purpose. |
| **What venue reports can tell about settled cash** | A connector can report more than the cash balance: the account values include `AvailableFunds` and `BuyingPower` ([`connector-wire/src/execution.rs`](../../rust/crates/connector-wire/src/execution.rs), `AccountValue`). The node reads the ledger's cash only and not these values. They are the venue's own statement of what may be spent and are the right source if a venue needs one. |

### The mechanism

1. **Say what is true today, in the documents.** The cash of a book is cash booked at the fill, and equals the venue's
   ledger cash when the report agrees. Proceeds of a filled sell are spendable by the cash check
   from the turn that books the fill. Proceeds of a working sell are never spendable. A venue
   that restricts spending of unsettled proceeds is outside this guarantee, and the operator
   must treat that as the venue's rule. (Slice E1: documents only.)
2. **If a deployment needs a venue's settled figure,** add one optional read and one check, not a
   book rule: a report value `settled_cash` per currency taken from the connector's account values
   by the contract's own mapping (the contract text names the value; no broker name is in the
   core), and a risk check `settled_cash_limit` that refuses a buy whose debit exceeds it. It is
   **off unless configured**. Slice E2 is **not built now** (Q4); E1 documents the rule that exists, and E2 is built only when a venue is named for which the ledger cash is not spendable.

| Key (E2 only) | Type | Meaning | Default |
|---|---|---|---|
| `risk.settled_cash` | boolean | Whether a buy must also be covered by the connector's settled figure. | `false` |

Start-up refuses `settled_cash: true` without an `orders_client` whose contract states the figure.
A stale figure refuses the buy (fail closed): the check treats a missing or old value as zero.

### Effect on the journal

| Part | Effect |
|---|---|
| E1 | None: documents only. |
| E2 | A new report row kind and a new refusal code; replay revision raised; snapshot unchanged unless the figure is stored (it is not: it is read in each report); earlier streams are not resumed (Q3). |

### Tests

- **E1:** a documented example is a test: fill a sell in the simulator, check the next buy's cash check passes from the
  turn that booked the fill, and that the proceeds of a working sell are not spendable.
- **E2:** a buy refused when the settled figure is short, passed when covered, refused when
  the figure is missing or stale; a stream without the setting does not change.

## Effect on existing streams and replay

All code changes of A, B, C, D and E (E2) change how the same manifest and input replay, or the
shape of a snapshot. Revisions are few: A, C and D (with E1, which changes no replay) ship under
**one new replay revision, 4**, in a release before sending; B ships later, beside sending (F6b) or
after it, at **revision 5** (see [Two boundaries](#two-boundaries)). Revision 4 comes first, so the
sending release already runs at revision 4 or 5. The replay guard ([R](node-library.md#r-check-replay-rules-before-restore))
refuses a stream written under another revision before it loads a snapshot.

| Release | Slices | Existing journals |
|---|---|---|
| The release before sending (v0.8.0, released; boundary 2 of [Q7](#the-maintainers-answers)) | D1, D2, C1–C2, E1, A1–A2 | Revision 4. Streams written at revision 3 are **not resumed**: a stream that must continue stays on its v0.7.0 binary until it is closed out, and the new one is started by the [new stream procedure](node-library.md#release-plan) with the same opening cash and adoptions (and, with C, the opening times). Snapshots change shape (C), so no snapshot of revision 3 is read. Rollback is the binary and stream of the earlier release. |
| The sending release (proposed v0.9.0), after the one above | F6b, with B1–B3 if they ship in it | Revision 4, or 5 when B ships in it. A revision 3 stream is resumed by neither this binary nor the one before it: a deployment moves to v0.8.0 on a new stream first, and sending then starts its own separate stream ("Send always starts a separate stream"). |
| A release after sending, if B did not ship with it | B1–B3 | Revision 5, because they change fills and risk outputs. Streams written at revision 3 or 4 are not resumed; the [new stream procedure](node-library.md#release-plan) applies as above. Rollback is the binary and stream of the earlier release. |
| later | E2 | Not built now (Q4). A new revision only if it is built later. |

**Why not resume.** C changes the shape of a lot, which replay rebuilds from genesis; the
other parts change outputs and comparisons. No part is neutral for an old journal, and the
journal rules refuse to default unknown versions ([journal format](../architecture.md#journal-format-storage-and-delivery)).

## Slices and release boundary

Each slice is separately buildable and reviewable. The columns follow the
[slice tables](node-library.md#optional-publication-and-the-full-profile): PG is PostgreSQL, JS is
NATS with JetStream, connector tests use fakes.

| Slice | Needs | Public change | Crates | Services |
|---|---|---|---|---|
| **E1** | — | Document cash between a fill and settlement, with a test that pins it | `docs`, `risk-engine` tests | — |
| **D1** | — | `Emitter::record`, `strategy.registrations[].record`, the new output kind | `strategy-engine`, `node`, `node-app` | PG |
| **D2** | D1 | Read decisions from `projection_strategy_record` while the node runs | `projections-postgres`, `node-app`, `strategy-engine` docs, `adapter-acceptance` tests | PG, JS |
| **C1** | — | A time on every `Lot`; `Position::lots` yields it | `portfolio`, `portfolio-engine`, `strategy-engine` views | — |
| **C2** | C1 | `opened_at` in the adoptions file and `Adoption` | `accounting-file`, `node-app` | PG |
| **A1** | — | `orders_client.left_out`, the left-out observation, `left_out_mismatch` and `left_out_traded` | `connector-client`, `portfolio-engine`, `node`, `node-app` | PG |
| **A2** | A1 | Status of each left-out entry; the refusal and zero-place tests at the connector | `node-app`, `adapter-acceptance` | PG, JS |
| **B1** | — | `base` and `base_scale` on an instrument definition; the pair's spec | `instruments`, `node-app` | — |
| **B2** | B1 | Risk's cash check on the base currency for a sell; the booking of a fill as a conversion | `risk-engine`, `portfolio`, `portfolio-engine` | — |
| **B3** | B2 | Simulator, shadow, report rule (no position row for a pair) and the end-to-end test | `sim-venue`, `connector-client`, `adapter-acceptance` | PG, JS |
| **E2** | E1 | Optional settled-cash check; not built now (Q4) | `connector-wire`, `connector-client`, `risk-engine` | PG |

**Order.** E1, D1, C1 and A1 do not depend on each other and can proceed together. C2 follows
C1; A2 follows A1; B1 to B3 are a chain. E2 waits for a venue that needs it (Q4).

### Two boundaries

The maintainer chose boundary 2 ([Q7](#the-maintainers-answers)); boundary 1 is kept below as
the option that was weighed. A deployment that runs in shadow meets D1, C1, C2, E1 and, for an
account that holds a left-out contract, A1 to A2 first: they let a shadow run be judged (a strategy's own record, lot
ages, a book that does not count a contract it does not trade). None of them depends on
sending. B1 to B3 matter once orders are placed, and so belong beside sending.

| | Boundary 1: one release, after sending (not chosen) | Boundary 2: a release of its own before sending (chosen) |
|---|---|---|
| Releases | The sending release (F6b) unchanged; a release after it takes A1–A2, B1–B3, C1–C2, D1, E1. | A release before sending takes D1, C1, C2, E1, A1–A2. B1–B3 follow beside sending or after it. |
| Replay revision | The release after sending ships revision 4. | The earlier release ships revision 4. B1–B3 ship revision 5 (they change fills and risk outputs), together with sending if sending bumps the revision itself. |
| New streams for a deployment that runs in shadow, then sends, and adopts every part | Two: sending starts a separate stream at the sending release ("Send always starts a separate stream", [release plan](node-library.md#release-plan)), and revision 4 starts another at the later release. | Two if B ships with sending: the earlier release starts one (revision 4), and the release with B and sending starts one (revision 5, and sending's own stream is that one). Three if sending is enabled before B: the earlier release, sending, then B. |
| New streams for a deployment that never sends | One, at the later release. | Two: the earlier release (revision 4) and the release with B (revision 5). A deployment that skips the first goes through one. |
| What a user can do after the release that they could not before | After the later release: every part at once, including a conversion order and a left-out holding, after sending is already available. A shadow run is judged on the old rules until then. | After the earlier release: judge a shadow run with a strategy's record, lot opening times and a left-out contract in the book. After the later one: place a conversion order. |

**Decision: boundary 2.** The slices a shadow run needs are independent of sending, so
waiting for sending to be built, reviewed and released only delays the judgement they exist
for. The counts support the choice: for a deployment that shadows, sends and
adopts every part, boundary 2 costs the same two streams when B ships with sending (three if
sending comes first), and one more only for a deployment that never sends; and the
[new stream procedure](node-library.md#release-plan) already covers each stream; the first
release also takes the part of the revision bump that C needs (the snapshot shape), so B
adds only output differences. The page's earlier recommendation of one release was withdrawn
for this reason. The smaller alternative, a revision-neutral patch with E1 only, is rejected
for both: it leaves everything a shadow run needs until after sending.

## The maintainer's answers

The questions below were put to the maintainer with the options and recommendations shown; the
options and recommendations stay as the record of what was weighed. The answer column is the
decision, and the rest of the page states it.

| # | Question | Options | Recommendation | Answer |
|---|---|---|---|---|
| Q1 | How does an operator accept a changed quantity of a left-out holding? | (a) A new stream with the new configured quantity. (b) An operator command, journalled, that sets the expected quantity inside a stream. | (a) for the first release: it adds no input and no state, and a change to a held contract is rare. Revisit (b) if streams are being replaced for this reason. | (a): a new stream with the new configured quantity. |
| Q2 | Is `opened_at` required in the adoptions file? | (a) Optional, empty means unknown. (b) Required from the first release that carries C2. | (a): an existing opening file keeps working, and a rule that needs a time can refuse an unknown one. | (a): optional; empty means unknown. |
| Q3 | Can the revision bump be avoided for a stream that uses none of the five parts? | (a) No: one bump, new streams. (b) Make each part's replay differences conditional on its configuration, so such a stream keeps revision 3. | (a): C changes the snapshot shape for everyone, and conditional replay is a second set of rules to test. | (a): no; one bump, new streams. |
| Q4 | Is a settled-cash figure (E2) wanted? | (a) Not built; document E1 only. (b) Build E2 behind its setting. | (a) until a venue is named for which the ledger cash is not spendable. | (a): not built now; E1 is documented. |
| Q5 | Should a conversion also be allowed as an order that a strategy cannot size in base units (an amount in the quote currency)? | (a) No: quantity is always in base. (b) Add an amount-in-quote form. | (a): one convention, no second path to test. | (a): no; quantity is always in base. |
| Q6 | May a pair be registered to a strategy that also trades other instruments? | (a) Yes. (b) A pair needs its own registration. | (a): the pair has no position, so the strategy's views are unaffected. | (a): yes. |
| Q7 | Where is the release boundary? | (a) One release after sending for every slice but E2. (b) A release before sending for D1, C1, C2, E1, A1–A2 (revision 4), and B1–B3 beside sending or after (revision 5). | (b): a shadow run needs those slices to be judged and they do not depend on sending; a deployment that shadows, sends and adopts every part goes through two new streams under (a), two under (b) when B ships with sending and three when sending comes first; one under (a) and two under (b) if it never sends. See [Two boundaries](#two-boundaries). | (b): a release before sending (proposed v0.8.0) for D1, C1, C2, E1 and A1–A2 at replay revision 4; B1–B3 beside sending or after, at revision 5. |

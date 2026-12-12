# portfolio-engine

The portfolio engine's partition: one bounded [`portfolio::Book`](../portfolio/README.md) for each
configured venue and account, kept in the node's state banks, and booked through the one fill
path of [`orders`](../orders). It does no I/O and has no order logic. The book stays the
only owner of lots, positions, cash and realized profit; this crate keeps no balance of its own.

## Booking a fill

`PortfolioState` is an `orders::FillBook`. It picks the book of the execution's venue and account
and passes the `Booking` on to it, so only `NewExecution::apply` can change a book. `fill` does
that and then emits a `PortfolioChange` through your `Output`: the execution and order ids, side,
filled quantity and price, and, read from the book after the booking, the signed position, the
cash in that currency, the instrument's realized profit (before fees) and the book's revision. A
refused fill changes no order, book or ledger and emits nothing; a duplicate never gets here.
A fee the booking applied follows as its own `fee` fact.

In a [`node`](../node/README.md), execution does not call `fill` itself. It is given the books as
a `node::Books` in `Engines::fill`.

| `BookingError` | When |
|---|---|
| `UnknownBook` | no book is configured for the execution's venue and account |
| `RevisionExhausted` | the book's revision cannot go higher |
| `Book(ApplyError)` | the book refused the fill, for example because it is full |

## Fees and cash movements

An `AccountingInput` is a fee for an execution, a cash movement or a
[conversion](../portfolio/README.md#conversions) of cash between two currencies, each with its own
id and evidence, a `Confirmation` that an execution was booked, a `Classification` of a foreign execution, or an
[`Adoption`](#adopting-positions-an-account-already-holds).
`accounting` admits it through the book, if the source it came from is bound to that book for its
kind. A fee whose execution the execution ledger has recorded is applied at once. Otherwise it
waits: cash is unchanged, `Book::waiting_amount` holds the amount, and booking the execution
applies it, with every other fee waiting for that execution, in the same step as the fill.

| Outcome | Facts and requests |
|---|---|
| Applied or waiting | `fee` or `movement`, with the book's cash, totals, net income and revision |
| Conversion applied | `conversion`, with both legs, each currency's cash and conversion total, and the revision |
| Conversion of a currency the book has no cash in | `refused` with `CurrencyNotHeld` |
| Identical redelivery | `refused` with `Duplicate`; no deadline restarts |
| Same id, other contents | `refused` with `Conflict`, and an `alert` for the account |
| Unbound source, no such book, dated in the future | `refused` |
| Grace passed | `fee` with `Overdue` once, and one `alert` for the account per firing |

Each book has one timer, armed through `Output::fee_timer` for its earliest waiting deadline;
give its firing to `fee_timer`. The deadline is the first admission's time plus
`fee_execution_grace`. A late fill still applies an overdue fee; nothing here releases a hold.
In a [`node`](../node/README.md) an alert is a request for an account-wide halt, and the
[node's README](../node/README.md#fees-and-cash-movements) says how an overdue fee's hold is
placed in controls and released. A full table or
failed arithmetic is an error: discard the turn.

A fee for an execution the ledger no longer remembers waits until a `Confirmation` arrives from a
source bound to the book for `confirmation`. It names the execution, its order and the retained
record that shows the booking, books no fill, and applies every fee waiting for the execution in
fee-id order. With none waiting it is refused as `NothingWaiting` and not remembered, so send it
after the fee. The source vouches for the booking: bind only one that holds that record. A source
bound for `confirmation` may be bound for no other kind of that book, so the source of a fee cannot
vouch for the execution the fee names; the settings check refuses a book that tries.

## Adopting positions an account already holds

A new stream starts from its opening cash with no positions. An `Adoption` is an accounting
input that gives one instrument's lots, as [`Book::adopt`](../portfolio/README.md#adopting-existing-positions)
takes them, with an evidence id and optionally the strategy that owns them. `accounting` accepts
it only from a source bound to the book for the kind `adoption`, and only with what the
composition passes in `AdoptionTerms`:

| `AdoptionTerms` | Meaning | Refusal when it is not so |
|---|---|---|
| `opening` | the stream's start-up hold has never been released | `OutsideOpening` |
| `spec` | the rules of the instrument, `None` if the book's set does not have it | `UnknownInstrument` |
| `owner_registered` | a named owner is a strategy registered for the account and instrument | `UnknownOwner` |

The default terms refuse every adoption, so a composition that does not adopt passes
`AdoptionTerms::default()`. Past the terms, the book's result is published: `Applied` as one
`adopted` fact, an `AdoptionChange` with the signed position, its open lots, its cost basis and
the book's revision, never the lots; an identical redelivery as `refused` with `Duplicate`; the
same evidence with other contents as `Conflict` and an `alert`; lots that are not valid as
`InvalidAdoption`; an instrument whose position adoptions did not make as `PositionHeld`. A
further adoption of an instrument appends its lots, one sign and one owner throughout. Too many
lots fail the turn with
`ApplyError::CapacityReached(Capacity::Lots)`, as a full table does for a fee. An adoption makes
an agreement of an earlier report out of date and leaves a comparison under way unaligned.

Quantities are not taken on the record's word. The books are compared with the venue's report as
ever, and an adopted position that differs from it is a position mismatch. Unit costs are
checked against nothing. An execution the venue lists from before the adoption is `Foreign`
unless a `Classification` recorded it as `PreAdopted`.

## Reports

A venue's report of one account is compared with the book as it stood at the report's cutoff.
Nothing a report says changes a balance.

1. `report_begin` opens it, when the venue is asked. The cutoff must not be earlier.
2. `report_row` stages each position, cash and execution row. A repeated row, an execution of
   another account or a currency with two definitions makes the report `Defective` and asks for
   a halt at once.
3. `report_end` takes the marker. Positions, cash and the execution window are each asserted
   complete; only then does an omitted row mean zero. The book is copied and compared in steps
   of `portfolio.capacity.comparison_step`; call `report_continue` while `report_pending` asks.

Each difference is a `ReportFinding`, with one halt of the account per report, and the report
ends in one `ReportSummary`:

| `ReportResult` | When |
|---|---|
| `Agreed` | complete, aligned, no difference |
| `Differs` | a position, cash, currency or conflicting execution differs, or an execution is foreign |
| `Missing` | a new report was asked for before the end marker arrived |
| `Incomplete` | not asserted complete, rows missing or more than the capacity, observed before it was asked for, or superseded while being compared |
| `Unaligned` | the book holds a fact effective after the cutoff, a fee effective by the cutoff is still waiting, such an input arrived during the comparison, or the ledger may have dropped a reported execution during it; ask again |
| `Stale` | the cutoff is `report_max_age` old or more |
| `Defective` | see above |

A waiting fee alone asks for no halt: its own grace governs. A cash difference between zero and
the sum of the fees waiting in its currency by the cutoff, with the venue holding less than the
book, is therefore not listed. Any cash difference beyond that, and every position difference, is
listed and halts whether or not a fee waits.

`PortfolioState::reconciled_since` says whether a report with a cutoff after a given time agreed
and still holds. A fee, movement, conversion or fill effective by that cutoff, admitted afterwards, or a
later report that differs, makes it out of date. It expires `report_max_age` after the cutoff:
give the firing of `Output::report_timer` to `report_timer`, which asks for a halt.

**Executions the ledger does not know** are foreign. A `Classification`, an accounting input from
a source bound for `foreign_evidence`, records that one is `Excluded` from the accounting scope
or was `PreAdopted`; it is listed for audit and is no difference. It excuses nothing else: no
position or cash difference and no conflicting id. The same evidence again is a duplicate and
another decision for the same execution is a conflict.

## Settings

The `portfolio` settings are in the [configuration reference](../../../README.md#configuration-reference).
`Settings` is the partition's `cache::State` configuration; `PortfolioState::try_new` refuses no
books, a repeated venue and account, an invalid opening balance, and any limit the book itself
refuses. All of the books' storage is reserved there: booking and `copy_from` do not allocate.

A book starts flat with its opening cash. To start it with holdings that already exist, send
an [adoption](#adopting-positions-an-account-already-holds).

## Snapshots

`PortfolioState` is `node::Persist`, so a node with this partition can be `node::Durable`. The
saved form holds every book's cash, positions, FIFO lots and revision, the fees, movements and conversions it
remembers, their totals, the adoptions it has applied and each waiting fee's admission time,
deadline and status, and its reports: a report under way with its frozen book, the last agreement and the foreign evidence.
Restoring goes
through
`restore_book`, which uses `Book::restore`: the configured books must all be there, in order,
within their limits, or the node refuses the snapshot. A snapshot in the earlier form, without
fees, movements and adoptions, is refused too.

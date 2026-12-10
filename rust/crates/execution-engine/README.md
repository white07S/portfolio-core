# execution-engine

The execution partition of a trading node. It owns each order's life from the cleared order to the
last fill, and does no I/O: nothing here sends anything.

```text
ClearedOrder ──place──▶ PendingNew + a staged place Command
AwaitingOrder ──await_approval──▶ WaitingForApproval ──place──▶ PendingNew (or approval_ended ──▶ NeverSent)
cancel request ───────▶ a staged cancel Command (the order waits for the venue)
venue order fact ─────▶ the orders lifecycle
execution ──fill──▶ ExecutionLedger::admit ──▶ NewExecution::apply ──▶ order and books
refused command ──────▶ NeverSent
delivery result ──────▶ delivered, refused, or unknown (halt and a read-only query)
venue "not seen" ─────▶ a retry decision
order report ─────────▶ differences, and Agreed, Differs or Incomplete
```

`ExecutionState` is a `cache::State`, so a node copies it between turns without allocating, and a
node can snapshot it.

## Commands

A `Command` is opaque and move-only: only the partition makes one. A place takes its venue,
account, instrument, side, quantity, limit and phase from the cleared order, and keeps that proof
so the node can check it again before the command leaves the turn.

- **Ids.** Command ids are `<execution.id_namespace>-<number>`; the number is part of the saved
  state, so an id is never made twice. A saved state whose number is below that of one of its
  command ids is refused, and so is a venue report of an unknown outcome for an id of this
  namespace that was never made. The client order id is the proposal's.
- **Deadlines.** A place has the clearance's deadline; give `ExecutionState::command_ttl` to
  controls' clearing, which bounds it. A cancel has the time of the request plus
  `execution.command_ttl`. Both are rounded down to the millisecond.
- **Cancels.** One is outstanding per order; a repeated request stages nothing. A new one is
  staged after a definitive refusal, or after the deadline when no unknown outcome is recorded.

## Approval waits

An order that needs approval is recorded `WaitingForApproval` with no command and no command id.
The cleared order of the same terms and reservation, which controls gives after the approval and
risk's recheck, approves it and stages its place. `approval_ended` closes it as `NeverSent` when
the approval is denied, expires, is withdrawn or the recheck fails, and a cancel of a waiting
order closes it at once.

## Fills

`ExecutionState::fill` is the only way a fill reaches an order. A repeated execution changes
nothing. An unknown order, a conflicting or too old execution and a fill the order cannot take
change nothing, are reported and ask for a halt of the venue account. A fill beyond the order's
quantity is booked in full, reported and asks for the same. A full ledger or books that refuse
fail the turn.

## Delivery outcomes

Each staged command keeps a `SendState`. Give `ExecutionState::delivery` what sending it came to,
with the command id and the client order id:

- `Success` records delivery only; the order waits for the venue's facts.
- `Refused` is definitive: a refused place makes its order `Rejected`, a refused cancel allows a
  later one.
- `Unknown` keeps the order and its reservation, asks for a halt of the venue account and records
  a `Query::Command` under the original ids. It is never turned into a refusal, and an unknown
  cancel is not replaced, however old.

Only the venue's correlated facts settle an unknown command: an order event or a fill for a place,
`CommandConfirmed` or `CommandRefused` for a cancel. A result such a fact has overtaken changes
nothing, and a command whose outcome is not simply "staged" cannot be recorded as never sent.

A `Query` is a record of the turn, so nothing is asked before the turn commits. The port that asks
it is the composition's; this crate has none.

## Retrying

`ExecutionState::not_found` takes the venue's answer that it had not seen a command at
`observed_at`, and `Retry::decide` is the rule: `Resend` only for an unknown command, before its
original deadline, seen no earlier than the outcome was recorded, and from a venue that
guarantees (`VenueGuarantees`) that absence is final or that the same command id takes effect at
most once. By default a venue guarantees nothing. The decision sends nothing: a resend keeps the
id and payload and needs a new clearance on current state, and staging one is not here yet.

## Order reports

`ExecutionState::reconcile` records a `Query::Report` for an account's open orders and the
executions the ledger still remembers. Give every row of the answer to `report_row` and the end
marker to `report_end`. Only then is the report compared, both ways:

- a listed order that is unknown here, or not open here with the same quantity, filled amount and
  phase;
- a listed execution the ledger does not hold, or holds with other contents;
- in a complete report only, a working order that is not listed;
- every command whose outcome is unknown.

Each is refused with its ids, one halt of the account is asked for, and the missing and unknown
commands are asked about again. A report changes no order: absence from a list is not a cancel,
and a missing execution is booked only through `fill`. A report that is not asserted complete,
has another number of rows than its end says, lists an order twice or has more compared rows than
`execution.capacity.report_rows` is `Incomplete`. One report is staged at a time.

A report is compared against the state when its end arrives, so facts after the venue's cutoff
show as differences. The turn that ends a report emits up to one refusal for every row and every
order of the account, plus its queries: size the node's `messages` and `outputs` for that, or the
turn fails.

## Capacity

The partition holds at most `execution.capacity.orders` orders and evicts none yet, closed ones
included. A new order beyond that fails the turn.

## Not here yet

Modifications, the port that asks a `Query`, staging a resend, periodic reconciliation and its
timeout, and the sweep that cancels on a halt.

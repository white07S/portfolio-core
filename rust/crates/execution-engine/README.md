# execution-engine

The execution partition of a trading node. It owns each order's life from the cleared order to the
last fill, and does no I/O: nothing here sends anything.

```mermaid
flowchart LR
  cleared["ClearedOrder"] -- place --> placed["PendingNew + a staged place Command"]
  awaiting["AwaitingOrder"] -- await_approval --> waiting["WaitingForApproval"]
  waiting -- place --> pending["PendingNew"]
  waiting -- approval_ended --> never["NeverSent"]
  cancel["cancel request"] --> staged["a staged cancel Command (the order waits for the venue)"]
  fact["venue order fact"] --> lifecycle["the orders lifecycle"]
  execution -- fill --> admit["ExecutionLedger::admit"] --> apply["NewExecution::apply"] --> books["order and books"]
  refused["refused command"] --> unsent["NeverSent"]
  delivery["delivery result"] --> outcome["delivered, refused, or unknown (halt and a read-only query)"]
  unseen["venue #quot;not seen#quot;"] --> retry["a retry decision"]
  report["order report"] --> differences["differences, and Agreed, Differs or Incomplete"]
  kill["committed kill"] --> marked["marked orders, then bounded steps of cancel Commands"]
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

`record_book_revision` keeps, beside the proofs a place was made under, the revision of the
account's book it was cleared against, so that a check before sending can tell that the book has
changed since.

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

`ExecutionState::association` is read-only. It confirms, from a retained record of a booked
execution, that the execution belongs to an order the partition holds, for a fee that arrives
after the ledger dropped it. It books nothing and keeps the duplicate protection. Past the
ledger's horizon it takes your record's word that the execution was booked. A
[reclaimed order](#capacity) has no association.

## Delivery outcomes

Each staged command keeps a `SendState`. Give `ExecutionState::delivery` what sending it came to,
with the command id and the client order id:

- `Success` records delivery only; the order waits for the venue's facts.
- `Refused` is definitive: a refused place makes its order `Rejected`, a refused cancel allows a
  later one.
- `Unknown` keeps the order and its reservation, asks for a halt of the venue account and records
  a `Query::Command` under the original ids. It is never turned into a refusal, and an unknown
  cancel is not replaced, however old.

Where nothing will report what sending a command came to, `ExecutionState::undelivered` records
it as `Unknown`, once: a command that is no longer staged, or whose order is closed, is left as it
is.

Only the venue's correlated facts settle an unknown command: an order event or a fill for a place,
`CommandConfirmed` or `CommandRefused` for a cancel. A result such a fact has overtaken changes
nothing, and a command whose outcome is not simply "staged" cannot be recorded as never sent. An
unknown cancel is not replaced, and a local refusal that arrives late does not forget it.

A result correlates by command id and client order id: with the order's place, its current
cancel, the last cancel that was refused or replaced, or a command the order holds as
unresolved. Anything else, an id never issued or another order's included, is refused and asks
for a halt.

A `Query` is a record of the turn, so nothing is asked before the turn commits. The port that asks
it is the composition's; this crate has none.

## Retrying

`ExecutionState::not_found` takes the venue's answer that it had not seen a command at
`observed_at`, and `Retry::decide` is the rule: `Resend` only for an unknown command, before its
original deadline, seen no earlier than the outcome was recorded, and from a venue that
guarantees that absence is final or that the same command id takes effect at most once
(`VenueGuarantees`). The decision sends nothing: a resend keeps the id and payload and needs a new
clearance on current state, and staging one is not here yet.

`ExecutionState::absent` settles an unknown command that the venue has not seen, where the venue
guarantees `absence_is_final` and looked no earlier than the outcome was recorded: a place closes
as `NeverSent` and a cancel counts as refused. A composition that resends under that guarantee
must not call it for the command it resends.

What a venue guarantees comes from the settings alone, so the manifest records it and a replay
decides the same without asking an adapter:

```json
"venues": [{"venue": "V1", "behaviour": {"duplicate_send": "idempotent", "absence_is_final": false}}]
```

`behaviour` is the table of the connector client's `orders_client.behaviour`. `duplicate_send:
"idempotent"` and `absence_is_final: true` each make a resend safe. `"refused"` does not: the
refusal of a second send would be taken as the refusal of the command, whose first send may be
working. A venue that is not listed guarantees nothing.

**Migration.** `ExecutionState::not_found` no longer takes `VenueGuarantees`. Remove the argument
and list in `execution.venues` each venue whose guarantees the composition passed; without it
every unknown command stays unknown. Code that builds `Settings` adds `venues`. Replaying a
journal under a manifest that does not declare what was passed then can differ from what it
recorded.

## Order reports

`ExecutionState::reconcile` records a `Query::Report` for an account's open orders and the
executions the ledger still remembers. Give every row of the answer to `report_row` and the end
marker, with the venue's cutoff, to `report_end`. Only then is the report compared, both ways:

- a listed order that is unknown here, or not open here with the same quantity, filled amount and
  phase;
- a listed execution the ledger does not hold, or holds with other contents;
- in a complete report only, a working order that is not listed;
- every command whose outcome is unknown.

Each is refused with its ids, one halt of the account is asked for, and the missing and unknown
commands are asked about again. A report changes no order: absence from a list is not a cancel,
and a missing execution is booked only through `fill`. A report is `Incomplete` if it is not
asserted complete, has another number of rows than its end says, lists an order twice, has more
compared rows than `execution.capacity.report_rows`, or has a cutoff before the time it was
asked for (by the node's clock, so a venue clock that runs behind gives `Incomplete`). One report
is staged at a time.

One turn compares at most `execution.capacity.report_step` rows and orders, from a saved cursor.
While more remain, `Output::report_pending` is emitted: call `report_continue` in a later turn.
In `node` that is `Fact::ReportPending`, answered by the runner admitting
`LifecycleInput::ReportContinue`, which the composition requests. The result is emitted only once
everything is compared, so keep anything that waits for reconciliation held until then. Orders
placed after the end marker are not part of the comparison.

The rows are compared with the state of the turn that compares them, so facts after the venue's
cutoff show as differences. One turn emits at most `report_step` times
`4 + 2 * (2 + MAX_UNRESOLVED)` refusals and queries, plus a halt and the result or
`report_pending`: size the node's `messages` and `outputs` for that, or the turn fails.

`ExecutionState::report_agreement` is the evidence that an account's latest report ended
complete and agreeing, with its request id, when it was asked for and its cutoff. It is gone as soon as another
report of the account is asked for. At most `MAX_REPORT_AGREEMENTS` accounts are remembered; one
more forgets the one asked for longest ago. A snapshot keeps them.

## Kill switch

The halt is controls' (`ControlsState::kill`); the sweep that follows it is here.

1. `kill(scope)` marks every order of the scope (node, account, strategy or instrument) that may
   still be open. It stages nothing, so the halt is committed before any cancel leaves.
2. `Output::sweep` says how many marked orders are `due`. While that is not zero, call `sweep` in
   a later turn. In `node` that is `Fact::Sweep`, answered by the runner admitting
   `LifecycleInput::SweepContinue`, which the composition requests.
3. Each turn looks at no more than `execution.capacity.sweep_step` orders of the table, marked or
   not. A marked working or unknown order gets a cancel with a new command id, none while one is
   outstanding; a waiting order closes as `NeverSent`; a place of unknown outcome is also asked
   about. `kill` itself reads the whole table once, to mark every order in the turn of the halt.

A requested cancel closes nothing. An order is resolved once it is closed at the venue, or was
never sent, with no command of unknown outcome. A cancel of a swept order that is refused, never
leaves, or has an unknown outcome is reported as `CancelIncomplete`. A later kill visits the
unresolved orders again, which replaces a refused cancel but never an unknown one. A cancel that
passes its deadline with no result at all is reported by nothing; `unresolved` still counts its
order.

`sweep_progress` also counts the marked orders that are `unresolved`; it reads the whole table, so
ask it when you need that, not every turn.

A turn goes on after the last client order id the one before looked at, and a new kill starts again
from the first order. The marks and that cursor (`sweep_cursor`, given back with `restore_sweep`
after `restore`) are saved with the orders. After a restart or a failed sweep turn, call `sweep` again
while `sweep_progress().due` is not zero. `ExecutionState` is controls' `SweptOrders`, so a
kill's hold can be released only once every order of its scope is resolved. One turn emits at
most `sweep_step` times three values, and the number due: size the node's `messages` and `outputs`
for that.

## Capacity

The partition holds at most `execution.capacity.orders` orders. A new order that finds it full
first reclaims every closed order that may leave: one with no command of unknown outcome and no
cancel of a kill still due, about which nothing has been taken for longer than
`execution.closed_order_retention` (by default, and at least, `execution.ledger.retention`). If
none may, the turn fails. So size the capacity for the open orders and those closed within the
retention. The rule, and what a late report, fill or fee for a reclaimed order does, is in
[the architecture](../../../docs/architecture.md#reclaiming-closed-orders).

- A reclaimed order is gone from `order` and `orders`, and from what strategies are shown.
- Do not use a client order id again: an id that has left is accepted as new.
- An order from a node snapshot made by an earlier version is never reclaimed.

## Not here yet

Modifications, the port that asks a `Query`, staging a resend, periodic reconciliation and its
timeout.

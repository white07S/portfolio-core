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

## Capacity

The partition holds at most `execution.capacity.orders` orders and evicts none yet, closed ones
included. A new order beyond that fails the turn.

## Not here yet

Modifications, delivery outcomes and their queries, reconciliation, and the
sweep that cancels on a halt.

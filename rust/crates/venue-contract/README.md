# venue-contract

The checks every venue adapter must pass, written once and generic over the venue. The crate has
no venue logic: it drives a venue through the narrow `VenueHarness` trait and judges what comes
back with the order lifecycle of the `orders` crate.

## Use

Implement `VenueHarness` for your venue (a simulator in process, or an adapter against a test
account), then call `run_all` from a test:

```rust,ignore
use venue_contract::{Behaviour, DuplicateSend, Fact, Setup, VenueHarness, run_all};

impl VenueHarness for MyVenue {
    fn start(setup: &Setup) -> Self { /* trade setup.instrument with the market of `setup` */ }
    fn behaviour(&self) -> Behaviour { Behaviour::new(DuplicateSend::Refused) }
    fn send(&mut self, command: orders::Command) -> orders::CommandOutcome { /* ... */ }
    fn advance(&mut self, to: clock::Timestamp) { /* move simulated time */ }
    fn drain(&mut self) -> Vec<Fact> { /* facts since the last call, oldest first */ }
}

#[test]
fn my_venue_honours_the_contract() {
    let setup = Setup::new(/* scope, instrument, currency, phase, start,
                              (bid, bid_size), (ask, ask_size), lot */)?;
    assert_eq!(run_all::<MyVenue>(&setup), []);
}
```

`Setup::new` refuses a crossed market and a side showing less than one lot. Each check starts a
fresh venue, so checks do not depend on one another. A `Violation` names its check and what the
venue reported. Individual checks are public functions too.

## Declared behaviour

Venues differ legitimately; `Behaviour` says which guarantees yours makes, and the suite tests
those. It has two settings:

| Setting | Type | Values | Meaning |
|---|---|---|---|
| `duplicate_send` | `DuplicateSend` | `Idempotent`, `Refused` | A second send of the same command id is taken (`Success`) or definitively refused; either way it is not a second order. |
| `absence_is_final` | `bool` | `with_final_absence()` | A command the venue answers "not found" for can never take effect later. |

`duplicate_send` has no default: a venue states what it guarantees. `absence_is_final` is `false`
unless claimed.

## Recovery checks

`run_recovery` checks the answers a node relies on when it does not know what happened. Give
your harness `ask`, which asks one `Query` and returns the whole answer; the default answers
`Unsupported`. Like `run_faults`, it returns the violations and names each check it skipped
because the harness could not inject the fault or ask. Each `Answer::Fact` carries the command id
asked about and when the venue looked, and the checks require both.

```rust,ignore
let recovery = venue_contract::run_recovery::<MyVenue>(&setup);
assert_eq!(recovery.violations, []);
println!("skipped: {:?}", recovery.skipped);
```

| Check | Needs a fault | What it requires |
|---|---|---|
| `unknown_place_is_answered` | `Unknown` | the answer agrees with the facts, executions field for field; a command not applied is "not found" |
| `unknown_cancel_is_answered` | `Unknown` | an applied cancel is confirmed; one not applied is "not found" and the order stays open |
| `pending_command_is_not_found` | `Late` | a command on its way is "not found" and unlisted; it may still take effect unless absence is declared final |
| `report_lists_open_orders_and_executions` | none | exactly the open orders and the executions since the time asked, with a correct row count |
| `report_after_disconnect` | `Disconnect` | a fill lost with the link is listed |
| `questions_beyond_the_limit_are_answered` | none; `query_limit` and `ask_together` | questions beyond the bound wait, and each is answered under its own id |

## Declaring it to a node

A node's manifest declares a connected venue's behaviour twice, for the
[`connector-client`](../connector-client/README.md) and for the execution engine. The orders
client does not start with a manifest in which the two differ, or which does not list the venue
for the engine. A connector's author runs this suite through the same crate
([checking a connector](../connector-client/README.md#checking-a-connector)).

## Checks

| Check | What it requires |
|---|---|
| `place_acknowledged_once` | one acknowledgement; a repeated send answered as declared |
| `ids_round_trip` | every fact names the client order id and command ids that were sent |
| `fills_sum_to_quantity` | a filled order's fills sum to its quantity; ids unique; no overfill |
| `partial_fill_then_cancel` | a partly filled, then cancelled order sums to less than its quantity |
| `limit_price_respected` | no fill beyond a limit; a non-crossing order rests; a crossing one fills |
| `cancel_working_order` | a cancel is acknowledged and nothing fills afterwards |
| `refusal_is_definitive` | a refused cancel (unknown or filled order) leaves the order as it was |

Every fact is also applied to an `orders::Order`, so an illegal order of facts fails the check.

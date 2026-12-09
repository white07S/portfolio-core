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
those. It has one setting so far:

| Setting | Type | Values | Meaning |
|---|---|---|---|
| `duplicate_send` | `DuplicateSend` | `Idempotent`, `Refused` | A second send of the same command id is taken (`Success`) or definitively refused; either way it is not a second order. |

There is no default: a venue states what it guarantees.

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

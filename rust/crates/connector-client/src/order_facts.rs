//! A connector's order events as the node's facts.

use contracts::{Envelope, Event};
use inbox::PoisonReason;
use instruments::InstrumentSet;
use node::{Input, SourceTag, VenueFact};
use orders::{Execution, Fill, OrderEvent, Scope};

/// The node's fact for one delivery from a connector, or the reason it is parked.
///
/// `connector` is the publisher tag of the connector's subject and `delivery` the tag of the
/// publisher the delivery came from; give it to `facts_nats::FactsInbound`'s `translate` as
/// `|tag, envelope| order_event_input(CONNECTOR, tag, envelope, &instruments)`.
///
/// Each `order.*` event of version 2 names its venue and account, and a fill also its
/// instrument, side and settlement currency, so nothing is kept here: the function builds and
/// checks the fact and decides nothing about the order, which the node judges against its own.
/// A delivery is refused, never dropped, when it
///
/// - comes from a publisher other than `connector`, or is any other kind of event (the session
///   and login events are not inputs of the node; approvals have their own function): `UnknownType`;
/// - is a fill whose instrument is not in `instruments`, whose currency is not the one its
///   instrument settles in, or whose quantity, price or time cannot be read: `Undecodable`.
///
/// A venue or account that is not a valid id never gets here: the envelope's decode refused it.
/// The reasons are a fixed set, so none carries venue text, an account or an amount.
#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "every other kind of event, now or later, is not an order event"
)]
pub fn order_event_input(
    connector: SourceTag,
    delivery: SourceTag,
    envelope: &Envelope,
    instruments: &InstrumentSet,
) -> Result<Input, PoisonReason> {
    if delivery != connector {
        return Err(PoisonReason::UnknownType);
    }
    let event = &envelope.event;
    let scope = match event {
        Event::OrderAcknowledged(e) => Scope::from_ids(e.venue, e.account),
        Event::OrderRejected(e) => Scope::from_ids(e.venue, e.account),
        Event::OrderCancelled(e) => Scope::from_ids(e.venue, e.account),
        Event::OrderModified(e) => Scope::from_ids(e.venue, e.account),
        Event::OrderFilled(e) => return execution(e, event, instruments),
        _ => return Err(PoisonReason::UnknownType),
    };
    // A modification names no instrument; the node judges its amounts against the order's.
    let (client_order_id, event) =
        OrderEvent::from_event(event, None).map_err(|_| PoisonReason::Undecodable)?;
    Ok(Input::Venue(VenueFact::Order {
        scope,
        client_order_id,
        event,
    }))
}

fn execution(
    filled: &contracts::OrderFilled,
    event: &Event,
    instruments: &InstrumentSet,
) -> Result<Input, PoisonReason> {
    let spec = &instruments
        .get(&filled.instrument)
        .ok_or(PoisonReason::Undecodable)?
        .spec;
    let currency = spec.settlement();
    if filled.currency != currency.code() {
        return Err(PoisonReason::Undecodable);
    }
    let (client_order_id, fill) = Fill::from_event(event, spec).map_err(|_| PoisonReason::Undecodable)?;
    Ok(Input::Venue(VenueFact::Execution(Execution {
        scope: Scope::from_ids(filled.venue, filled.account),
        instrument: filled.instrument,
        client_order_id,
        side: filled.side,
        fill,
        currency,
    })))
}

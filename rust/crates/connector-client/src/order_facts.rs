//! A connector's order events as the node's facts.

use contracts::{Envelope, Event};
use inbox::PoisonReason;
use instruments::InstrumentSet;
use node::{Input, SourceTag, VenueFact};
use orders::{Execution, Fill, OrderEvent, Scope};

/// The node's fact for one delivery from a connector, or the reason it is parked.
///
/// `connector` is the publisher tag of the connector's subject, `scopes` the venues and accounts
/// that connector may speak for, and `delivery` the tag of the publisher the delivery came from;
/// give it to `facts_nats::FactsInbound`'s `translate` as
/// `|tag, envelope| order_event_input(CONNECTOR, &SCOPES, tag, envelope, &instruments)`.
///
/// Each `order.*` event of version 2 names its venue and account, and a fill also its
/// instrument, side and settlement currency, so nothing is kept here: the function builds and
/// checks the fact and decides nothing about the order, which the node judges against its own.
/// A delivery is refused, never dropped, when it
///
/// - comes from a publisher other than `connector`, names a scope that is not one of `scopes`,
///   or is any other kind of event (the session and login events are not inputs of the node;
///   approvals have their own function): `UnknownType`;
/// - is a fill whose instrument is not in `instruments`, whose currency is not the one its
///   instrument settles in, or whose quantity (not above zero) or price (not a valid price)
///   cannot be represented: `Undecodable`.
///
/// The amounts of a fill and of a modification are read as the venue states them: nothing checks
/// them against the instrument's lot and tick grid, which is a rule for the orders the node
/// sends. A fill's time is a number the envelope's decode already read and any value passes;
/// nothing bounds it against the node's clock. A venue or account that is not a valid id never
/// gets here: the envelope's decode refused it. The reasons are a fixed set, so none carries venue
/// text, an account or an amount.
#[allow(
    clippy::wildcard_enum_match_arm,
    reason = "every other kind of event, now or later, is not an order event"
)]
pub fn order_event_input(
    connector: SourceTag,
    scopes: &[Scope],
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
        Event::OrderFilled(e) => Scope::from_ids(e.venue, e.account),
        _ => return Err(PoisonReason::UnknownType),
    };
    if !scopes.contains(&scope) {
        return Err(PoisonReason::UnknownType);
    }
    if let Event::OrderFilled(filled) = event {
        return execution(scope, filled, event, instruments);
    }
    let (client_order_id, event) = OrderEvent::from_event(event).map_err(|_| PoisonReason::Undecodable)?;
    Ok(Input::Venue(VenueFact::Order {
        scope,
        client_order_id,
        event,
    }))
}

fn execution(
    scope: Scope,
    filled: &contracts::OrderFilled,
    event: &Event,
    instruments: &InstrumentSet,
) -> Result<Input, PoisonReason> {
    let currency = instruments
        .get(&filled.instrument)
        .ok_or(PoisonReason::Undecodable)?
        .spec
        .settlement();
    if filled.currency != currency.code() {
        return Err(PoisonReason::Undecodable);
    }
    let (client_order_id, fill) = Fill::from_event(event).map_err(|_| PoisonReason::Undecodable)?;
    Ok(Input::Venue(VenueFact::Execution(Execution {
        scope,
        instrument: filled.instrument,
        client_order_id,
        side: filled.side,
        fill,
        currency,
    })))
}

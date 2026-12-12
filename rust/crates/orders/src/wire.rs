//! The boundary with `contracts`: wire records become validated domain values, and back.
//! Amounts on the wire are decimal text; here they become `money` types checked against the
//! instrument.

use clock::Timestamp;
use contracts::{
    ClientOrderId, Event, OrderAcknowledged, OrderCancel, OrderCancelled, OrderFilled, OrderModified,
    OrderModify, OrderPlace, OrderRejected,
};
use ids::{ExecutionPhase, PhaseId, SessionId};
use instruments::{InstrumentError, InstrumentSpec};
use money::{Price, Quantity};
use rust_decimal::Decimal;

use crate::command::{CancelOrder, Command, EmptyModify, ModifyOrder, PlaceOrder};
use crate::ledger::Execution;
use crate::ledger::Scope;
use crate::order::{Fill, OrderEvent};

/// Why an event is not a command or an order event this crate can use.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    /// A well-formed event of another kind.
    #[error("`{0}` is not an order record of the kind asked for")]
    WrongKind(&'static str),
    #[error("field `{field}` is not a decimal: `{text}`")]
    NotDecimal { field: &'static str, text: String },
    #[error("field `{field}` is not valid for the instrument: {source}")]
    Amount {
        field: &'static str,
        #[source]
        source: InstrumentError,
    },
    #[error(transparent)]
    EmptyModify(#[from] EmptyModify),
}

fn decimal(field: &'static str, text: &str) -> Result<Decimal, WireError> {
    Decimal::from_str_exact(text).map_err(|_| WireError::NotDecimal {
        field,
        text: text.to_owned(),
    })
}

/// An amount is checked against the instrument's grid when the instrument is given; without
/// one it is only checked to be representable (a quantity above zero, a valid price).
fn quantity(field: &'static str, text: &str, spec: Option<&InstrumentSpec>) -> Result<Quantity, WireError> {
    let raw = decimal(field, text)?;
    match spec {
        Some(spec) => spec.quantity(raw),
        None => Quantity::from_decimal(raw).map_err(InstrumentError::from),
    }
    .map_err(|source| WireError::Amount { field, source })
}

fn price(field: &'static str, text: &str, spec: Option<&InstrumentSpec>) -> Result<Price, WireError> {
    let raw = decimal(field, text)?;
    match spec {
        Some(spec) => spec.price(raw),
        None => Price::from_decimal(raw).map_err(InstrumentError::from),
    }
    .map_err(|source| WireError::Amount { field, source })
}

fn opt_price(
    field: &'static str,
    text: Option<&String>,
    spec: Option<&InstrumentSpec>,
) -> Result<Option<Price>, WireError> {
    text.map(|t| price(field, t, spec)).transpose()
}

fn phase_id(phase: ExecutionPhase, session: u64, occurrence: u64) -> PhaseId {
    PhaseId {
        session: SessionId::new(session),
        occurrence,
        phase,
    }
}

impl Command {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "every other kind of event, now or later, is simply not this kind"
    )]
    /// Reads a command event, checking its amounts against `spec`.
    pub fn from_event(event: &Event, spec: &InstrumentSpec) -> Result<Self, WireError> {
        match event {
            Event::OrderPlace(e) => Ok(Self::Place(PlaceOrder::new(
                e.command_id,
                e.client_order_id,
                Scope::from_ids(e.venue, e.account),
                e.instrument,
                e.side,
                quantity("quantity", &e.quantity, Some(spec))?,
                opt_price("limit_price", e.limit_price.as_ref(), Some(spec))?,
                phase_id(e.phase, e.session, e.occurrence),
                e.deadline_ms,
            ))),
            Event::OrderModify(e) => Ok(Self::Modify(ModifyOrder::new(
                e.command_id,
                e.client_order_id,
                e.quantity
                    .as_deref()
                    .map(|t| quantity("quantity", t, Some(spec)))
                    .transpose()?,
                opt_price("limit_price", e.limit_price.as_ref(), Some(spec))?,
                phase_id(e.phase, e.session, e.occurrence),
                e.deadline_ms,
            )?)),
            Event::OrderCancel(e) => Ok(Self::Cancel(CancelOrder::new(
                e.command_id,
                e.client_order_id,
                e.deadline_ms,
            ))),
            other => Err(WireError::WrongKind(other.type_name())),
        }
    }

    /// The wire record of this command.
    #[must_use]
    pub fn to_event(&self) -> Event {
        match self {
            Self::Place(c) => Event::OrderPlace(OrderPlace {
                command_id: c.command_id,
                client_order_id: c.client_order_id,
                venue: c.scope.venue(),
                account: c.scope.account(),
                instrument: c.instrument,
                side: c.side,
                quantity: c.quantity.to_decimal().to_string(),
                limit_price: c.limit_price.map(|p| p.to_decimal().to_string()),
                phase: c.phase.phase,
                session: c.phase.session.get(),
                occurrence: c.phase.occurrence,
                deadline_ms: c.deadline_ms,
            }),
            Self::Modify(c) => Event::OrderModify(OrderModify {
                command_id: c.command_id,
                client_order_id: c.client_order_id,
                quantity: c.quantity.map(|q| q.to_decimal().to_string()),
                limit_price: c.limit_price.map(|p| p.to_decimal().to_string()),
                phase: c.phase.phase,
                session: c.phase.session.get(),
                occurrence: c.phase.occurrence,
                deadline_ms: c.deadline_ms,
            }),
            Self::Cancel(c) => Event::OrderCancel(OrderCancel {
                command_id: c.command_id,
                client_order_id: c.client_order_id,
                deadline_ms: c.deadline_ms,
            }),
        }
    }
}

impl Fill {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "every other kind of event, now or later, is simply not this kind"
    )]
    /// Reads an `order.filled` event and says which order it is about. A fill records what a
    /// venue did, and venues fill between ticks and in odd quantities, so the amounts are only
    /// checked to be representable (a quantity above zero, a valid price), never against the
    /// instrument's lot and tick grid, which is a rule for the orders the node sends.
    pub fn from_event(event: &Event) -> Result<(ClientOrderId, Self), WireError> {
        match event {
            Event::OrderFilled(e) => Ok((
                e.client_order_id,
                Self {
                    execution_id: e.execution_id,
                    quantity: quantity("quantity", &e.quantity, None)?,
                    price: price("price", &e.price, None)?,
                    executed_at: Timestamp::from_unix_nanos(e.executed_at_ns),
                },
            )),
            other => Err(WireError::WrongKind(other.type_name())),
        }
    }
}

impl Execution {
    /// The `order.filled` record of this execution.
    #[must_use]
    pub fn to_event(&self) -> Event {
        Event::OrderFilled(OrderFilled {
            venue: self.scope.venue(),
            account: self.scope.account(),
            instrument: self.instrument,
            side: self.side,
            currency: self.currency.code().to_owned(),
            client_order_id: self.client_order_id,
            execution_id: self.fill.execution_id,
            quantity: self.fill.quantity.to_decimal().to_string(),
            price: self.fill.price.to_decimal().to_string(),
            executed_at_ns: self.fill.executed_at.unix_nanos(),
        })
    }
}

impl OrderEvent {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "every other kind of event, now or later, is simply not this kind"
    )]
    /// Reads an execution event and says which order it is about. Only the four `order.*`
    /// events that are not fills convert (see [`Fill::from_event`]); `CommandUnknown`,
    /// `CommandConfirmed` and `CommandRefused` come from the caller's own knowledge of what it
    /// sent and have no wire record.
    ///
    /// A modification names no instrument, and nothing judges its amounts: they are read as the
    /// venue states them, only checked to be representable, and no grid or order rule is applied.
    pub fn from_event(event: &Event) -> Result<(ClientOrderId, Self), WireError> {
        match event {
            Event::OrderAcknowledged(e) => Ok((e.client_order_id, Self::Acknowledged)),
            Event::OrderRejected(e) => Ok((e.client_order_id, Self::Rejected { code: e.code })),
            Event::OrderCancelled(e) => Ok((e.client_order_id, Self::Cancelled)),
            Event::OrderModified(e) => Ok((
                e.client_order_id,
                Self::Modified {
                    quantity: quantity("quantity", &e.quantity, None)?,
                    limit_price: opt_price("limit_price", e.limit_price.as_ref(), None)?,
                },
            )),
            other => Err(WireError::WrongKind(other.type_name())),
        }
    }

    /// The wire record of this event for `order` of `scope`, or `None` for the events that have
    /// none.
    #[must_use]
    pub fn to_event(&self, scope: &Scope, order: &ClientOrderId) -> Option<Event> {
        let client_order_id = *order;
        let (venue, account) = (scope.venue(), scope.account());
        match self {
            Self::Acknowledged => Some(Event::OrderAcknowledged(OrderAcknowledged {
                venue,
                account,
                client_order_id,
            })),
            Self::Rejected { code } => Some(Event::OrderRejected(OrderRejected {
                venue,
                account,
                client_order_id,
                code: *code,
            })),
            Self::Cancelled => Some(Event::OrderCancelled(OrderCancelled {
                venue,
                account,
                client_order_id,
            })),
            Self::Modified {
                quantity,
                limit_price,
            } => Some(Event::OrderModified(OrderModified {
                venue,
                account,
                client_order_id,
                quantity: quantity.to_decimal().to_string(),
                limit_price: limit_price.map(|p| p.to_decimal().to_string()),
            })),
            Self::CommandUnknown { .. } | Self::CommandConfirmed { .. } | Self::CommandRefused { .. } => None,
        }
    }
}

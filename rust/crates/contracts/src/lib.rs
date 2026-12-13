//! The wire types services exchange: an event envelope, the first events, and the rule for
//! versions. Serde types only; the crate does no I/O.
//!
//! # The envelope
//!
//! Every message is one JSON object:
//!
//! | field            | meaning                                                                  |
//! |------------------|--------------------------------------------------------------------------|
//! | `id`             | chosen by the publisher; also the broker's message id, so a republished  |
//! |                  | event is dropped as a duplicate                                          |
//! | `type`           | the event's name, such as `session.logon`                                |
//! | `version`        | the version of that type's `data`                                        |
//! | `occurred_at_ms` | Unix milliseconds (UTC) when the fact happened. For `node.data` this is  |
//! |                  | the record's processing time. Market event time is in `event_time_ns`.  |
//! | `source`         | the service that publishes it                                            |
//! | `subject`        | the broker subject it is published on                                    |
//! | `data`           | the event's own fields                                                   |
//!
//! [`Envelope::encode`] writes it, [`Envelope::decode`] reads it.
//!
//! # The version rule
//!
//! Each event type has its own version, starting at 1.
//!
//! - **Adding a field is compatible** and keeps the version. A reader ignores fields it does not
//!   know (but see `operator.command`, below), so a reader built before the field existed still reads the event. A new field must
//!   therefore be optional for readers: they must not need it.
//! - **Changing or removing a field is a new version.** That includes its type, its meaning, the
//!   set of values an enum allows, and making an optional field required.
//! - **A reader refuses an unknown version loudly**: [`Envelope::decode`] returns
//!   [`DecodeError::UnsupportedVersion`] and never guesses at the fields. The same holds for an
//!   unknown `type` ([`DecodeError::UnknownType`]). The caller decides what refusing means for
//!   its stream; it must not drop the event silently.
//! - **`operator.command` and `order.fee` are the exceptions to ignoring unknown fields.**
//!   `operator.command` tells the node what to do, and an `order.fee` is money the book books, so
//!   a reader refuses a field it does not know instead of dropping it (`operator.command` at any
//!   depth): a field added to either is a new version.
//!
//! A publisher that moves to a new version keeps publishing the old one until every reader
//! understands the new one; a reader that supports both versions matches on both.
//!
//! # Breaking changes
//!
//! **`order.place` and `order.modify` moved from version 1 to version 2**, a breaking change of
//! the wire contract: both now require `phase`, `session` and `occurrence`. Version 1 of either
//! is refused with [`DecodeError::UnsupportedVersion`] and never read with defaults. This crate
//! has no version 1 reader or writer for them, so upgrade the publishers and readers of these
//! two events together, with no version 1 command still waiting to be read.
//!
//! **`order.acknowledged`, `order.rejected`, `order.cancelled`, `order.modified` and
//! `order.filled` moved from version 1 to version 2**, a breaking change: each now requires
//! `venue` and `account`, and `order.filled` also `instrument`, `side` and `currency`. Version 1 of
//! any of them is refused with [`DecodeError::UnsupportedVersion`] and never read with defaults,
//! and this crate has no version 1 reader or writer for them. Upgrade the connectors that
//! publish them and the programs that read them together, with no version 1 event still waiting
//! to be read.
//!
//! **`order.place` now also requires `venue`, `account` and `instrument`.** No release carried
//! version 2, so it is amended in place: a record without them is refused with
//! [`DecodeError::InvalidData`] and never read with a default. Upgrade publishers and readers
//! together, with no earlier command still waiting to be read.
//!
//! **`operator.command` now also requires `expires_at_ms`.** No release carried version 1 of it, so
//! it is amended in place: a record without it is refused with [`DecodeError::InvalidData`] and
//! never read with a default. Upgrade publishers and readers together, with no earlier command
//! still waiting to be read.

mod envelope;
mod events;
mod name;
mod node_data;

pub use envelope::{DecodeError, Envelope};
pub use events::{
    AccountScope, ApprovalDecided, ApprovalScope, Event, GatewayLoginChanged, HoldReason, HoldSource,
    LoginState, LogoutReason, OperatorCommand, OperatorCommanded, OperatorScope, OrderAcknowledged,
    OrderCancel, OrderCancelled, OrderFee, OrderFilled, OrderModified, OrderModify, OrderPlace,
    OrderRejected, OrderSide, RejectCode, SequenceNumbers, SessionLogon, SessionLogout, SessionPeerDead,
    SessionPeerStatusChanged,
};
/// The order ids, from the `ids` crate: [`ClientOrderId::new`] and the others refuse with
/// [`InvalidId`].
pub use ids::{
    AccountId, ClientOrderId, CommandId, EvidenceId, ExecutionId, ExecutionPhase, FeeId, InstrumentId,
    InvalidId, VenueId,
};
pub use name::{EventId, InvalidName, Source, Subject};
pub use node_data::{
    Aggressor, Continuity, DataDefect, DataRefusal, DataStream, Freshness, MismatchedObservation,
    MissingRange, NodeData, Observation, QuoteLevel, StreamKind, StreamObservation, StreamPosition,
};

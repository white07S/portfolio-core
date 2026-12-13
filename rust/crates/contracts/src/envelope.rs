//! The envelope and the reader that enforces the version rule (see the crate docs).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{
    APPROVAL_DECIDED, Event, GATEWAY_LOGIN_CHANGED, NODE_DATA, OPERATOR_COMMAND, ORDER_ACKNOWLEDGED,
    ORDER_CANCEL, ORDER_CANCELLED, ORDER_FEE, ORDER_FILLED, ORDER_MODIFIED, ORDER_MODIFY, ORDER_PLACE,
    ORDER_REJECTED, SESSION_LOGON, SESSION_LOGOUT, SESSION_PEER_DEAD, SESSION_PEER_STATUS_CHANGED,
};
use crate::name::{EventId, InvalidName, Source, Subject};

/// One event with the facts every event carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub id: EventId,
    /// When the fact happened, milliseconds since the Unix epoch (UTC).
    pub occurred_at_ms: i64,
    pub source: Source,
    pub subject: Subject,
    pub event: Event,
}

/// Why bytes are not an envelope this crate can read.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// Not JSON, or not an object with the envelope's fields.
    #[error("not an envelope: {0}")]
    Malformed(#[source] serde_json::Error),
    #[error("envelope field `{field}` is invalid: {reason}")]
    InvalidField {
        field: &'static str,
        reason: InvalidName,
    },
    /// The `type` is not one this crate defines.
    #[error("unknown event type `{0}`")]
    UnknownType(String),
    /// The type is known, its version is not: the fields are not guessed at.
    #[error("unsupported version {version} of `{event_type}`, this reader supports {supported}")]
    UnsupportedVersion {
        event_type: String,
        version: u32,
        supported: u32,
    },
    /// The version is known and its `data` does not match it.
    #[error("invalid `data` for `{event_type}`: {source}")]
    InvalidData {
        event_type: String,
        #[source]
        source: serde_json::Error,
    },
}

/// The envelope as it travels. Unknown fields are ignored: adding one is compatible.
#[derive(Serialize, Deserialize)]
struct Wire<D> {
    id: String,
    #[serde(rename = "type")]
    event_type: String,
    version: u32,
    occurred_at_ms: i64,
    source: String,
    subject: String,
    data: D,
}

impl Envelope {
    /// The envelope as one line of JSON, without a trailing newline.
    pub fn encode(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(&Wire {
            id: self.id.to_string(),
            event_type: self.event.type_name().to_owned(),
            version: self.event.version(),
            occurred_at_ms: self.occurred_at_ms,
            source: self.source.to_string(),
            subject: self.subject.to_string(),
            data: &self.event,
        })
    }

    /// Reads an envelope, refusing an unknown type or version.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let wire: Wire<Value> = serde_json::from_slice(bytes).map_err(DecodeError::Malformed)?;
        let id = invalid("id", EventId::new(wire.id))?;
        let source = invalid("source", Source::new(wire.source))?;
        let subject = invalid("subject", Subject::new(wire.subject))?;

        let (ty, version, data) = (wire.event_type.as_str(), wire.version, wire.data);
        let event = match ty {
            NODE_DATA => Event::NodeData(data_v1(ty, version, data)?),
            APPROVAL_DECIDED => Event::ApprovalDecided(data_v1(ty, version, data)?),
            OPERATOR_COMMAND => Event::OperatorCommand(data_v1(ty, version, data)?),
            GATEWAY_LOGIN_CHANGED => Event::GatewayLoginChanged(data_v1(ty, version, data)?),
            SESSION_LOGON => Event::SessionLogon(data_v1(ty, version, data)?),
            SESSION_LOGOUT => Event::SessionLogout(data_v1(ty, version, data)?),
            SESSION_PEER_DEAD => Event::SessionPeerDead(data_v1(ty, version, data)?),
            SESSION_PEER_STATUS_CHANGED => Event::SessionPeerStatusChanged(data_v1(ty, version, data)?),
            ORDER_PLACE => Event::OrderPlace(data_at(2, ty, version, data)?),
            ORDER_MODIFY => Event::OrderModify(data_at(2, ty, version, data)?),
            ORDER_CANCEL => Event::OrderCancel(data_v1(ty, version, data)?),
            ORDER_ACKNOWLEDGED => Event::OrderAcknowledged(data_at(2, ty, version, data)?),
            ORDER_REJECTED => Event::OrderRejected(data_at(2, ty, version, data)?),
            ORDER_FILLED => Event::OrderFilled(data_at(2, ty, version, data)?),
            ORDER_CANCELLED => Event::OrderCancelled(data_at(2, ty, version, data)?),
            ORDER_MODIFIED => Event::OrderModified(data_at(2, ty, version, data)?),
            ORDER_FEE => Event::OrderFee(data_v1(ty, version, data)?),
            _ => return Err(DecodeError::UnknownType(wire.event_type)),
        };
        Ok(Self {
            id,
            occurred_at_ms: wire.occurred_at_ms,
            source,
            subject,
            event,
        })
    }
}

/// Reads `data` as version 1 of `ty`, and refuses any other version.
fn data_v1<T: serde::de::DeserializeOwned>(ty: &str, version: u32, data: Value) -> Result<T, DecodeError> {
    data_at(1, ty, version, data)
}

/// Reads `data` as the `supported` version of `ty`, and refuses any other version.
fn data_at<T: serde::de::DeserializeOwned>(
    supported: u32,
    ty: &str,
    version: u32,
    data: Value,
) -> Result<T, DecodeError> {
    if version != supported {
        return Err(DecodeError::UnsupportedVersion {
            event_type: ty.to_owned(),
            version,
            supported,
        });
    }
    serde_json::from_value(data).map_err(|source| DecodeError::InvalidData {
        event_type: ty.to_owned(),
        source,
    })
}

fn invalid<T>(field: &'static str, r: Result<T, InvalidName>) -> Result<T, DecodeError> {
    r.map_err(|reason| DecodeError::InvalidField { field, reason })
}

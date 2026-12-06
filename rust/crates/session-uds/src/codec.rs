//! Wire format: one JSON object per line. Session fields use FIX tag numbers as keys; an
//! application message carries its own fields as one JSON object under `"app"`, encoded and
//! decoded by the application's [`AppCodec`]. Strict: every required key present, no unknown
//! key, no key twice in any object, values of the right type and in range, at most
//! [`MAX_LINE`] bytes. No tag=value parsing, no checksum (the stream is local and reliable).
//!
//! | key   | FIX name         | in                          |
//! |-------|------------------|-----------------------------|
//! | `35`  | MsgType          | all                         |
//! | `34`  | MsgSeqNum        | all                         |
//! | `52`  | SendingTime (ms) | all                         |
//! | `49`  | SenderCompID     | all                         |
//! | `56`  | TargetCompID     | all                         |
//! | `108` | HeartBtInt (s)   | A                           |
//! | `141` | ResetSeqNumFlag  | A (always `"Y"`)            |
//! | `112` | TestReqID        | 1, 0 (when answering)       |
//! | `45`  | RefSeqNum        | 3 (when known)              |
//! | `373` | reject reason    | 3                           |
//! | `58`  | Text (reason)    | 5                           |
//! | `app` | (application)    | application types `U...`    |

use std::fmt;

use std::collections::BTreeSet;

use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use session::{
    Body, CompId, Garbled, Heartbeat, LogoutReason, Msg, RejectReason, SeqNum, TestReqId, Timestamp,
};

/// Longest frame, in bytes, not counting its terminating newline.
pub const MAX_LINE: usize = 4096;

/// Longest application payload the encoder sends (the compact JSON text under `"app"`). The
/// rest of [`MAX_LINE`] is reserved for the session fields, so a payload within this limit
/// always fits a line. The decoder accepts any payload that fits the line.
pub const MAX_APP_PAYLOAD: usize = MAX_LINE - 256;

/// Deepest nesting of objects and arrays in a line, the message object counting as 1. Checked
/// before any parsing, so no input can drive the parser deeper.
pub const MAX_DEPTH: usize = 32;

/// Deepest nesting the encoder accepts in an application payload, the payload object counting
/// as 1: one level is reserved for the message object around it, so whatever the encoder
/// accepts the decoder accepts too.
pub const MAX_APP_DEPTH: usize = MAX_DEPTH - 1;

/// An application MsgType: `U` followed by 1 to 7 ASCII letters or digits (FIX reserves the
/// `U` prefix for user-defined messages, so these never collide with session types).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AppMsgType(Box<str>);

/// The string is not an application MsgType.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidAppMsgType;

impl fmt::Display for InvalidAppMsgType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an application MsgType is 'U' followed by 1 to 7 ASCII letters or digits")
    }
}

impl std::error::Error for InvalidAppMsgType {}

impl AppMsgType {
    pub fn new(raw: &str) -> Result<Self, InvalidAppMsgType> {
        let rest = raw.strip_prefix('U').ok_or(InvalidAppMsgType)?;
        if (1..=7).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric()) {
            Ok(Self(raw.into()))
        } else {
            Err(InvalidAppMsgType)
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why the application's decoder refused a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppDecodeError {
    UnknownMsgType,
    InvalidPayload,
}

/// How the application's messages travel. The transport calls it for every application message
/// in either direction; implementations must not block and must not panic.
pub trait AppCodec: Send + Sync + 'static {
    /// The application's message type.
    type Msg: Clone + fmt::Debug + Send + Sync + 'static;

    /// The MsgType (35) `msg` is sent as.
    fn msg_type(&self, msg: &Self::Msg) -> AppMsgType;

    /// `msg` as the text of one JSON object, at most [`MAX_APP_PAYLOAD`] bytes once compacted
    /// and nested at most [`MAX_APP_DEPTH`] deep. The transport checks all three and refuses to
    /// send anything else.
    fn encode(&self, msg: &Self::Msg) -> String;

    /// The message of type `msg_type` whose fields are the JSON object `payload`. The
    /// transport has already checked that `payload` is an object without duplicate keys at any
    /// depth and within [`MAX_LINE`]; checking its fields is the application's job.
    fn decode(&self, msg_type: &AppMsgType, payload: &str) -> Result<Self::Msg, AppDecodeError>;
}

/// Why a message could not be put on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// The application's encoder returned something other than one JSON object with unique keys.
    PayloadNotAnObject,
    PayloadTooLong {
        len: usize,
        max: usize,
    },
    /// The payload nests objects and arrays deeper than [`MAX_APP_DEPTH`].
    PayloadTooDeep {
        max: usize,
    },
    LineTooLong {
        len: usize,
        max: usize,
    },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PayloadNotAnObject => {
                f.write_str("the application payload is not one JSON object with unique keys")
            }
            Self::PayloadTooLong { len, max } => {
                write!(f, "the application payload has {len} bytes, at most {max} fit")
            }
            Self::PayloadTooDeep { max } => {
                write!(f, "the application payload nests deeper than {max} levels")
            }
            Self::LineTooLong { len, max } => {
                write!(f, "the encoded message has {len} bytes, at most {max} fit")
            }
        }
    }
}

impl std::error::Error for EncodeError {}

/// The application message as the compact JSON object that goes under `"app"`.
pub(crate) fn app_payload<C: AppCodec>(codec: &C, msg: &C::Msg) -> Result<Value, EncodeError> {
    let value = match strict(&codec.encode(msg), MAX_APP_DEPTH) {
        Ok(Value::Object(fields)) => Value::Object(fields),
        Err(Garbled::TooDeep) => {
            return Err(EncodeError::PayloadTooDeep { max: MAX_APP_DEPTH });
        }
        Ok(Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_)) | Err(_) => {
            return Err(EncodeError::PayloadNotAnObject);
        }
    };
    let len = value.to_string().len();
    if len > MAX_APP_PAYLOAD {
        return Err(EncodeError::PayloadTooLong {
            len,
            max: MAX_APP_PAYLOAD,
        });
    }
    Ok(value)
}

/// One line, ending in `\n`.
pub fn encode<C: AppCodec>(codec: &C, msg: &Msg<C::Msg>) -> Result<String, EncodeError> {
    let mut v = Map::new();
    let mut put = |key: &str, value: Value| v.insert(key.to_owned(), value);
    let msg_type = match &msg.body {
        Body::Logon { heartbeat } => {
            put("108", heartbeat.as_secs().into());
            put("141", "Y".into());
            "A".to_owned()
        }
        Body::Heartbeat { test_req_id } => {
            if let Some(id) = test_req_id {
                put("112", id.get().into());
            }
            "0".to_owned()
        }
        Body::TestRequest { id } => {
            put("112", id.get().into());
            "1".to_owned()
        }
        Body::Reject { ref_seq, reason } => {
            if let Some(n) = ref_seq {
                put("45", n.get().into());
            }
            put("373", reason.as_str().into());
            "3".to_owned()
        }
        Body::Logout { reason } => {
            put("58", reason.as_str().into());
            "5".to_owned()
        }
        Body::App(app) => {
            put("app", app_payload(codec, app)?);
            codec.msg_type(app).as_str().to_owned()
        }
    };
    put("35", msg_type.into());
    put("34", msg.seq.get().into());
    put("52", msg.sent_at.unix_millis().into());
    put("49", msg.sender.as_str().into());
    put("56", msg.target.as_str().into());
    let mut line = Value::Object(v).to_string();
    if line.len() > MAX_LINE {
        return Err(EncodeError::LineTooLong {
            len: line.len(),
            max: MAX_LINE,
        });
    }
    line.push('\n');
    Ok(line)
}

/// The keys of one JSON object with their values' raw text, refusing a key seen twice.
/// `serde_json::Value` keeps the last of duplicate keys; a session header must be unambiguous.
struct UniqueKeys(Vec<Box<RawValue>>);

/// The only data error [`UniqueKeys`] raises; any other failure is a syntax error.
const DUPLICATE: &str = "duplicate key";

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = UniqueKeys;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object with unique keys")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut access: M) -> Result<UniqueKeys, M::Error> {
                let mut keys = BTreeSet::new();
                let mut values = Vec::new();
                while let Some((key, value)) = access.next_entry::<String, Box<RawValue>>()? {
                    if !keys.insert(key) {
                        return Err(serde::de::Error::custom(DUPLICATE));
                    }
                    values.push(value);
                }
                Ok(UniqueKeys(values))
            }
        }
        deserializer.deserialize_map(V)
    }
}

/// Whether objects and arrays in `text` nest at most `max` deep. A single pass with a counter,
/// no recursion; brackets inside strings do not count. Run before any parsing, because
/// serde_json skips a raw value without its recursion limit.
fn within_depth(text: &str, max: usize) -> bool {
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for b in text.bytes() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > max {
                    return false;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    true
}

/// Valid JSON in which no object, at any depth, has a key twice. `budget` is how many more
/// levels may be entered; [`within_depth`] has already bounded the nesting, and the budget
/// keeps the recursion bounded even if the two ever disagreed. Each level re-reads its own
/// text, so the cost stays within depth x [`MAX_LINE`].
fn check_unique(text: &str, budget: usize) -> Result<(), Garbled> {
    let nested: Vec<Box<RawValue>> = match text.trim_start().as_bytes().first() {
        Some(b'{') => match serde_json::from_str::<UniqueKeys>(text) {
            Ok(UniqueKeys(values)) => values,
            Err(e) if e.is_data() => return Err(Garbled::DuplicateField),
            Err(_) => return Err(Garbled::NotAnObject),
        },
        Some(b'[') => serde_json::from_str(text).map_err(|_| Garbled::NotAnObject)?,
        Some(_) | None => return Ok(()),
    };
    let Some(budget) = budget.checked_sub(1) else {
        return Err(Garbled::TooDeep);
    };
    nested.iter().try_for_each(|v| check_unique(v.get(), budget))
}

/// `text` as a JSON value nested at most `max_depth` deep, without duplicate keys.
fn strict(text: &str, max_depth: usize) -> Result<Value, Garbled> {
    if !within_depth(text, max_depth) {
        return Err(Garbled::TooDeep);
    }
    check_unique(text, max_depth)?;
    serde_json::from_str(text).map_err(|_| Garbled::NotAnObject)
}

struct Fields(Map<String, Value>);

impl Fields {
    fn take(&mut self, key: &str) -> Result<Value, Garbled> {
        self.0.remove(key).ok_or(Garbled::MissingField)
    }
    fn u64(&mut self, key: &str) -> Result<u64, Garbled> {
        self.take(key)?.as_u64().ok_or(Garbled::WrongType)
    }
    fn u32(&mut self, key: &str) -> Result<u32, Garbled> {
        u32::try_from(self.u64(key)?).map_err(|_| Garbled::OutOfRange)
    }
    fn string(&mut self, key: &str) -> Result<String, Garbled> {
        match self.take(key)? {
            Value::String(s) => Ok(s),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
                Err(Garbled::WrongType)
            }
        }
    }
    fn comp_id(&mut self, key: &str) -> Result<CompId, Garbled> {
        CompId::new(&self.string(key)?).map_err(|_| Garbled::InvalidCompId)
    }
    fn seq(&mut self, key: &str) -> Result<SeqNum, Garbled> {
        SeqNum::new(self.u64(key)?).ok_or(Garbled::OutOfRange)
    }
    fn optional<T>(
        &mut self,
        key: &str,
        read: impl FnOnce(&mut Self, &str) -> Result<T, Garbled>,
    ) -> Result<Option<T>, Garbled> {
        if self.0.contains_key(key) {
            read(self, key).map(Some)
        } else {
            Ok(None)
        }
    }
    fn done(self) -> Result<(), Garbled> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Garbled::UnknownField)
        }
    }
}

/// One line, with or without its terminating newline.
pub fn decode<C: AppCodec>(codec: &C, line: &str) -> Result<Msg<C::Msg>, Garbled> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.len() > MAX_LINE {
        return Err(Garbled::TooLong);
    }
    let mut f = match strict(line, MAX_DEPTH)? {
        Value::Object(fields) => Fields(fields),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
            return Err(Garbled::NotAnObject);
        }
    };
    let msg_type = f.string("35")?;
    let seq = f.seq("34")?;
    let sent_at = Timestamp::from_unix_millis(f.take("52")?.as_i64().ok_or(Garbled::WrongType)?);
    let sender = f.comp_id("49")?;
    let target = f.comp_id("56")?;
    let body = match msg_type.as_str() {
        "A" => {
            let heartbeat = Heartbeat::from_secs(f.u64("108")?).map_err(|_| Garbled::OutOfRange)?;
            if f.string("141")? != "Y" {
                return Err(Garbled::ResetFlagNotSet);
            }
            Body::Logon { heartbeat }
        }
        "0" => Body::Heartbeat {
            test_req_id: f.optional("112", Fields::u32)?.map(TestReqId::new),
        },
        "1" => Body::TestRequest {
            id: TestReqId::new(f.u32("112")?),
        },
        "3" => Body::Reject {
            ref_seq: f.optional("45", Fields::seq)?,
            reason: RejectReason::parse(&f.string("373")?).ok_or(Garbled::UnknownReason)?,
        },
        "5" => Body::Logout {
            reason: LogoutReason::parse(&f.string("58")?).ok_or(Garbled::UnknownReason)?,
        },
        other => {
            let app_type = AppMsgType::new(other).map_err(|_| Garbled::UnknownMsgType)?;
            let payload = match f.take("app")? {
                Value::Object(fields) => Value::Object(fields).to_string(),
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
                    return Err(Garbled::WrongType);
                }
            };
            Body::App(codec.decode(&app_type, &payload).map_err(|e| match e {
                AppDecodeError::UnknownMsgType => Garbled::UnknownAppMsgType,
                AppDecodeError::InvalidPayload => Garbled::InvalidAppPayload,
            })?)
        }
    };
    f.done()?;
    Ok(Msg {
        seq,
        sent_at,
        sender,
        target,
        body,
    })
}

#[cfg(test)]
pub(crate) mod tests;

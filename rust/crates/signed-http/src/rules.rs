//! The rules every signed request meets. Time is an argument.

use std::fmt::Write as _;

use contracts::{Envelope, EventId};
use ring::digest::{SHA256, digest};
use ring::signature::{ED25519, UnparsedPublicKey};

/// How far ahead of this clock a signer's clock may be, in milliseconds.
const MAX_AHEAD_MS: i64 = 5_000;

/// Whether `signature` is `key`'s Ed25519 signature of exactly `body`.
#[must_use]
pub fn verify(key: &[u8], body: &[u8], signature: &[u8]) -> bool {
    UnparsedPublicKey::new(&ED25519, key)
        .verify(body, signature)
        .is_ok()
}

/// The last time at which a request's age lets it be accepted, if it is acceptable at `now_ms`:
/// its nonce is 16 to 64 characters, it was signed at most `max_age_ms` ago and at most 5 seconds
/// ahead of this clock, and `expires_at_ms` is still ahead.
#[must_use]
pub fn acceptable_until(
    max_age_ms: i64,
    now_ms: i64,
    nonce: &str,
    signed_at_ms: i64,
    expires_at_ms: i64,
) -> Option<i64> {
    let in_time = signed_at_ms <= now_ms.checked_add(MAX_AHEAD_MS)?
        && now_ms.checked_sub(signed_at_ms)? <= max_age_ms
        && now_ms < expires_at_ms;
    if !(16..=64).contains(&nonce.len()) || !in_time {
        return None;
    }
    signed_at_ms.checked_add(max_age_ms)
}

/// A request that passed every check but replay.
#[derive(Debug)]
pub struct Accepted {
    pub credential: String,
    pub nonce: String,
    /// What [`acceptable_until`] gave.
    pub acceptable_until_ms: i64,
    pub envelope: Envelope,
}

/// The id of `envelope`: `prefix` and a digest of its content (the id it holds now included, so
/// give it a fixed placeholder). The envelope holds no nonce, only the signing time: the same
/// request sent again is the same delivery, and so is one signed again with a new nonce at the same
/// signing time; one signed again at another time has another id.
#[must_use]
pub fn content_id(prefix: &str, envelope: &Envelope) -> Option<EventId> {
    let mut id = format!("{prefix}-");
    for byte in digest(&SHA256, envelope.encode().ok()?.as_bytes()).as_ref() {
        write!(id, "{byte:02x}").ok()?;
    }
    EventId::new(id).ok()
}

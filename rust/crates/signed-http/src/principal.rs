//! Who may sign: a credential's key, tag and scopes, and the one way a request is attributed.

use risk_engine::RiskScope;

use crate::rules::verify;
use crate::settings::SettingError;

/// A credential after its checks.
#[derive(Debug)]
pub struct Principal {
    pub name: String,
    /// The 32-byte Ed25519 public key.
    pub key: Vec<u8>,
    /// The node's tag for the principal.
    pub tag: u16,
    /// The scopes the credential may name; `node` lets it name any.
    pub scopes: Vec<RiskScope>,
}

/// The principal that signed `body`: the one named `credential`, whose key verifies `signature`
/// of exactly `body`. Both endpoints call this before they parse a byte of `body`, so nothing
/// unauthenticated reaches a parser. `None` says nothing of which half failed.
#[must_use]
pub fn authenticate<'a>(
    principals: &'a [Principal],
    credential: &str,
    signature: &[u8],
    body: &[u8],
) -> Option<&'a Principal> {
    principals
        .iter()
        .find(|principal| principal.name == credential)
        .filter(|principal| verify(&principal.key, body, signature))
}

/// At least one principal, each with its own name and its own key. A key under two names would
/// let a request signed for one credential pass as the other, and a signed body names no
/// endpoint, so each endpoint and each node needs keys of its own.
pub fn check_principals(principals: &[Principal]) -> Result<(), SettingError> {
    let distinct = principals.iter().enumerate().all(|(index, principal)| {
        principals
            .iter()
            .skip(index.saturating_add(1))
            .all(|other| other.name != principal.name && other.key != principal.key)
    });
    if principals.is_empty() || !distinct {
        return Err(SettingError::BadPrincipals);
    }
    Ok(())
}

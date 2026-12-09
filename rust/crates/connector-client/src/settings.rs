//! The `orders_client` section of a node's manifest.

use serde::Deserialize;
use venue_access::Access;

/// The sections this crate reads. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct ConnectorClientSettings {
    /// The client of the connector's order interface.
    pub orders_client: OrdersClientSettings,
}

/// The `orders_client` settings. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct OrdersClientSettings {
    /// Where the connector's order interface is.
    pub endpoint: String,
    /// How the client authenticates.
    pub auth: Auth,
    /// Milliseconds bounding one place, modify or cancel call, and the access check at start.
    pub send_timeout: u64,
    /// The access the connector is expected to run with.
    pub access: AccessSetting,
}

/// The credential of a connector link.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct Auth {
    /// A file holding the bearer token the connector expects. It is read once, when the client
    /// connects; surrounding whitespace is dropped.
    pub token_file: String,
}

/// [`venue_access::Access`] as the manifest writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum AccessSetting {
    ReadOnly,
    ReadWrite,
}

impl From<AccessSetting> for Access {
    fn from(setting: AccessSetting) -> Self {
        match setting {
            AccessSetting::ReadOnly => Self::ReadOnly,
            AccessSetting::ReadWrite => Self::ReadWrite,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ConnectorClientSettings;

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let schema = schemars::schema_for!(ConnectorClientSettings);
        let generated = serde_json::to_string_pretty(&schema).unwrap() + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/config-schema.json");
        if std::env::var_os("UPDATE_CONFIG_SCHEMA").is_some() {
            std::fs::write(path, &generated).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            generated,
            "run this test with UPDATE_CONFIG_SCHEMA=1, then update the README"
        );
    }
}

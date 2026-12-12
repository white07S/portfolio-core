//! The `approval` section of a node's manifest.

use contracts::{Source, Subject};
use serde::Deserialize;
pub use signed_http::{BrokerSettings, ScopeName, ScopeSettings};
use signed_http::{
    Principal, SettingError, check_broker, check_listen, check_principals, check_publisher,
    credential_name_ok, period, read_key,
};
use std::net::SocketAddr;

/// A refused setting, named by its option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("approval.listen is not an address and a port")]
    BadListen,
    #[error("approval.listen must be a loopback address: the endpoint serves plain HTTP")]
    PlaintextNotLoopback,
    #[error(
        "approval.principals needs at least one credential, each with a distinct name, a distinct key and a scope"
    )]
    BadPrincipals,
    #[error("approval.principals: a scope is not valid for its kind")]
    BadScope,
    #[error("approval.principals: a key_file is unreadable, writable by others or not a base64 key")]
    BadKey,
    #[error(
        "approval.max_age, approval.validity and approval.publish_timeout must be positive, \
         and the first two at most 365 days"
    )]
    BadDuration,
    #[error("approval.publisher and approval.subject must name a publisher and one subject")]
    BadPublisher,
    #[error("approval.broker.urls needs nats:// or tls:// addresses, tls:// unless loopback")]
    BadBroker,
}

/// The sections this crate reads from a manifest. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct ApprovalSettings {
    /// The approval endpoint.
    pub approval: Settings,
}

/// The `approval` settings. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The loopback address and port the endpoint listens on.
    pub listen: String,
    /// Who may decide.
    pub principals: Vec<Credential>,
    /// Longest accepted age of a signed request, in milliseconds; at most 365 days.
    #[serde(default = "default_max_age")]
    pub max_age: u64,
    /// Milliseconds after its signing for which a decision that states no time is valid; at most
    /// 365 days.
    #[serde(default = "default_validity")]
    pub validity: u64,
    /// The publisher name of the envelopes, as the node's `facts.publishers` lists it.
    pub publisher: String,
    /// The subject the envelopes are published on.
    pub subject: String,
    /// The message broker.
    pub broker: BrokerSettings,
    /// Milliseconds to wait for the broker to confirm a publish.
    #[serde(default = "default_publish_timeout")]
    pub publish_timeout: u64,
}

/// One signing key and what it stands for.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct Credential {
    /// What a request names in its `approval-credential` header.
    pub name: String,
    /// A file holding the base64 of the 32-byte Ed25519 public key.
    pub key_file: String,
    /// The node's tag for the principal.
    pub principal_tag: u16,
    /// The scopes this credential may name in a request; `node` lets it name any.
    pub scopes: Vec<ScopeSettings>,
}

fn default_max_age() -> u64 {
    60_000
}

fn default_validity() -> u64 {
    300_000
}

fn default_publish_timeout() -> u64 {
    5_000
}

/// The settings after their checks.
#[derive(Debug)]
pub(crate) struct Checked {
    pub(crate) listen: SocketAddr,
    pub(crate) max_age_ms: i64,
    pub(crate) validity_ms: i64,
    pub(crate) principals: Vec<Principal>,
    pub(crate) source: Source,
    pub(crate) subject: Subject,
}

impl Settings {
    /// Checks every setting and reads the key files. The broker's secret file is read when the
    /// publisher connects.
    pub(crate) fn check(&self) -> Result<Checked, ConfigError> {
        let listen = check_listen(&self.listen)?;
        if self.publish_timeout == 0 {
            return Err(ConfigError::BadDuration);
        }
        let max_age_ms = period(self.max_age)?;
        let validity_ms = period(self.validity)?;
        let (source, subject) = check_publisher(&self.publisher, &self.subject)?;
        check_broker(
            &self.broker.urls,
            self.broker.user.as_deref(),
            self.broker.secret_file.as_deref(),
        )?;
        let mut principals: Vec<Principal> = Vec::with_capacity(self.principals.len());
        for credential in &self.principals {
            if !credential_name_ok(&credential.name) || credential.scopes.is_empty() {
                return Err(ConfigError::BadPrincipals);
            }
            principals.push(Principal {
                name: credential.name.clone(),
                key: read_key(&credential.key_file)?,
                tag: credential.principal_tag,
                scopes: credential
                    .scopes
                    .iter()
                    .map(|scope| scope.checked().ok_or(ConfigError::BadScope))
                    .collect::<Result<_, _>>()?,
            });
        }
        check_principals(&principals)?;
        Ok(Checked {
            listen,
            max_age_ms,
            validity_ms,
            principals,
            source,
            subject,
        })
    }
}

impl From<SettingError> for ConfigError {
    fn from(error: SettingError) -> Self {
        match error {
            SettingError::BadListen => Self::BadListen,
            SettingError::PlaintextNotLoopback => Self::PlaintextNotLoopback,
            SettingError::BadKey => Self::BadKey,
            SettingError::BadPrincipals => Self::BadPrincipals,
            SettingError::BadDuration => Self::BadDuration,
            SettingError::BadPublisher => Self::BadPublisher,
            SettingError::BadBroker => Self::BadBroker,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ApprovalSettings, ConfigError, Credential, ScopeName, ScopeSettings, Settings};
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt as _;

    fn settings(key_file: &str) -> Settings {
        let mut settings: Settings = serde_json::from_str(
            r#"{"listen":"127.0.0.1:8471","principals":[],"publisher":"approvals",
                "subject":"facts.approvals","broker":{"urls":["nats://127.0.0.1:4222"]}}"#,
        )
        .unwrap();
        settings.principals.push(Credential {
            name: "operator-a".to_owned(),
            key_file: key_file.to_owned(),
            principal_tag: 1,
            scopes: vec![ScopeSettings {
                scope: ScopeName::Node,
                venue: None,
                account: None,
                strategy: None,
                instrument: None,
            }],
        });
        settings
    }

    #[test]
    fn defaults_and_each_bad_setting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("key");
        // The first public key of RFC 8032, section 7.1.
        std::fs::write(&path, "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=\n").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        let key_file = path.to_str().unwrap();
        let good = settings(key_file);
        assert_eq!(
            (good.max_age, good.validity, good.publish_timeout),
            (60_000, 300_000, 5_000)
        );
        assert!(good.check().is_ok());

        let error = |change: fn(&mut Settings)| {
            let mut settings = settings(key_file);
            change(&mut settings);
            settings.check().map(|_| ()).unwrap_err()
        };
        assert_eq!(
            error(|s| s.listen = "localhost".to_owned()),
            ConfigError::BadListen
        );
        for listen in ["0.0.0.0:8471", "10.0.0.1:8471"] {
            let mut settings = settings(key_file);
            settings.listen = listen.to_owned();
            assert_eq!(
                settings.check().map(|_| ()),
                Err(ConfigError::PlaintextNotLoopback)
            );
        }
        assert_eq!(error(|s| s.max_age = 0), ConfigError::BadDuration);
        assert_eq!(error(|s| s.validity = 0), ConfigError::BadDuration);
        assert_eq!(error(|s| s.publish_timeout = 0), ConfigError::BadDuration);
        // 365 days is the longest period; beyond it, times could not be computed.
        let longest = Settings {
            max_age: 31_536_000_000,
            validity: 31_536_000_000,
            ..good.clone()
        };
        assert!(longest.check().is_ok());
        assert_eq!(error(|s| s.max_age = 31_536_000_001), ConfigError::BadDuration);
        assert_eq!(error(|s| s.validity = u64::MAX), ConfigError::BadDuration);
        assert_eq!(
            error(|s| s.subject = "facts.*".to_owned()),
            ConfigError::BadPublisher
        );
        assert_eq!(error(|s| s.publisher = String::new()), ConfigError::BadPublisher);
        assert_eq!(
            error(|s| s.broker.urls = vec!["nats://broker.example.com".to_owned()]),
            ConfigError::BadBroker
        );
        assert_eq!(
            error(|s| s.broker.user = Some("a".to_owned())),
            ConfigError::BadBroker
        );
        assert_eq!(error(|s| s.principals.clear()), ConfigError::BadPrincipals);
        assert_eq!(
            error(|s| s.principals.push(s.principals[0].clone())),
            ConfigError::BadPrincipals
        );
        assert_eq!(
            error(|s| s.principals[0].scopes.clear()),
            ConfigError::BadPrincipals
        );
        assert_eq!(
            error(|s| s.principals[0].scopes[0].strategy = Some(1)),
            ConfigError::BadScope
        );

        std::fs::set_permissions(&path, Permissions::from_mode(0o666)).unwrap();
        assert_eq!(good.check().map(|_| ()), Err(ConfigError::BadKey));
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&path, "AAAA").unwrap();
        assert_eq!(good.check().map(|_| ()), Err(ConfigError::BadKey));
        // A key of small order verifies for some bodies without any secret: 32 zero bytes, the
        // identity point.
        for low_order in [
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        ] {
            std::fs::write(&path, low_order).unwrap();
            assert_eq!(good.check().map(|_| ()), Err(ConfigError::BadKey));
        }
        // One key under two names.
        std::fs::write(&path, "11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=\n").unwrap();
        let mut twice = settings(key_file);
        twice.principals.push(Credential {
            name: "another".to_owned(),
            ..twice.principals[0].clone()
        });
        assert_eq!(twice.check().map(|_| ()), Err(ConfigError::BadPrincipals));
    }

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let schema = schemars::schema_for!(Settings);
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
        // The manifest section is read strictly.
        assert!(serde_json::from_str::<ApprovalSettings>(r#"{"approval":{},"other":1}"#).is_err());
    }
}

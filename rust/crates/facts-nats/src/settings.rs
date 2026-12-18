//! The `facts` section of a node's manifest.

use std::net::IpAddr;
use std::num::NonZeroU32;
use std::time::Duration;

use contracts::{Source, Subject};
use serde::Deserialize;

use crate::inbound::UNKNOWN_PUBLISHER;

/// A refused setting, named by its option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("facts.urls needs at least one nats:// or tls:// address without credentials in it")]
    BadUrl,
    #[error("facts.urls: an address that is not loopback must use tls://")]
    PlaintextNotLoopback,
    #[error("facts.stream and facts.consumer must not be empty")]
    EmptyName,
    #[error("facts.publishers needs at least one publisher, each with a name and a subject")]
    BadPublisher,
    #[error("facts.publishers: names must differ and no subject may contain another")]
    OverlappingPublishers,
    #[error("facts.publishers: no source_tag may equal facts.unknown_source_tag")]
    ReservedTag,
    #[error("facts.max_deliveries must be positive")]
    ZeroMaxDeliveries,
    #[error("facts.ack_wait must be positive")]
    ZeroAckWait,
    #[error("facts.user needs facts.secret_file")]
    UserWithoutSecret,
    #[error("facts.secret_file is unreadable, readable by others or empty")]
    BadSecret,
}

/// A literal NATS subject. The client adds the dot before its generated suffix.
#[derive(Debug, Clone, serde::Serialize)]
pub struct InboxPrefix(String);

impl TryFrom<String> for InboxPrefix {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if async_nats::Subject::validated(&value).is_err()
            || value.contains(['*', '>'])
            || value.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("inbox_prefix must be a literal NATS subject");
        }
        Ok(Self(value))
    }
}

impl InboxPrefix {
    /// Omission selects the client default. An explicit value must be a string, even for `_INBOX`.
    pub fn read<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<Option<Self>, D::Error> {
        String::deserialize(decoder)?
            .try_into()
            .map(Some)
            .map_err(serde::de::Error::custom)
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

pub use reader::ReaderSettings;

#[expect(
    clippy::disallowed_types,
    reason = "Serde generates float visitors for flattened field names. These settings contain no amounts."
)]
mod reader {
    use super::{Deserialize, InboxPrefix, Settings};

    /// The `facts` section. Unknown keys are refused.
    #[derive(Debug, Clone, Deserialize)]
    #[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
    #[serde(deny_unknown_fields)]
    pub struct ReaderSettings {
        #[serde(flatten)]
        pub settings: Settings,
        /// Reply subject prefix (omit for `_INBOX`). Use nonempty dot-separated tokens without
        /// whitespace, control characters, `*` or `>`. Like `urls` and `secret_file`, this belongs
        /// to the stream manifest. Adding, changing or removing it requires a new stream.
        #[serde(
            default,
            deserialize_with = "InboxPrefix::read",
            skip_serializing_if = "Option::is_none"
        )]
        #[cfg_attr(test, schemars(with = "String"))]
        pub inbox_prefix: Option<InboxPrefix>,
    }
}

/// Consumer and delivery settings shared with the in-process bridge.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The message broker's addresses.
    pub urls: Vec<String>,
    /// The JetStream stream the publishers write to. It must exist.
    pub stream: String,
    /// The durable consumer's name. It is created, or its settings updated, on connect.
    pub consumer: String,
    /// Who may publish, and on which subject.
    pub publishers: Vec<Publisher>,
    /// The source tag of a delivery on a subject no publisher has.
    #[serde(default)]
    pub unknown_source_tag: u16,
    /// Failed attempts before a delivery is parked.
    #[serde(default = "default_max_deliveries")]
    pub max_deliveries: u32,
    /// Milliseconds before an unacknowledged delivery returns.
    pub ack_wait: u64,
    /// The user name; without it the secret is used as a token.
    pub user: Option<String>,
    /// A file holding the password of `user`, or the token. It is read once, on connect, must
    /// be readable by its owner only, and surrounding whitespace is dropped.
    pub secret_file: Option<String>,
}

/// One publisher the broker authenticates. Give its broker account the right to publish on its
/// own `subject` and the subjects below it, and no other account that right.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct Publisher {
    /// The name its envelopes carry as `source`.
    pub name: String,
    /// The subject it publishes on, itself or any subject below it. No wildcards.
    pub subject: String,
    /// The node's tag for it.
    pub source_tag: u16,
}

/// The sections this crate reads from a manifest. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct FactsSettings {
    /// The consumer of a connector's facts.
    pub facts: ReaderSettings,
}

fn default_max_deliveries() -> u32 {
    5
}

/// A publisher after its checks.
#[derive(Debug)]
pub(crate) struct Binding {
    pub(crate) source: Source,
    pub(crate) subject: String,
    pub(crate) tag: u16,
}

/// Whether `subject` is `prefix` or lies below it.
pub(crate) fn within(subject: &str, prefix: &str) -> bool {
    subject
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// Checks broker addresses and says whether the connection must use TLS: only a loopback
/// address may be `nats://`, and no address may carry credentials. The errors name `facts.urls`.
pub fn requires_tls(urls: &[String]) -> Result<bool, ConfigError> {
    if urls.is_empty() {
        return Err(ConfigError::BadUrl);
    }
    let mut tls = false;
    for text in urls {
        let url = url::Url::parse(text).map_err(|_| ConfigError::BadUrl)?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ConfigError::BadUrl);
        }
        // For these schemes the `url` crate leaves an IPv4 address as a domain.
        let loopback = match url.host() {
            Some(url::Host::Domain(name)) => {
                name.eq_ignore_ascii_case("localhost")
                    || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            }
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => return Err(ConfigError::BadUrl),
        };
        match url.scheme() {
            "tls" => tls = true,
            "nats" if loopback => {}
            "nats" => return Err(ConfigError::PlaintextNotLoopback),
            _ => return Err(ConfigError::BadUrl),
        }
    }
    Ok(tls)
}

impl Settings {
    /// Checks every setting; the secret file is read when [`crate::NatsBroker`] connects.
    pub fn validate(&self) -> Result<(), ConfigError> {
        requires_tls(&self.urls)?;
        if self.stream.is_empty() || self.consumer.is_empty() {
            return Err(ConfigError::EmptyName);
        }
        self.bindings()?;
        self.max_deliveries()?;
        if self.ack_wait == 0 {
            return Err(ConfigError::ZeroAckWait);
        }
        if self.user.is_some() && self.secret_file.is_none() {
            return Err(ConfigError::UserWithoutSecret);
        }
        Ok(())
    }

    /// The limit for [`node_runtime::Bridge::new`].
    pub fn max_deliveries(&self) -> Result<NonZeroU32, ConfigError> {
        NonZeroU32::new(self.max_deliveries).ok_or(ConfigError::ZeroMaxDeliveries)
    }

    pub(crate) fn ack_wait(&self) -> Duration {
        Duration::from_millis(self.ack_wait)
    }

    pub(crate) fn bindings(&self) -> Result<Vec<Binding>, ConfigError> {
        let mut bindings: Vec<Binding> = Vec::with_capacity(self.publishers.len());
        for publisher in &self.publishers {
            let source = Source::new(publisher.name.as_str()).map_err(|_| ConfigError::BadPublisher)?;
            let subject = Subject::new(publisher.subject.as_str()).map_err(|_| ConfigError::BadPublisher)?;
            if source.as_str() == UNKNOWN_PUBLISHER || subject.as_str().split('.').any(str::is_empty) {
                return Err(ConfigError::BadPublisher);
            }
            if publisher.source_tag == self.unknown_source_tag {
                return Err(ConfigError::ReservedTag);
            }
            if bindings.iter().any(|other| {
                other.source == source
                    || within(subject.as_str(), &other.subject)
                    || within(&other.subject, subject.as_str())
            }) {
                return Err(ConfigError::OverlappingPublishers);
            }
            bindings.push(Binding {
                source,
                subject: publisher.subject.clone(),
                tag: publisher.source_tag,
            });
        }
        if bindings.is_empty() {
            return Err(ConfigError::BadPublisher);
        }
        Ok(bindings)
    }
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, FactsSettings, Publisher, Settings, requires_tls};

    fn settings() -> Settings {
        Settings {
            urls: vec!["nats://127.0.0.1:4222".to_owned()],
            stream: "FACTS".to_owned(),
            consumer: "node".to_owned(),
            publishers: vec![publisher("connector-a", "facts.a", 1)],
            unknown_source_tag: 0,
            max_deliveries: 5,
            ack_wait: 30_000,
            user: None,
            secret_file: None,
        }
    }

    fn publisher(name: &str, subject: &str, source_tag: u16) -> Publisher {
        Publisher {
            name: name.to_owned(),
            subject: subject.to_owned(),
            source_tag,
        }
    }

    #[test]
    fn plaintext_is_for_loopback_only() {
        let check = |url: &str| requires_tls(&[url.to_owned()]);
        for url in ["nats://127.0.0.1:4222", "nats://localhost", "nats://[::1]:4222"] {
            assert_eq!(check(url), Ok(false), "{url}");
        }
        assert_eq!(check("tls://broker.example.com:4222"), Ok(true));
        for url in ["nats://broker.example.com", "nats://10.0.0.1:4222"] {
            assert_eq!(check(url), Err(ConfigError::PlaintextNotLoopback), "{url}");
        }
        for url in [
            "",
            "127.0.0.1:4222",
            "http://127.0.0.1",
            "nats://user:word@127.0.0.1",
        ] {
            assert_eq!(check(url), Err(ConfigError::BadUrl), "{url}");
        }
    }

    #[test]
    fn each_bad_setting_is_named() {
        assert_eq!(settings().validate(), Ok(()));
        let with = |publishers: Vec<Publisher>| Settings {
            publishers,
            ..settings()
        };
        let first = || publisher("connector-a", "facts.a", 1);
        let cases = [
            (
                Settings {
                    urls: Vec::new(),
                    ..settings()
                },
                ConfigError::BadUrl,
            ),
            (
                Settings {
                    stream: String::new(),
                    ..settings()
                },
                ConfigError::EmptyName,
            ),
            (with(Vec::new()), ConfigError::BadPublisher),
            (
                with(vec![publisher("a", "facts.*", 1)]),
                ConfigError::BadPublisher,
            ),
            (with(vec![publisher("a", "facts.", 1)]), ConfigError::BadPublisher),
            (
                with(vec![publisher("unknown-publisher", "facts.a", 1)]),
                ConfigError::BadPublisher,
            ),
            (with(vec![publisher("a", "facts.a", 0)]), ConfigError::ReservedTag),
            (
                with(vec![first(), publisher("connector-a", "facts.b", 2)]),
                ConfigError::OverlappingPublishers,
            ),
            (
                with(vec![first(), publisher("b", "facts.a.b", 2)]),
                ConfigError::OverlappingPublishers,
            ),
            (
                with(vec![first(), publisher("b", "facts", 2)]),
                ConfigError::OverlappingPublishers,
            ),
            (
                Settings {
                    max_deliveries: 0,
                    ..settings()
                },
                ConfigError::ZeroMaxDeliveries,
            ),
            (
                Settings {
                    ack_wait: 0,
                    ..settings()
                },
                ConfigError::ZeroAckWait,
            ),
            (
                Settings {
                    user: Some("node".to_owned()),
                    ..settings()
                },
                ConfigError::UserWithoutSecret,
            ),
        ];
        for (settings, error) in cases {
            assert_eq!(settings.validate(), Err(error), "{settings:?}");
        }
        // A subject that only shares leading characters is another subject.
        assert_eq!(
            with(vec![first(), publisher("b", "facts.ab", 2)]).validate(),
            Ok(())
        );
    }

    #[test]
    fn the_reader_keeps_the_flat_section_strict_and_omits_an_absent_prefix() {
        let mut section = serde_json::to_value(settings()).unwrap();
        let reader: super::ReaderSettings = serde_json::from_value(section.clone()).unwrap();
        assert_eq!(serde_json::to_value(reader).unwrap(), section);
        section["unexpected"] = serde_json::json!("value");
        assert!(serde_json::from_value::<super::ReaderSettings>(section).is_err());
    }

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let schema = schemars::schema_for!(super::ReaderSettings);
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
        assert!(serde_json::from_str::<FactsSettings>(r#"{"facts":{},"other":1}"#).is_err());
    }
}

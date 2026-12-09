//! The `notify` section of a node's manifest.

use serde::Deserialize;

use crate::ConfigError;

/// The lowest severity that is posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(rename_all = "snake_case")]
pub enum MinSeverity {
    Info,
    #[default]
    Warning,
    Critical,
}

/// The `notify` settings. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema, serde::Serialize))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Where notices are posted.
    pub url: String,
    /// Milliseconds to wait for one post to be answered.
    pub timeout: u64,
    /// Notices below this severity are not posted.
    #[serde(default)]
    pub min_severity: MinSeverity,
    /// A file holding the bearer token the receiver expects. It is read once, when the
    /// notifier is built; surrounding whitespace is dropped.
    pub token_file: Option<String>,
}

impl Settings {
    pub(crate) fn checked_url(&self) -> Result<reqwest::Url, ConfigError> {
        use reqwest::Url;
        let url = Url::parse(&self.url).map_err(|_| ConfigError::BadUrl)?;
        match url.scheme() {
            "https" => {}
            "http" => {
                let loopback = match url.host() {
                    Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    None => return Err(ConfigError::BadUrl),
                };
                if !loopback {
                    return Err(ConfigError::PlaintextNotLoopback);
                }
            }
            _ => return Err(ConfigError::BadUrl),
        }
        Ok(url)
    }
}

#[cfg(test)]
mod tests {
    use super::Settings;

    // The committed schema is what the README's configuration reference is checked against.
    #[test]
    fn the_committed_schema_is_the_schema_of_the_settings() {
        let generated = serde_json::to_string_pretty(&schemars::schema_for!(Settings)).unwrap() + "\n";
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

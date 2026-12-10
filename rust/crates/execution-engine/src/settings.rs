//! The startup configuration: the `execution.*` settings.

use std::time::Duration;

use orders::InvalidLedger;
use serde::Deserialize;

use crate::recovery::VenueGuarantees;

/// The most bytes of `execution.id_namespace`: with a dash and any counter it fits a command id.
pub(crate) const NAMESPACE_BYTES: usize = 15;

/// The `execution` section of a node's manifest. Unknown keys are refused.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The start of every command id: 1 to 15 visible ASCII characters.
    pub id_namespace: String,
    /// The longest a command may live, in nanoseconds; at least one millisecond.
    pub command_ttl: u64,
    /// The limits reserved at startup.
    pub capacity: CapacitySettings,
    /// The memory of applied executions, so that one is not applied twice.
    pub ledger: LedgerSettings,
    /// How long a closed order is kept after the partition last took anything about it, in
    /// nanoseconds; at least `ledger.retention`, which is what it is when left out.
    #[serde(default)]
    pub closed_order_retention: Option<u64>,
    /// What each venue is declared to guarantee, each venue once. A venue that is not listed
    /// guarantees nothing, so no command to it is ever found safe to send again.
    #[serde(default)]
    pub venues: Vec<VenueSettings>,
}

/// One entry of `execution.venues`.
#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct VenueSettings {
    /// The venue id.
    pub venue: String,
    /// The venue's declared behaviour, as `orders_client.behaviour` writes it.
    pub behaviour: BehaviourSetting,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CapacitySettings {
    /// The most orders the partition holds. A closed one leaves only once
    /// `closed_order_retention` allows and room is needed.
    pub orders: usize,
    /// The most order and execution rows of one report that are staged.
    pub report_rows: usize,
    /// The most rows and orders of a report that one turn compares.
    pub report_step: usize,
    /// The most orders of a kill's sweep that one turn requests cancels for.
    pub sweep_step: usize,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct LedgerSettings {
    /// The most executions remembered within the retention.
    pub capacity: usize,
    /// How long an execution is remembered, in nanoseconds from when it was executed.
    pub retention: u64,
}

impl Settings {
    /// The longest a command may live. Give it to controls' clearing of an order.
    #[must_use]
    pub fn command_ttl(&self) -> Duration {
        Duration::from_nanos(self.command_ttl)
    }
}

/// What a venue declares it guarantees: the same table as the connector client's
/// `orders_client.behaviour`, copied here so that the retry decision reads only the manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BehaviourSetting {
    /// How a command sent again under the same command id is answered.
    pub duplicate_send: DuplicateSendSetting,
    /// A command the venue answers "not found" for can never take effect later.
    #[serde(default)]
    pub absence_is_final: bool,
}

/// How a venue answers a repeated command id: `idempotent` takes it and makes no second order;
/// `refused` refuses it, which is no resend guarantee, as that refusal would be taken as the
/// refusal of the command, whose first send may be working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DuplicateSendSetting {
    Idempotent,
    Refused,
}

impl From<BehaviourSetting> for VenueGuarantees {
    fn from(behaviour: BehaviourSetting) -> Self {
        Self {
            absence_is_final: behaviour.absence_is_final,
            idempotent_resend: behaviour.duplicate_send == DuplicateSendSetting::Idempotent,
        }
    }
}

/// A configuration refused at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("execution.id_namespace must be 1 to 15 visible ASCII characters")]
    Namespace,
    #[error("execution.command_ttl must be at least one millisecond")]
    CommandTtl,
    #[error("execution.capacity.orders must be positive")]
    NoOrders,
    #[error("execution.capacity.report_rows must be positive")]
    NoReportRows,
    #[error("execution.capacity.report_step must be positive")]
    NoReportStep,
    #[error("execution.capacity.sweep_step must be positive")]
    NoSweepStep,
    #[error("execution.venues has a venue that is not a venue id")]
    Venue,
    #[error("execution.venues lists a venue twice")]
    DuplicateVenue,
    #[error("execution.closed_order_retention must be at least execution.ledger.retention")]
    ClosedOrderRetention,
    #[error("execution.ledger: {0}")]
    Ledger(#[from] InvalidLedger),
    #[error("the memory of the execution partition cannot be reserved")]
    Memory,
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

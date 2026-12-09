//! The validated, ordered table of a node's detectors.

use std::sync::Arc;
use std::time::Duration;

use crate::detector::{Detector, Entry, InvalidDetector, Registration};
use crate::register::ControlId;
use crate::register::{ControlType, Enforcer, Register, Trigger};

/// The detectors of a node, in ascending id order. Immutable and shared by the state banks.
#[derive(Debug, Default)]
pub(crate) struct Detectors {
    entries: Vec<Entry>,
    lateness: Duration,
}

impl Detectors {
    pub(crate) fn new(
        register: &Register,
        registrations: Vec<Registration>,
        implementations: &[Arc<dyn Detector>],
        lateness: Duration,
    ) -> Result<Self, InvalidDetector> {
        let mut entries = Vec::with_capacity(registrations.len());
        for registration in registrations {
            let id = registration.control;
            let control = register
                .get(id)
                .filter(|control| {
                    control.kind == ControlType::Detective && control.enforcer == Enforcer::Controls
                })
                .ok_or(InvalidDetector::NotRegistered(id))?;
            let code = implementations
                .iter()
                .find(|code| code.name() == registration.implementation && code.version() == control.version)
                .ok_or(InvalidDetector::NoImplementation(id))?;
            let period = match control.trigger {
                Trigger::Timer(period) => Some(period),
                Trigger::BothBarriers | Trigger::PerOrder | Trigger::OnFact => None,
            };
            if registration.scopes.is_empty()
                || registration.max_findings == 0
                || (period.is_none() && registration.subscriptions.is_empty())
            {
                return Err(InvalidDetector::Incomplete(id));
            }
            entries.push(Entry {
                control: id,
                version: control.version,
                period,
                scopes: registration.scopes.into(),
                subscriptions: registration
                    .subscriptions
                    .iter()
                    .fold(0, |bits, kind| bits | kind.bit()),
                parameters: Arc::new(registration.parameters),
                state_schema_version: registration.state_schema_version,
                restriction: registration.restriction,
                release: registration.release,
                state_bytes: registration.state_bytes,
                max_findings: registration.max_findings,
                code: Arc::clone(code),
            });
        }
        entries.sort_by_key(|entry| entry.control);
        for pair in entries.windows(2) {
            if let [first, second] = pair
                && first.control == second.control
            {
                return Err(InvalidDetector::Duplicate(second.control));
            }
        }
        Ok(Self { entries, lateness })
    }

    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub(crate) fn position(&self, control: ControlId) -> Option<usize> {
        self.entries
            .binary_search_by_key(&control, |entry| entry.control)
            .ok()
    }

    pub(crate) fn lateness(&self) -> Duration {
        self.lateness
    }
}

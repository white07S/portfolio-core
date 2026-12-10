//! The start-up check of the venue's behaviour, which a manifest declares twice.

use serde::Deserialize;

use crate::settings::BehaviourSetting;

/// One entry of the manifest's `execution.venues`, as this check reads it. Unknown keys are
/// refused.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListedVenue {
    /// The venue id.
    pub venue: String,
    /// The behaviour the execution engine relies on.
    pub behaviour: BehaviourSetting,
}

/// Why the two declarations of a venue's behaviour do not stand together.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BehaviourMismatch {
    #[error("execution.venues does not list the connector client's venue {venue}")]
    NotListed { venue: String },
    #[error("orders_client.behaviour differs from execution.venues[].behaviour of venue {venue}")]
    Differs { venue: String },
}

/// Refuses a manifest whose `execution.venues` does not declare for `venue`, the venue whose
/// orders go to the connector, what `orders_client.behaviour` (`client`) declares.
///
/// The execution engine decides a resend from `execution.venues` alone, so call this at start-up,
/// before the node runs, once for each connector client.
pub fn check_declared_behaviour(
    venue: &str,
    client: BehaviourSetting,
    execution_venues: &[ListedVenue],
) -> Result<(), BehaviourMismatch> {
    let mut listed = execution_venues
        .iter()
        .filter(|entry| entry.venue == venue)
        .peekable();
    let venue = || venue.to_owned();
    if listed.peek().is_none() {
        return Err(BehaviourMismatch::NotListed { venue: venue() });
    }
    if listed.any(|entry| entry.behaviour != client) {
        return Err(BehaviourMismatch::Differs { venue: venue() });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BehaviourMismatch, ListedVenue, check_declared_behaviour};
    use crate::settings::{BehaviourSetting, DuplicateSendSetting};

    const DECLARED: BehaviourSetting = BehaviourSetting {
        duplicate_send: DuplicateSendSetting::Idempotent,
        absence_is_final: false,
    };

    fn listed(venue: &str, behaviour: BehaviourSetting) -> ListedVenue {
        ListedVenue {
            venue: venue.to_owned(),
            behaviour,
        }
    }

    fn check(venues: &[ListedVenue]) -> Result<(), BehaviourMismatch> {
        check_declared_behaviour("V1", DECLARED, venues)
    }

    #[test]
    fn agreement_is_accepted_whatever_other_venues_declare() {
        let other = BehaviourSetting {
            duplicate_send: DuplicateSendSetting::Refused,
            ..DECLARED
        };
        assert_eq!(check(&[listed("V2", other), listed("V1", DECLARED)]), Ok(()));
    }

    #[test]
    fn a_venue_that_is_not_listed_is_refused() {
        let refused = Err(BehaviourMismatch::NotListed {
            venue: "V1".to_owned(),
        });
        assert_eq!(check(&[]), refused);
        assert_eq!(check(&[listed("V2", DECLARED)]), refused);
    }

    #[test]
    fn a_difference_in_either_setting_is_refused() {
        let refused = Err(BehaviourMismatch::Differs {
            venue: "V1".to_owned(),
        });
        let resend = BehaviourSetting {
            duplicate_send: DuplicateSendSetting::Refused,
            ..DECLARED
        };
        let absence = BehaviourSetting {
            absence_is_final: true,
            ..DECLARED
        };
        assert_eq!(check(&[listed("V1", resend)]), refused);
        assert_eq!(check(&[listed("V1", absence)]), refused);
        // Listed twice: every entry has to agree.
        assert_eq!(check(&[listed("V1", DECLARED), listed("V1", absence)]), refused);
    }
}

//! The node's saved form of the risk partition.

use clock::Timestamp;
use contracts::{ClientOrderId, OrderSide};
use ids::InstrumentId;
use journal::wire::timestamp;
use money::{Currency, Notional, Price, Quantity, Size};
use risk_engine::{
    AttributedPosition, Owner, RiskScope, RiskState, SavedReservation, SavedTerms, SavedWindow, UsageEntry,
};
use serde::{Deserialize, Serialize};

use crate::saved::{VERSION, form, list, option};
use crate::wire::{StrategyTagDef, account, currency, price, quantity, size};
use crate::{Persist, StateRefused, StrategyTag};

/// A [`RiskScope`] in the node's saved form of a [`crate::Scope`].
pub(crate) mod saved_scope {
    use risk_engine::RiskScope;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::Scope;
    use crate::controls::{risk_scope, scope};
    use crate::wire::ScopeDef;

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Saved(#[serde(with = "ScopeDef")] Scope);

    pub(crate) fn serialize<S: Serializer>(value: &RiskScope, serializer: S) -> Result<S::Ok, S::Error> {
        Saved(scope(*value)).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<RiskScope, D::Error> {
        Ok(risk_scope(Saved::deserialize(deserializer)?.0))
    }
}

mod notional {
    use money::Notional;
    use serde::{Deserializer, Serializer, de, ser};

    pub(super) fn serialize<S: Serializer>(value: &Notional, serializer: S) -> Result<S::Ok, S::Error> {
        let value = value.to_decimal().map_err(ser::Error::custom)?;
        journal::wire::decimal::serialize(&value, serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Notional, D::Error> {
        Notional::from_decimal(journal::wire::decimal::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Owner", deny_unknown_fields)]
struct OwnerDef {
    #[serde(with = "account")]
    account: orders::Scope,
    #[serde(with = "StrategyTagDef")]
    strategy: StrategyTag,
    instrument: InstrumentId,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "SavedTerms", deny_unknown_fields)]
struct TermsDef {
    #[serde(with = "option")]
    remaining: Option<Quantity>,
    #[serde(with = "price")]
    price: Price,
}

form!(SavedTerms => TermsDef);

#[derive(Serialize, Deserialize)]
#[serde(remote = "SavedReservation", deny_unknown_fields)]
struct ReservationDef {
    order: ClientOrderId,
    generation: u64,
    #[serde(with = "OwnerDef")]
    owner: Owner,
    side: OrderSide,
    #[serde(with = "currency")]
    currency: Currency,
    #[serde(with = "TermsDef")]
    terms: SavedTerms,
    #[serde(with = "option")]
    proposed: Option<SavedTerms>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "AttributedPosition", deny_unknown_fields)]
struct PositionDef {
    #[serde(with = "StrategyTagDef")]
    strategy: StrategyTag,
    instrument: InstrumentId,
    #[serde(with = "size")]
    bought: Size,
    #[serde(with = "size")]
    sold: Size,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "UsageEntry", deny_unknown_fields)]
struct UsageDef {
    #[serde(with = "timestamp")]
    at: Timestamp,
    instrument: InstrumentId,
    #[serde(with = "currency")]
    currency: Currency,
    #[serde(with = "quantity")]
    quantity: Quantity,
    #[serde(with = "notional")]
    notional: Notional,
}

form!(
    SavedReservation => ReservationDef,
    AttributedPosition => PositionDef,
    UsageEntry => UsageDef,
);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    #[serde(with = "saved_scope")]
    scope: RiskScope,
    /// Oldest first.
    #[serde(with = "list")]
    entries: Vec<UsageEntry>,
}

/// The risk partition as plain data: reservations and totals in the order the partition holds
/// them, and each window's admissions.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskSnapshot {
    version: u32,
    next_generation: u64,
    #[serde(with = "list")]
    reservations: Vec<SavedReservation>,
    #[serde(with = "list")]
    positions: Vec<AttributedPosition>,
    windows: Vec<Window>,
}

impl Persist for RiskState {
    type Data = RiskSnapshot;

    fn empty_data(&self) -> RiskSnapshot {
        RiskSnapshot {
            version: VERSION,
            next_generation: 0,
            reservations: Vec::with_capacity(self.reservation_capacity()),
            positions: Vec::with_capacity(self.position_capacity()),
            windows: self
                .windows()
                .map(|(limit, window)| Window {
                    scope: window.scope,
                    entries: Vec::with_capacity(limit),
                })
                .collect(),
        }
    }

    fn save(&self, data: &mut RiskSnapshot) {
        data.version = VERSION;
        data.next_generation = self.next_generation();
        data.reservations.clear();
        data.reservations
            .extend(self.reservations().map(risk_engine::Reservation::saved));
        data.positions.clear();
        data.positions.extend(self.positions().copied());
        for (saved, (_, window)) in data.windows.iter_mut().zip(self.windows()) {
            saved.scope = window.scope;
            saved.entries.clear();
            saved.entries.extend(window.entries.copied());
        }
    }

    fn restore(&mut self, data: &RiskSnapshot) -> Result<(), StateRefused> {
        if data.version != VERSION {
            return Err(StateRefused);
        }
        RiskState::restore(
            self,
            data.reservations.iter().copied(),
            data.positions.iter().copied(),
            data.windows.iter().map(|window| SavedWindow {
                scope: window.scope,
                entries: window.entries.iter().copied(),
            }),
            data.next_generation,
        )
        .map_err(|_| StateRefused)
    }
}

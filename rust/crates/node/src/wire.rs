//! The version-1 JSON form of the node's messages, as serde adapters over the types themselves.
//! A new variant or field does not compile until it has a stable name here.
//!
//! The public adapters are for your own durable data, such as the holds in controls' partition:
//! `#[serde(with = "node::wire::code")]`, `#[serde(with = "node::wire::ScopeDef")]` and
//! `#[serde(with = "node::wire::HoldRequestDef")]`.

use clock::Timestamp;
use contracts::OrderSide;
use controls_engine::{
    ApprovalStatus, ApprovalTerms, BarField, Comparison, DecisionCode, EvidenceKind, RequiredRole,
};
use data_engine::{
    Admitted, BarInterval, Continuity, Defects, Freshness, MissingRange, Observation, QualityChange,
    Recovered, Refusal, Rejection, StreamKey, StreamKind, Value,
};
use execution_engine::Query;
use ids::{
    AccountId, ClientOrderId, CommandId, EvidenceId, ExecutionId, ExecutionPhase, FeeId, InstrumentId,
    MovementId, PhaseId, SessionId, VenueId, VenueOrderId,
};
use journal::RecordSeq;
use journal::wire::{decimal, source, timestamp};
use market_data::{Aggressor, Bar, Header, Quote, SourceTag, Trade};
use money::{Currency, Notional, Price, Quantity, Size};
use orders::{CommandOutcome, Execution, Fill, OrderEvent, RejectCode, Status};
use portfolio::{
    AdoptedLot, Adoption, Balance, CashConversion, CashMovement, ExecutionFee, FeeStatus, MovementKind,
    MovementTotals, ReportedPosition,
};
use portfolio_engine::{
    AccountingId, AccountingInput, AccountingRefusal, AdoptionChange, Classification, Confirmation,
    ConversionChange, ConversionLeg, Defect, Difference, FeeChange, ForeignClass, MovementChange,
    PortfolioChange, Refused, ReportFinding, ReportResult, ReportSummary,
};
use risk_engine::{Breach, Check, Measure, Measurement, Reference, RuleId, RuleRefusal, Unit};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use timers::{Generation, TimerFired, TimerId};

use crate::{
    Approval, ApprovalFact, BreachCause, Code, CommandResult, Completeness, Correlation, DataFact, Engine,
    Evidence, Fact, Finding, HoldChange, HoldRequest, Input, LifecycleInput, MarketData, Notice,
    OperatorCommand, OperatorInput, OperatorRefusal, OrderChange, PrincipalTag, Reason, ReconciliationResult,
    ReconciliationRow, Restriction, Scope, Severity, StrategyTag, TradingState, TurnError, VenueFact,
};

/// A [`Code`] as its [`Code::wire_name`].
pub mod code {
    use serde::{Deserializer, Serializer, de};

    use crate::Code;

    pub fn serialize<S: Serializer>(value: &Code, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.wire_name())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Code, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = Code;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("the name of a code")
            }
            fn visit_str<E: de::Error>(self, name: &str) -> Result<Code, E> {
                Code::ALL
                    .into_iter()
                    .find(|code| code.wire_name() == name)
                    .ok_or_else(|| E::custom("unknown code"))
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

/// `price`, `quantity` and `size`: exact decimal text, checked by the type's constructor.
macro_rules! amount {
    ($module:ident, $type:ident) => {
        pub(crate) mod $module {
            use super::*;

            pub(crate) fn serialize<S: Serializer>(value: &$type, serializer: S) -> Result<S::Ok, S::Error> {
                decimal::serialize(&value.to_decimal(), serializer)
            }

            pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<$type, D::Error> {
                $type::from_decimal(decimal::deserialize(deserializer)?).map_err(de::Error::custom)
            }
        }
    };
}

amount!(price, Price);
amount!(quantity, Quantity);
amount!(size, Size);

/// [`Notional::to_units`] as text, which every JSON reader keeps exact. A decimal cannot hold
/// every notional.
pub(crate) mod notional {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(value: &Notional, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&value.to_units())
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Notional, D::Error> {
        <&str>::deserialize(deserializer)?
            .parse()
            .map(Notional::from_units)
            .map_err(de::Error::custom)
    }
}

pub(crate) mod optional_price {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Amount(#[serde(with = "price")] Price);

    pub(crate) fn serialize<S: Serializer>(value: &Option<Price>, serializer: S) -> Result<S::Ok, S::Error> {
        value.map(Amount).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Price>, D::Error> {
        Ok(Option::<Amount>::deserialize(deserializer)?.map(|amount| amount.0))
    }
}

/// Adapts a foreign type that is built by a constructor, through a data struct with its fields.
macro_rules! through {
    ($module:ident, $type:ty, $data:ident, $take:expr, $build:expr) => {
        pub(crate) mod $module {
            use super::*;

            pub(crate) fn serialize<S: Serializer>(value: &$type, serializer: S) -> Result<S::Ok, S::Error> {
                let take: fn(&$type) -> $data = $take;
                take(value).serialize(serializer)
            }

            pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<$type, D::Error> {
                let build: fn($data) -> Result<$type, D::Error> = $build;
                build($data::deserialize(deserializer)?)
            }
        }
    };
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrencyData<'a> {
    code: &'a str,
    scale: u32,
}

pub(crate) mod currency {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(value: &Currency, serializer: S) -> Result<S::Ok, S::Error> {
        let data = CurrencyData {
            code: value.code(),
            scale: value.scale(),
        };
        data.serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Currency, D::Error> {
        let data = CurrencyData::deserialize(deserializer)?;
        Currency::new(data.code, data.scale).map_err(de::Error::custom)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountData {
    venue: VenueId,
    account: AccountId,
}

through!(
    account,
    orders::Scope,
    AccountData,
    |scope| AccountData {
        venue: scope.venue(),
        account: scope.account()
    },
    |data| orders::Scope::new(data.venue.as_str(), data.account.as_str()).map_err(de::Error::custom)
);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeaderData {
    instrument: InstrumentId,
    #[serde(with = "source")]
    source: SourceTag,
    #[serde(with = "timestamp")]
    event_time: Timestamp,
    #[serde(with = "timestamp")]
    receive_time: Timestamp,
}

impl HeaderData {
    fn of(header: Header) -> Self {
        Self {
            instrument: header.instrument,
            source: header.source,
            event_time: header.event_time,
            receive_time: header.receive_time,
        }
    }

    fn header(self) -> Header {
        Header::new(self.instrument, self.source, self.event_time, self.receive_time)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BarData {
    header: HeaderData,
    #[serde(with = "timestamp")]
    open_time: Timestamp,
    #[serde(with = "price")]
    open: Price,
    #[serde(with = "price")]
    high: Price,
    #[serde(with = "price")]
    low: Price,
    #[serde(with = "price")]
    close: Price,
    #[serde(with = "size")]
    volume: Size,
}

through!(
    bar,
    Bar,
    BarData,
    |bar| BarData {
        header: HeaderData::of(bar.header),
        open_time: bar.open_time,
        open: bar.open,
        high: bar.high,
        low: bar.low,
        close: bar.close,
        volume: bar.volume,
    },
    |data| Ok(Bar::new(
        data.header.header(),
        data.open_time,
        data.open,
        data.high,
        data.low,
        data.close,
        data.volume
    ))
);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Level {
    #[serde(with = "price")]
    price: Price,
    #[serde(with = "quantity")]
    quantity: Quantity,
}

impl Level {
    fn of((price, quantity): (Price, Quantity)) -> Self {
        Self { price, quantity }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QuoteData {
    header: HeaderData,
    bid: Option<Level>,
    ask: Option<Level>,
}

through!(
    quote,
    Quote,
    QuoteData,
    |quote| QuoteData {
        header: HeaderData::of(quote.header),
        bid: quote.bid.map(Level::of),
        ask: quote.ask.map(Level::of),
    },
    |data| Ok(Quote::new(
        data.header.header(),
        data.bid.map(|level| (level.price, level.quantity)),
        data.ask.map(|level| (level.price, level.quantity)),
    ))
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Aggressor", rename_all = "snake_case")]
enum AggressorDef {
    Buy,
    Sell,
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TradeData {
    header: HeaderData,
    #[serde(with = "price")]
    price: Price,
    #[serde(with = "quantity")]
    quantity: Quantity,
    #[serde(with = "AggressorDef")]
    aggressor: Aggressor,
}

through!(
    trade,
    Trade,
    TradeData,
    |trade| TradeData {
        header: HeaderData::of(trade.header),
        price: trade.price,
        quantity: trade.quantity,
        aggressor: trade.aggressor,
    },
    |data| Ok(Trade::new(
        data.header.header(),
        data.price,
        data.quantity,
        data.aggressor
    ))
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Value", rename_all = "snake_case", deny_unknown_fields)]
enum ValueDef {
    Quote(#[serde(with = "quote")] Quote),
    Trade(#[serde(with = "trade")] Trade),
    Bar(
        #[serde(with = "bar")] Bar,
        #[serde(with = "BarIntervalDef")] BarInterval,
    ),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "BarInterval")]
struct BarIntervalDef(u16);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Observation", deny_unknown_fields)]
pub(crate) struct ObservationDef {
    #[serde(with = "ValueDef")]
    value: Value,
    revision: u32,
    generation: u32,
    sequence: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Continuity", rename_all = "snake_case")]
enum ContinuityDef {
    Native,
    IngressCounter,
}

/// Defects as their bits; an unknown bit is refused.
pub(crate) mod defects {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(value: &Defects, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(value.bits())
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Defects, D::Error> {
        Defects::from_bits(u8::deserialize(deserializer)?).ok_or_else(|| de::Error::custom("unknown defect"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MissingData {
    first: u64,
    last: u64,
}

pub(crate) mod missing {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<MissingRange>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .map(|range| MissingData {
                first: range.first,
                last: range.last,
            })
            .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<MissingRange>, D::Error> {
        Ok(
            Option::<MissingData>::deserialize(deserializer)?.map(|data| MissingRange {
                first: data.first,
                last: data.last,
            }),
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Admitted", deny_unknown_fields)]
struct AdmittedDef {
    #[serde(with = "ObservationDef")]
    observation: Observation,
    #[serde(with = "ContinuityDef")]
    continuity: Continuity,
    #[serde(with = "defects")]
    defects: Defects,
    #[serde(with = "missing")]
    missing: Option<MissingRange>,
    #[serde(with = "freshness")]
    freshness: Freshness,
}

/// A [`Freshness`] as its [`Freshness::wire_name`].
pub(crate) mod freshness {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(value: &Freshness, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.wire_name())
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Freshness, D::Error> {
        let name = String::deserialize(deserializer)?;
        Freshness::ALL
            .into_iter()
            .find(|state| state.wire_name() == name)
            .ok_or_else(|| de::Error::custom("unknown freshness"))
    }
}

/// The version-1 form of a [`StreamKey`]: the source, the instrument and the kind, a bar naming
/// its interval.
#[derive(Serialize, Deserialize)]
#[serde(remote = "StreamKey", deny_unknown_fields)]
struct StreamKeyDef {
    #[serde(with = "source")]
    source: SourceTag,
    instrument: InstrumentId,
    #[serde(with = "StreamKindDef")]
    kind: StreamKind,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "StreamKind", rename_all = "snake_case")]
enum StreamKindDef {
    Quote,
    Trade,
    Bar(#[serde(with = "BarIntervalDef")] BarInterval),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "QualityChange", deny_unknown_fields)]
struct QualityChangeDef {
    #[serde(with = "StreamKeyDef")]
    stream: StreamKey,
    #[serde(with = "freshness")]
    freshness: Freshness,
    #[serde(with = "defects")]
    defects: Defects,
    #[serde(with = "missing")]
    missing: Option<MissingRange>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Recovered", deny_unknown_fields)]
struct RecoveredDef {
    #[serde(with = "StreamKeyDef")]
    stream: StreamKey,
    generation: u32,
    sequence: u64,
    #[serde(with = "defects")]
    cleared: Defects,
}

/// A [`Refusal`] as its [`Refusal::wire_name`].
mod refusal {
    use super::*;

    pub(super) fn serialize<S: Serializer>(value: &Refusal, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.wire_name())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Refusal, D::Error> {
        let name = String::deserialize(deserializer)?;
        Refusal::ALL
            .into_iter()
            .find(|reason| reason.wire_name() == name)
            .ok_or_else(|| de::Error::custom("unknown refusal"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Rejection", deny_unknown_fields)]
struct RejectionDef {
    #[serde(with = "refusal")]
    reason: Refusal,
    #[serde(with = "source")]
    source: SourceTag,
    instrument: InstrumentId,
    known_instrument: bool,
    position: Option<(u32, u64)>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "MarketData", rename_all = "snake_case", deny_unknown_fields)]
enum MarketDataDef {
    Observation(#[serde(with = "ObservationDef")] Observation),
    Recovery(#[serde(with = "ObservationDef")] Observation),
    Bar(#[serde(with = "bar")] Bar),
    Quote(#[serde(with = "quote")] Quote),
    Trade(#[serde(with = "trade")] Trade),
    InstrumentRevision { instrument: InstrumentId, revision: u32 },
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "portfolio::LeftOut", deny_unknown_fields)]
struct LeftOutDef {
    conid: i32,
    #[serde(with = "decimal")]
    quantity: Decimal,
    #[serde(with = "currency")]
    currency: Currency,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ReportedPosition", deny_unknown_fields)]
pub(crate) struct ReportedPositionDef {
    instrument: InstrumentId,
    #[serde(with = "decimal")]
    quantity: Decimal,
    #[serde(with = "currency")]
    currency: Currency,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BalanceData {
    #[serde(with = "decimal")]
    amount: Decimal,
    #[serde(with = "currency")]
    currency: Currency,
}

through!(
    balance,
    Balance,
    BalanceData,
    |balance| BalanceData {
        amount: balance.amount(),
        currency: balance.currency()
    },
    |data| Ok(Balance::new(data.amount, data.currency))
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Fill", deny_unknown_fields)]
struct FillDef {
    execution_id: ExecutionId,
    #[serde(with = "quantity")]
    quantity: Quantity,
    #[serde(with = "price")]
    price: Price,
    #[serde(with = "timestamp")]
    executed_at: Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Execution", deny_unknown_fields)]
pub(crate) struct ExecutionDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    instrument: InstrumentId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    #[serde(with = "FillDef")]
    fill: Fill,
    #[serde(with = "currency")]
    currency: Currency,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ReconciliationRow", rename_all = "snake_case", deny_unknown_fields)]
enum ReconciliationRowDef {
    LeftOut(#[serde(with = "LeftOutDef")] portfolio::LeftOut),
    LeftOutTraded,
    Position(#[serde(with = "ReportedPositionDef")] ReportedPosition),
    Cash(#[serde(with = "balance")] Balance),
    Order {
        client_order_id: ClientOrderId,
        venue_order_id: VenueOrderId,
        #[serde(with = "quantity")]
        quantity: Quantity,
        #[serde(with = "size")]
        filled: Size,
        #[serde(with = "phase")]
        phase: PhaseId,
    },
    Execution(#[serde(with = "ExecutionDef")] Execution),
    UnattributedExecution {
        execution_id: ExecutionId,
        #[serde(with = "timestamp")]
        executed_at: Timestamp,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Completeness", deny_unknown_fields)]
struct CompletenessDef {
    orders: bool,
    executions: bool,
    positions: bool,
    cash: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "OrderEvent", rename_all = "snake_case", deny_unknown_fields)]
enum OrderEventDef {
    Acknowledged,
    Rejected {
        code: RejectCode,
    },
    Cancelled,
    Modified {
        #[serde(with = "quantity")]
        quantity: Quantity,
        #[serde(with = "optional_price")]
        limit_price: Option<Price>,
    },
    CommandUnknown {
        command_id: CommandId,
    },
    CommandConfirmed {
        command_id: CommandId,
    },
    CommandRefused {
        command_id: CommandId,
        code: RejectCode,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CommandOutcome", rename_all = "snake_case", deny_unknown_fields)]
enum CommandOutcomeDef {
    Success,
    Refused { code: RejectCode },
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "VenueFact", rename_all = "snake_case", deny_unknown_fields)]
enum VenueFactDef {
    Order {
        #[serde(with = "account")]
        scope: orders::Scope,
        client_order_id: ClientOrderId,
        #[serde(with = "OrderEventDef")]
        event: OrderEvent,
    },
    Execution(#[serde(with = "ExecutionDef")] Execution),
    ReconciliationRow {
        request_id: CommandId,
        #[serde(with = "account")]
        scope: orders::Scope,
        #[serde(with = "ReconciliationRowDef")]
        row: ReconciliationRow,
    },
    ReconciliationEnd {
        request_id: CommandId,
        #[serde(with = "account")]
        scope: orders::Scope,
        rows: u64,
        #[serde(with = "timestamp")]
        cutoff: Timestamp,
        #[serde(with = "CompletenessDef")]
        complete: Completeness,
    },
    CommandNotFound {
        #[serde(with = "account")]
        scope: orders::Scope,
        command_id: CommandId,
        client_order_id: ClientOrderId,
        #[serde(with = "timestamp")]
        observed_at: Timestamp,
    },
    SessionStatus {
        venue: VenueId,
        connected: bool,
    },
    CommandDelivery {
        command_id: CommandId,
        client_order_id: ClientOrderId,
        #[serde(with = "CommandOutcomeDef")]
        outcome: CommandOutcome,
    },
}

mod timer_id {
    use super::*;

    pub(super) fn serialize<S: Serializer>(value: &TimerId, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.get())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<TimerId, D::Error> {
        u64::deserialize(deserializer).map(TimerId::new)
    }
}

mod generation {
    use super::*;

    pub(super) fn serialize<S: Serializer>(value: &Generation, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.get())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Generation, D::Error> {
        u64::deserialize(deserializer).map(Generation::new)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TimerFired", deny_unknown_fields)]
pub(crate) struct TimerFiredDef {
    #[serde(with = "timer_id")]
    timer_id: TimerId,
    #[serde(with = "generation")]
    generation: Generation,
    #[serde(with = "timestamp")]
    scheduled_at: Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "PrincipalTag")]
struct PrincipalTagDef(u16);

#[derive(Serialize, Deserialize)]
#[serde(remote = "StrategyTag")]
pub(crate) struct StrategyTagDef(u16);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Engine", rename_all = "snake_case")]
enum EngineDef {
    Validators,
    Data,
    Strategy,
    Risk,
    Controls,
    Execution,
    Portfolio,
    Kernel,
}

/// The version-1 form of a [`Scope`].
#[derive(Serialize, Deserialize)]
#[serde(remote = "Scope", rename_all = "snake_case")]
pub enum ScopeDef {
    Node,
    Account(#[serde(with = "account")] orders::Scope),
    Strategy(#[serde(with = "StrategyTagDef")] StrategyTag),
    Instrument(InstrumentId),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "OperatorCommand", rename_all = "snake_case", deny_unknown_fields)]
enum OperatorCommandDef {
    Halt {
        #[serde(with = "ScopeDef")]
        scope: Scope,
    },
    Kill {
        #[serde(with = "ScopeDef")]
        scope: Scope,
    },
    Cancel {
        client_order_id: ClientOrderId,
    },
    Reconcile {
        #[serde(with = "account")]
        scope: orders::Scope,
    },
    ReleaseHold {
        #[serde(with = "EngineDef")]
        source: Engine,
        #[serde(with = "ScopeDef")]
        scope: Scope,
        #[serde(with = "ReasonDef")]
        reason: Reason,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "RequiredRole", rename_all = "snake_case")]
enum RequiredRoleDef {
    HaltCancel,
    ReleaseHold,
    ReleaseHoldOrHaltCancel,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "OperatorRefusal", rename_all = "snake_case")]
enum OperatorRefusalDef {
    MissingRole(#[serde(with = "RequiredRoleDef")] RequiredRole),
    Expired,
    Duplicate,
    Conflict,
    LifetimeTooLong,
    CapacityReached,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "OperatorInput", deny_unknown_fields)]
struct OperatorInputDef {
    command_id: CommandId,
    #[serde(with = "PrincipalTagDef")]
    principal: PrincipalTag,
    #[serde(with = "timestamp")]
    expires_at: Timestamp,
    #[serde(with = "OperatorCommandDef")]
    command: OperatorCommand,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Approval", deny_unknown_fields)]
struct ApprovalDef {
    request_id: CommandId,
    approved: bool,
    #[serde(with = "ScopeDef")]
    scope: Scope,
    #[serde(with = "PrincipalTagDef")]
    principal: PrincipalTag,
    #[serde(with = "timestamp")]
    expires_at: Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "LifecycleInput", rename_all = "snake_case", deny_unknown_fields)]
enum LifecycleInputDef {
    Start,
    Stop,
    IngressGap {
        #[serde(with = "source")]
        source: SourceTag,
    },
    InputFault {
        #[serde(with = "source")]
        source: SourceTag,
        #[serde(with = "code")]
        code: Code,
    },
    DeliveryCheck {
        record: RecordSeq,
        command_id: CommandId,
        client_order_id: ClientOrderId,
        #[serde(with = "code")]
        code: Code,
    },
    DeliveryFailed {
        record: RecordSeq,
        command_id: CommandId,
        client_order_id: ClientOrderId,
        #[serde(with = "code")]
        code: Code,
    },
    ReportContinue {
        request_id: CommandId,
        #[serde(with = "account")]
        scope: orders::Scope,
    },
    SweepContinue,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Input", rename_all = "snake_case")]
pub(crate) enum InputDef {
    Market(#[serde(with = "MarketDataDef")] MarketData),
    Venue(#[serde(with = "VenueFactDef")] VenueFact),
    Timer(#[serde(with = "TimerFiredDef")] TimerFired),
    Operator(#[serde(with = "OperatorInputDef")] OperatorInput),
    Approval(#[serde(with = "ApprovalDef")] Approval),
    Lifecycle(#[serde(with = "LifecycleInputDef")] LifecycleInput),
    Accounting(#[serde(with = "AccountingInputDef")] AccountingInput),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Severity", rename_all = "snake_case")]
enum SeverityDef {
    Info,
    Warning,
    Critical,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Correlation", deny_unknown_fields)]
struct CorrelationDef {
    command_id: Option<CommandId>,
    client_order_id: Option<ClientOrderId>,
    execution_id: Option<ExecutionId>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StrategyRecordData {
    message_version: journal::SchemaVersion<1>,
    #[serde(with = "StrategyTagDef")]
    strategy: StrategyTag,
    code: u16,
    #[serde(deserialize_with = "Option::deserialize")]
    order: Option<ClientOrderId>,
    values: [Option<i64>; 4],
    #[serde(deserialize_with = "Option::deserialize")]
    instrument: Option<InstrumentId>,
}

through!(
    strategy_record,
    crate::StrategyRecord,
    StrategyRecordData,
    |record| StrategyRecordData {
        message_version: journal::SchemaVersion,
        strategy: record.strategy,
        code: record.decision.code,
        order: record.decision.order,
        values: record.decision.values,
        instrument: record.decision.instrument,
    },
    |data| Ok(crate::StrategyRecord {
        strategy: data.strategy,
        decision: strategy_engine::DecisionRecord {
            code: data.code,
            order: data.order,
            values: data.values,
            instrument: data.instrument,
        },
    })
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Notice", deny_unknown_fields)]
pub(crate) struct NoticeDef {
    #[serde(with = "EngineDef")]
    source: Engine,
    #[serde(with = "SeverityDef")]
    severity: Severity,
    #[serde(with = "code")]
    code: Code,
    #[serde(default, with = "optional_reason", skip_serializing_if = "Option::is_none")]
    hold_reason: Option<Reason>,
    #[serde(with = "ScopeDef")]
    scope: Scope,
    #[serde(with = "CorrelationDef")]
    correlation: Correlation,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Restriction", rename_all = "snake_case")]
enum RestrictionDef {
    ReduceOnly,
    Halt,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Reason", rename_all = "snake_case")]
enum ReasonDef {
    Fault(#[serde(with = "code")] Code),
    Strategy,
    Startup,
    Operator,
    Shutdown,
    Kill,
    Finding { control: u32, number: Option<u16> },
    Breach { rule: Option<u32> },
    AuditLog,
    SessionLost,
    IngressGap,
}

/// The version-1 form of a [`HoldRequest`].
#[derive(Serialize, Deserialize)]
#[serde(remote = "HoldRequest", deny_unknown_fields)]
pub struct HoldRequestDef {
    #[serde(with = "EngineDef")]
    source: Engine,
    #[serde(with = "ScopeDef")]
    scope: Scope,
    #[serde(with = "ReasonDef")]
    reason: Reason,
    #[serde(with = "RestrictionDef")]
    restriction: Restriction,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TradingState", rename_all = "snake_case")]
enum TradingStateDef {
    Active,
    ReduceOnly,
    Halted,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "HoldChange", deny_unknown_fields)]
struct HoldChangeDef {
    #[serde(with = "HoldRequestDef")]
    hold: HoldRequest,
    placed: bool,
    #[serde(with = "TradingStateDef")]
    state: TradingState,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "TurnError", deny_unknown_fields)]
struct TurnErrorDef {
    #[serde(with = "code")]
    code: Code,
    #[serde(with = "ScopeDef")]
    scope: Scope,
    #[serde(with = "CorrelationDef")]
    correlation: Correlation,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "DataFact", rename_all = "snake_case")]
enum DataFactDef {
    Accepted(#[serde(with = "MarketDataDef")] MarketData),
    Rejected(#[serde(with = "TurnErrorDef")] TurnError),
    Admitted(#[serde(with = "AdmittedDef")] Admitted),
    Refused(#[serde(with = "RejectionDef")] Rejection),
    Quality(#[serde(with = "QualityChangeDef")] QualityChange),
    Recovered(#[serde(with = "RecoveredDef")] Recovered),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Status", rename_all = "snake_case")]
pub(crate) enum StatusDef {
    WaitingForApproval,
    PendingNew,
    Working,
    PartiallyFilled,
    Filled,
    Cancelled,
    Rejected,
    NeverSent,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "OrderChange", deny_unknown_fields)]
struct OrderChangeDef {
    client_order_id: ClientOrderId,
    #[serde(with = "StatusDef")]
    status: Status,
    #[serde(with = "size")]
    filled: Size,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "PortfolioChange", deny_unknown_fields)]
struct PortfolioChangeDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    instrument: InstrumentId,
    execution_id: ExecutionId,
    client_order_id: ClientOrderId,
    side: OrderSide,
    #[serde(with = "quantity")]
    filled: Quantity,
    #[serde(with = "price")]
    price: Price,
    #[serde(with = "decimal")]
    quantity: Decimal,
    #[serde(with = "balance")]
    cash: Balance,
    #[serde(with = "balance")]
    realized: Balance,
    revision: u64,
}

// A fee and a movement are read through their constructors, which refuse a wrong sign.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutionFeeData {
    #[serde(with = "account")]
    scope: orders::Scope,
    id: FeeId,
    execution: ExecutionId,
    #[serde(with = "balance")]
    amount: Balance,
    #[serde(with = "timestamp")]
    effective_at: Timestamp,
    evidence: EvidenceId,
}

through!(
    execution_fee,
    ExecutionFee,
    ExecutionFeeData,
    |fee| ExecutionFeeData {
        scope: *fee.scope(),
        id: fee.id(),
        execution: fee.execution(),
        amount: fee.amount(),
        effective_at: fee.effective_at(),
        evidence: fee.evidence(),
    },
    |data| ExecutionFee::new(
        data.scope,
        data.id,
        data.execution,
        data.amount,
        data.effective_at,
        data.evidence
    )
    .map_err(de::Error::custom)
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "MovementKind", rename_all = "snake_case")]
enum MovementKindDef {
    Deposit,
    Withdrawal,
    Interest,
    Dividend,
    Charge,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CashMovementData {
    #[serde(with = "account")]
    scope: orders::Scope,
    id: MovementId,
    #[serde(with = "MovementKindDef")]
    kind: MovementKind,
    #[serde(with = "balance")]
    amount: Balance,
    #[serde(with = "timestamp")]
    effective_at: Timestamp,
    evidence: EvidenceId,
}

through!(
    cash_movement,
    CashMovement,
    CashMovementData,
    |movement| CashMovementData {
        scope: *movement.scope(),
        id: movement.id(),
        kind: movement.kind(),
        amount: movement.amount(),
        effective_at: movement.effective_at(),
        evidence: movement.evidence(),
    },
    |data| CashMovement::new(
        data.scope,
        data.id,
        data.kind,
        data.amount,
        data.effective_at,
        data.evidence
    )
    .map_err(de::Error::custom)
);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CashConversionData {
    #[serde(with = "account")]
    scope: orders::Scope,
    id: MovementId,
    #[serde(with = "balance")]
    sold: Balance,
    #[serde(with = "balance")]
    bought: Balance,
    #[serde(with = "timestamp")]
    effective_at: Timestamp,
    evidence: EvidenceId,
}

through!(
    cash_conversion,
    CashConversion,
    CashConversionData,
    |conversion| CashConversionData {
        scope: *conversion.scope(),
        id: conversion.id(),
        sold: conversion.sold(),
        bought: conversion.bought(),
        effective_at: conversion.effective_at(),
        evidence: conversion.evidence(),
    },
    |data| CashConversion::new(
        data.scope,
        data.id,
        data.sold,
        data.bought,
        data.effective_at,
        data.evidence
    )
    .map_err(de::Error::custom)
);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MovementTotalsData {
    #[serde(with = "currency")]
    currency: Currency,
    #[serde(with = "decimal")]
    deposits: Decimal,
    #[serde(with = "decimal")]
    withdrawals: Decimal,
    #[serde(with = "decimal")]
    interest: Decimal,
    #[serde(with = "decimal")]
    dividends: Decimal,
    #[serde(with = "decimal")]
    charges: Decimal,
    #[serde(with = "decimal")]
    conversions: Decimal,
}

through!(
    movement_totals,
    MovementTotals,
    MovementTotalsData,
    |totals| MovementTotalsData {
        currency: totals.currency(),
        deposits: totals.deposits(),
        withdrawals: totals.withdrawals(),
        interest: totals.interest(),
        dividends: totals.dividends(),
        charges: totals.charges(),
        conversions: totals.conversions(),
    },
    |data| Ok(MovementTotals::restored(
        data.currency,
        data.deposits,
        data.withdrawals,
        data.interest,
        data.dividends,
        data.charges,
        data.conversions
    ))
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "AccountingInput", rename_all = "snake_case")]
enum AccountingInputDef {
    Fee(#[serde(with = "execution_fee")] ExecutionFee),
    Movement(#[serde(with = "cash_movement")] CashMovement),
    Conversion(#[serde(with = "cash_conversion")] CashConversion),
    Confirmation(#[serde(with = "ConfirmationDef")] Confirmation),
    Classification(#[serde(with = "ClassificationDef")] Classification),
    Adoption(#[serde(with = "adoption")] Adoption),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "AdoptedLot", deny_unknown_fields)]
struct AdoptedLotDef {
    #[serde(with = "decimal")]
    quantity: Decimal,
    #[serde(with = "price")]
    cost: Price,
}

/// An adoption, written without copying its lots and read into the type that checks them.
pub(crate) mod adoption {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Lot(#[serde(with = "AdoptedLotDef")] AdoptedLot);

    struct Lots<'a>(&'a [AdoptedLot]);

    impl Serialize for Lots<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            #[derive(Serialize)]
            #[serde(transparent)]
            struct Out<'a>(#[serde(with = "AdoptedLotDef")] &'a AdoptedLot);
            serializer.collect_seq(self.0.iter().map(Out))
        }
    }

    #[derive(Serialize)]
    struct Written<'a> {
        #[serde(with = "account")]
        scope: &'a orders::Scope,
        instrument: InstrumentId,
        evidence: EvidenceId,
        #[serde(with = "optional_strategy")]
        owner: Option<StrategyTag>,
        lots: Lots<'a>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Read {
        #[serde(with = "account")]
        scope: orders::Scope,
        instrument: InstrumentId,
        evidence: EvidenceId,
        #[serde(with = "optional_strategy")]
        owner: Option<StrategyTag>,
        lots: Vec<Lot>,
    }

    pub(crate) fn serialize<S: Serializer>(value: &Adoption, serializer: S) -> Result<S::Ok, S::Error> {
        Written {
            scope: value.scope(),
            instrument: value.instrument(),
            evidence: value.evidence(),
            owner: value.owner(),
            lots: Lots(value.lots()),
        }
        .serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Adoption, D::Error> {
        let read = Read::deserialize(deserializer)?;
        let lots: Vec<AdoptedLot> = read.lots.into_iter().map(|lot| lot.0).collect();
        Adoption::new(read.scope, read.instrument, read.evidence, read.owner, &lots)
            .map_err(de::Error::custom)
    }
}

pub(crate) mod optional_strategy {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Tag(#[serde(with = "StrategyTagDef")] StrategyTag);

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<StrategyTag>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Tag).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<StrategyTag>, D::Error> {
        Ok(Option::<Tag>::deserialize(deserializer)?.map(|tag| tag.0))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Confirmation", deny_unknown_fields)]
struct ConfirmationDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    execution: ExecutionId,
    order: ClientOrderId,
    evidence: EvidenceId,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ForeignClass", rename_all = "snake_case")]
pub(crate) enum ForeignClassDef {
    Excluded,
    PreAdopted,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Classification", deny_unknown_fields)]
pub(crate) struct ClassificationDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    execution: ExecutionId,
    #[serde(with = "ForeignClassDef")]
    class: ForeignClass,
    evidence: EvidenceId,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Defect", rename_all = "snake_case")]
pub(crate) enum DefectDef {
    LeftOutMismatch,
    LeftOutTraded,
    LeftOutMismatchAndTraded,
    DuplicateRow,
    ForeignScope,
    Currency,
    DuplicateRowAndTraded,
    ForeignScopeAndTraded,
    CurrencyAndTraded,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ReportResult", rename_all = "snake_case")]
enum ReportResultDef {
    Agreed,
    Differs,
    Missing,
    Incomplete,
    Unaligned,
    Stale,
    Defective(#[serde(with = "DefectDef")] Defect),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ReportSummary", deny_unknown_fields)]
struct ReportSummaryDef {
    request_id: CommandId,
    #[serde(with = "account")]
    scope: orders::Scope,
    #[serde(with = "ReportResultDef")]
    result: ReportResult,
    #[serde(with = "optional_timestamp")]
    cutoff: Option<Timestamp>,
    revision: u64,
    differences: u32,
    excluded: u32,
    pre_adopted: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Difference", rename_all = "snake_case", deny_unknown_fields)]
enum DifferenceDef {
    LeftOutMismatch,
    LeftOutTraded,
    Position {
        instrument: InstrumentId,
        #[serde(with = "decimal")]
        book: Decimal,
        #[serde(with = "decimal")]
        venue: Decimal,
    },
    Cash {
        #[serde(with = "currency")]
        currency: Currency,
        #[serde(with = "decimal")]
        book: Decimal,
        #[serde(with = "decimal")]
        venue: Decimal,
    },
    PositionCurrency {
        instrument: InstrumentId,
        #[serde(with = "currency")]
        book: Currency,
        #[serde(with = "currency")]
        venue: Currency,
    },
    CashCurrency {
        #[serde(with = "currency")]
        book: Currency,
        #[serde(with = "currency")]
        venue: Currency,
    },
    ConflictingExecution {
        execution: ExecutionId,
    },
    Foreign {
        execution: ExecutionId,
    },
    Excluded {
        execution: ExecutionId,
    },
    PreAdopted {
        execution: ExecutionId,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ReportFinding", deny_unknown_fields)]
struct ReportFindingDef {
    request_id: CommandId,
    #[serde(with = "account")]
    scope: orders::Scope,
    #[serde(with = "DifferenceDef")]
    difference: Difference,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "AccountingId", rename_all = "snake_case")]
enum AccountingIdDef {
    Fee(FeeId),
    Movement(MovementId),
    Confirmation(ExecutionId),
    Classification(ExecutionId),
    Adoption(EvidenceId),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "AccountingRefusal", rename_all = "snake_case")]
enum AccountingRefusalDef {
    UnknownBook,
    EvidenceMissing,
    NotEffective,
    Conflict,
    Duplicate,
    NothingWaiting,
    OutsideOpening,
    UnknownInstrument,
    UnknownOwner,
    InvalidAdoption,
    PositionHeld,
    CurrencyNotHeld,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Refused", deny_unknown_fields)]
struct RefusedDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    #[serde(with = "AccountingIdDef")]
    id: AccountingId,
    evidence: EvidenceId,
    #[serde(with = "AccountingRefusalDef")]
    reason: AccountingRefusal,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "FeeStatus", rename_all = "snake_case")]
enum FeeStatusDef {
    Applied,
    Waiting,
    Overdue,
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct At(#[serde(with = "timestamp")] Timestamp);

pub(crate) mod optional_timestamp {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<Timestamp>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(At).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Timestamp>, D::Error> {
        Ok(Option::<At>::deserialize(deserializer)?.map(|at| at.0))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "FeeChange", deny_unknown_fields)]
struct FeeChangeDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    id: FeeId,
    execution: ExecutionId,
    order: Option<ClientOrderId>,
    evidence: EvidenceId,
    #[serde(with = "balance")]
    amount: Balance,
    #[serde(with = "FeeStatusDef")]
    status: FeeStatus,
    #[serde(with = "optional_timestamp")]
    deadline: Option<Timestamp>,
    #[serde(with = "decimal")]
    cash_delta: Decimal,
    #[serde(with = "decimal")]
    cash: Decimal,
    #[serde(with = "decimal")]
    applied_fees: Decimal,
    #[serde(with = "decimal")]
    waiting: Decimal,
    #[serde(with = "decimal")]
    net_income: Decimal,
    revision: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "MovementChange", deny_unknown_fields)]
struct MovementChangeDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    id: MovementId,
    #[serde(with = "MovementKindDef")]
    kind: MovementKind,
    evidence: EvidenceId,
    #[serde(with = "balance")]
    amount: Balance,
    #[serde(with = "decimal")]
    cash: Decimal,
    #[serde(with = "movement_totals")]
    totals: MovementTotals,
    #[serde(with = "decimal")]
    net_income: Decimal,
    revision: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ConversionLeg", deny_unknown_fields)]
struct ConversionLegDef {
    #[serde(with = "balance")]
    amount: Balance,
    #[serde(with = "decimal")]
    cash: Decimal,
    #[serde(with = "decimal")]
    converted: Decimal,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ConversionChange", deny_unknown_fields)]
struct ConversionChangeDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    id: MovementId,
    evidence: EvidenceId,
    #[serde(with = "ConversionLegDef")]
    sold: ConversionLeg,
    #[serde(with = "ConversionLegDef")]
    bought: ConversionLeg,
    revision: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "AdoptionChange", deny_unknown_fields)]
struct AdoptionChangeDef {
    #[serde(with = "account")]
    scope: orders::Scope,
    instrument: InstrumentId,
    evidence: EvidenceId,
    #[serde(with = "optional_strategy")]
    owner: Option<StrategyTag>,
    #[serde(with = "decimal")]
    added: Decimal,
    #[serde(with = "decimal")]
    quantity: Decimal,
    lots: usize,
    #[serde(with = "balance")]
    cost_basis: Balance,
    revision: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CommandResult", rename_all = "snake_case")]
enum CommandResultDef {
    Released,
    Refused(#[serde(with = "code")] Code),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ReconciliationResult", rename_all = "snake_case")]
enum ReconciliationResultDef {
    Agreed,
    Differs,
    Incomplete,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Query", rename_all = "snake_case", deny_unknown_fields)]
enum QueryDef {
    Command {
        #[serde(with = "account")]
        scope: orders::Scope,
        command_id: CommandId,
        client_order_id: ClientOrderId,
    },
    Report {
        #[serde(with = "account")]
        scope: orders::Scope,
        request_id: CommandId,
        #[serde(with = "timestamp")]
        since: Timestamp,
    },
}

/// A decimal as text, inside an option or an array.
#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct Exact(#[serde(with = "decimal")] Decimal);

mod optional_decimal {
    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Exact;

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Decimal>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Exact).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Decimal>, D::Error> {
        Ok(Option::<Exact>::deserialize(deserializer)?.map(|value| value.0))
    }
}

mod observed {
    use rust_decimal::Decimal;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::Exact;

    pub(super) fn serialize<S: Serializer>(
        values: &[Option<Decimal>; 2],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        values.map(|value| value.map(Exact)).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<[Option<Decimal>; 2], D::Error> {
        Ok(<[Option<Exact>; 2]>::deserialize(deserializer)?.map(|value| value.map(|value| value.0)))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Finding", deny_unknown_fields)]
struct FindingDef {
    id: u64,
    control: u32,
    version: u32,
    #[serde(with = "ScopeDef")]
    scope: Scope,
    #[serde(with = "SeverityDef")]
    severity: Severity,
    reason: Option<u16>,
    #[serde(with = "RestrictionDef")]
    restriction: Restriction,
    #[serde(with = "observed")]
    observed: [Option<Decimal>; 2],
    #[serde(with = "optional_decimal")]
    limit: Option<Decimal>,
    /// Absent in findings that are not about a pair of bars.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "comparison")]
    comparison: Option<Comparison>,
}

mod comparison {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(remote = "BarField", rename_all = "snake_case")]
    enum BarFieldDef {
        Open,
        High,
        Low,
        Close,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Data {
        sources: [u16; 2],
        #[serde(with = "BarIntervalDef")]
        bar_interval: BarInterval,
        #[serde(with = "BarFieldDef")]
        field: BarField,
        #[serde(with = "timestamp")]
        close_time: Timestamp,
        quality: [u8; 2],
        #[serde(with = "timestamp")]
        deadline: Timestamp,
    }

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Comparison>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .map(|value| Data {
                sources: value.sources.map(SourceTag::get),
                bar_interval: value.bar_interval,
                field: value.field,
                close_time: value.close_time,
                quality: value.quality.map(Defects::bits),
                deadline: value.deadline,
            })
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Comparison>, D::Error> {
        let defects = |bits| Defects::from_bits(bits).ok_or_else(|| de::Error::custom("unknown defect"));
        Option::<Data>::deserialize(deserializer)?
            .map(|data| {
                let [first, second] = data.quality;
                Ok(Comparison {
                    sources: data.sources.map(SourceTag::new),
                    bar_interval: data.bar_interval,
                    field: data.field,
                    close_time: data.close_time,
                    quality: [defects(first)?, defects(second)?],
                    deadline: data.deadline,
                })
            })
            .transpose()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "EvidenceKind", rename_all = "snake_case")]
enum EvidenceKindDef {
    Pass,
    Refusal,
    Release,
    Finding,
    Approval,
    Halt,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ApprovalStatus", rename_all = "snake_case")]
pub(crate) enum ApprovalStatusDef {
    Pending,
    Approved,
    Denied,
    Expired,
    Withdrawn,
}

mod optional_terms {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Terms {
        client_order_id: ClientOrderId,
        #[serde(with = "account")]
        account: orders::Scope,
        instrument: InstrumentId,
        side: OrderSide,
        #[serde(with = "quantity")]
        quantity: Quantity,
        #[serde(with = "price")]
        limit: Price,
        #[serde(with = "phase")]
        phase: PhaseId,
    }

    pub(super) fn serialize<S: Serializer>(
        value: &Option<ApprovalTerms>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value
            .map(|terms| Terms {
                client_order_id: terms.client_order_id,
                account: terms.account,
                instrument: terms.instrument,
                side: terms.side,
                quantity: terms.quantity,
                limit: terms.limit,
                phase: terms.phase,
            })
            .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<ApprovalTerms>, D::Error> {
        Ok(
            Option::<Terms>::deserialize(deserializer)?.map(|terms| ApprovalTerms {
                client_order_id: terms.client_order_id,
                account: terms.account,
                instrument: terms.instrument,
                side: terms.side,
                quantity: terms.quantity,
                limit: terms.limit,
                phase: terms.phase,
            }),
        )
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ApprovalFact", deny_unknown_fields)]
struct ApprovalFactDef {
    request_id: CommandId,
    #[serde(with = "ScopeDef")]
    scope: Scope,
    #[serde(with = "optional_terms")]
    order: Option<ApprovalTerms>,
    #[serde(with = "ApprovalStatusDef")]
    status: ApprovalStatus,
    epoch: u64,
    #[serde(with = "timestamp")]
    expires_at: Timestamp,
}

/// A [`DecisionCode`] as its [`DecisionCode::wire_name`].
mod decision {
    use controls_engine::DecisionCode;
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub(super) fn serialize<S: Serializer>(value: &DecisionCode, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.wire_name())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<DecisionCode, D::Error> {
        let name = String::deserialize(deserializer)?;
        DecisionCode::ALL
            .into_iter()
            .find(|code| code.wire_name() == name)
            .ok_or_else(|| de::Error::custom("unknown decision code"))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PhaseData {
    session: u64,
    occurrence: u64,
    phase: ExecutionPhase,
}

through!(
    phase,
    PhaseId,
    PhaseData,
    |id| PhaseData {
        session: id.session.get(),
        occurrence: id.occurrence,
        phase: id.phase,
    },
    |data| Ok(PhaseId {
        session: SessionId::new(data.session),
        occurrence: data.occurrence,
        phase: data.phase,
    })
);

mod optional_phase {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Phase(#[serde(with = "phase")] PhaseId);

    pub(super) fn serialize<S: Serializer>(
        value: &Option<PhaseId>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.map(Phase).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<PhaseId>, D::Error> {
        Ok(Option::<Phase>::deserialize(deserializer)?.map(|phase| phase.0))
    }
}

/// The optional reason on evidence and hold notices.
pub mod optional_reason {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{Reason, ReasonDef};

    #[derive(Serialize, Deserialize)]
    #[serde(transparent)]
    struct Cause(#[serde(with = "ReasonDef")] Reason);

    pub fn serialize<S: Serializer>(value: &Option<Reason>, serializer: S) -> Result<S::Ok, S::Error> {
        value.map(Cause).serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Reason>, D::Error> {
        Ok(Option::<Cause>::deserialize(deserializer)?.map(|cause| cause.0))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Evidence", deny_unknown_fields)]
struct EvidenceDef {
    #[serde(with = "EvidenceKindDef")]
    kind: EvidenceKind,
    control: u32,
    version: u32,
    #[serde(with = "optional_phase")]
    phase: Option<PhaseId>,
    #[serde(with = "ScopeDef")]
    scope: Scope,
    #[serde(with = "optional_reason")]
    cause: Option<Reason>,
    #[serde(with = "decision")]
    decision: DecisionCode,
    permission_epoch: u64,
    rule_version: Option<u32>,
    reference_revision: Option<u32>,
    #[serde(with = "timestamp")]
    at: Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "BreachCause", rename_all = "snake_case")]
enum BreachCauseDef {
    Mark,
    Fill,
    Fee,
    Movement,
    Adoption,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "Measure", rename_all = "snake_case")]
enum MeasureDef {
    ShortPosition,
    Position,
    ExposureQuantity,
    ExposureNotional,
    Cash,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum UnitData {
    Quantity,
    Money(#[serde(with = "currency")] Currency),
    Price(#[serde(with = "currency")] Currency),
    Count,
}

impl From<Unit> for UnitData {
    fn from(unit: Unit) -> Self {
        match unit {
            Unit::Quantity => Self::Quantity,
            Unit::Money(currency) => Self::Money(currency),
            Unit::Price(currency) => Self::Price(currency),
            Unit::Count => Self::Count,
        }
    }
}

impl From<UnitData> for Unit {
    fn from(unit: UnitData) -> Self {
        match unit {
            UnitData::Quantity => Self::Quantity,
            UnitData::Money(currency) => Self::Money(currency),
            UnitData::Price(currency) => Self::Price(currency),
            UnitData::Count => Self::Count,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReferenceData {
    #[serde(with = "price")]
    price: Price,
    revision: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BreachData {
    rule: Option<u32>,
    #[serde(with = "ScopeDef")]
    scope: Scope,
    instrument: Option<InstrumentId>,
    #[serde(with = "MeasureDef")]
    measure: Measure,
    #[serde(with = "decimal")]
    measured: Decimal,
    partial: bool,
    #[serde(with = "decimal")]
    cap: Decimal,
    unit: UnitData,
    reference: Option<ReferenceData>,
}

through!(
    breach,
    Breach,
    BreachData,
    |breach| BreachData {
        rule: breach.rule.map(|rule| rule.0),
        scope: crate::controls::scope(breach.scope),
        instrument: breach.instrument,
        measure: breach.measure,
        measured: breach.measured,
        partial: breach.partial,
        cap: breach.cap,
        unit: breach.unit.into(),
        reference: breach.reference.map(|reference| ReferenceData {
            price: reference.price,
            revision: reference.revision,
        }),
    },
    |data| Ok(Breach {
        rule: data.rule.map(RuleId),
        scope: crate::risk_scope(data.scope),
        instrument: data.instrument,
        measure: data.measure,
        measured: data.measured,
        partial: data.partial,
        cap: data.cap,
        unit: data.unit.into(),
        reference: data.reference.map(|reference| Reference {
            price: reference.price,
            revision: reference.revision,
        }),
    })
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Check", rename_all = "snake_case")]
enum CheckDef {
    InstrumentNotAllowed,
    OrderTypeNotAllowed,
    PhaseNotAllowed,
    InstrumentRule,
    PositionRule,
    CashLimit,
    OrderSize,
    PeriodSize,
    ReferenceUnavailable,
    PriceCollar,
    OrderRate,
    ExposureLimit,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MeasurementData {
    #[serde(with = "decimal")]
    measured: Decimal,
    partial: bool,
    #[serde(with = "decimal")]
    cap: Decimal,
    unit: UnitData,
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct ScopeData(#[serde(with = "ScopeDef")] Scope);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleRefusalData {
    #[serde(with = "CheckDef")]
    check: Check,
    rule: Option<u32>,
    scope: Option<ScopeData>,
    measurement: Option<MeasurementData>,
    unmarked: Option<InstrumentId>,
}

through!(
    rule_refusal,
    RuleRefusal,
    RuleRefusalData,
    |refusal| RuleRefusalData {
        check: refusal.check,
        rule: refusal.rule.map(|rule| rule.0),
        scope: refusal
            .scope
            .map(|scope| ScopeData(crate::controls::scope(scope))),
        measurement: refusal.measurement.map(|found| MeasurementData {
            measured: found.measured,
            partial: found.partial,
            cap: found.cap,
            unit: found.unit.into(),
        }),
        unmarked: refusal.unmarked,
    },
    |data| Ok(RuleRefusal {
        check: data.check,
        rule: data.rule.map(RuleId),
        scope: data.scope.map(|scope| crate::risk_scope(scope.0)),
        measurement: data.measurement.map(|found| Measurement {
            measured: found.measured,
            partial: found.partial,
            cap: found.cap,
            unit: found.unit.into(),
        }),
        unmarked: data.unmarked,
    })
);

#[derive(Serialize, Deserialize)]
#[serde(remote = "Fact", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum FactDef {
    Data(#[serde(with = "DataFactDef")] DataFact),
    Rejected(#[serde(with = "TurnErrorDef")] TurnError),
    RiskRefused {
        #[serde(with = "StrategyTagDef")]
        strategy: StrategyTag,
        client_order_id: ClientOrderId,
        #[serde(with = "rule_refusal")]
        refusal: RuleRefusal,
    },
    Breach {
        #[serde(with = "breach")]
        breach: Breach,
        #[serde(with = "BreachCauseDef")]
        cause: BreachCause,
    },
    Order(#[serde(with = "OrderChangeDef")] OrderChange),
    Portfolio(#[serde(with = "PortfolioChangeDef")] PortfolioChange),
    Fee(#[serde(with = "FeeChangeDef")] FeeChange),
    Movement(#[serde(with = "MovementChangeDef")] MovementChange),
    Conversion(#[serde(with = "ConversionChangeDef")] ConversionChange),
    Adoption(#[serde(with = "AdoptionChangeDef")] AdoptionChange),
    AccountingRefused(#[serde(with = "RefusedDef")] Refused),
    BookReport(#[serde(with = "ReportSummaryDef")] ReportSummary),
    BookDifference(#[serde(with = "ReportFindingDef")] ReportFinding),
    TimerScheduled(#[serde(with = "TimerFiredDef")] TimerFired),
    TimerCancelled(#[serde(with = "TimerFiredDef")] TimerFired),
    TimerRearmed(#[serde(with = "TimerFiredDef")] TimerFired),
    Hold(#[serde(with = "HoldChangeDef")] HoldChange),
    OperatorRefused {
        command_id: CommandId,
        #[serde(with = "PrincipalTagDef")]
        principal: PrincipalTag,
        #[serde(with = "OperatorCommandDef")]
        command: OperatorCommand,
        #[serde(with = "OperatorRefusalDef")]
        refusal: OperatorRefusal,
    },
    Command {
        command_id: CommandId,
        #[serde(with = "CommandResultDef")]
        result: CommandResult,
    },
    Reconciliation {
        request_id: CommandId,
        #[serde(with = "ReconciliationResultDef")]
        result: ReconciliationResult,
    },
    Finding(#[serde(with = "FindingDef")] Finding),
    Evidence(#[serde(with = "EvidenceDef")] Evidence),
    Approval(#[serde(with = "ApprovalFactDef")] ApprovalFact),
    ApprovalRecheckFailed {
        client_order_id: ClientOrderId,
    },
    Unplaced {
        client_order_id: ClientOrderId,
    },
    VenueQuery(#[serde(with = "QueryDef")] Query),
    ReportPending {
        request_id: CommandId,
        #[serde(with = "account")]
        scope: orders::Scope,
    },
    Sweep {
        due: u32,
    },
}

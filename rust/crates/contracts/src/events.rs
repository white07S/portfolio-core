//! The first events. Each struct is one event type's `data` at its current version: 2 for
//! `order.place`, `order.modify` and the five events a connector publishes about an order, 1 for
//! the others (`order.fee` is a sixth event a connector publishes about an order, at version 1).

use serde::{Deserialize, Serialize};

use crate::NodeData;
use ids::{
    AccountId, ClientOrderId, CommandId, EvidenceId, ExecutionId, ExecutionPhase, FeeId, InstrumentId,
    VenueId,
};

/// The sequence numbers at the moment of a session change: the last number sent and the last
/// number received on the connection, `0` while none has been. (The `session` crate numbers
/// messages from 1 on every connection.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceNumbers {
    pub last_sent: u64,
    pub last_received: u64,
}

/// What an approval decision covers: the scope the approval request named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApprovalScope {
    Node {},
    Account { venue: VenueId, account: AccountId },
    Strategy { strategy: u16 },
    Instrument { instrument: InstrumentId },
}

/// `approval.decided`: an operator, authenticated by the publisher, decided an approval request.
///
/// Whoever may publish on that publisher's subject can approve, so a reader takes this event
/// only from the publisher it trusts with approvals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDecided {
    /// The request that was decided.
    pub request_id: CommandId,
    pub approved: bool,
    pub scope: ApprovalScope,
    /// The principal's tag, as the node's settings know it.
    pub principal: u16,
    /// The decision is void from this time, nanoseconds since the Unix epoch.
    pub expires_at_ns: i64,
}

/// A scope in an operator command, written as the node's journal writes a scope: `"node"`,
/// `{"account": {"venue": …, "account": …}}`, `{"strategy": 3}` or `{"instrument": "…"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorScope {
    Node,
    Account(AccountScope),
    /// A strategy's registration number.
    Strategy(u16),
    Instrument(InstrumentId),
}

/// One account at one venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountScope {
    pub venue: VenueId,
    pub account: AccountId,
}

/// Which part of the node placed a hold. The names are the node's `Engine`; a test keeps the two
/// lists equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldSource {
    Validators,
    Data,
    Strategy,
    Risk,
    Controls,
    Execution,
    Portfolio,
    Kernel,
}

/// Why a hold was placed. The names are the node's `Reason`; a test keeps the two lists equal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum HoldReason {
    /// A node fault, named by the node's code (`invalid_input`, …). The name is checked where the
    /// command is read into the node, which knows the codes.
    Fault(String),
    Strategy,
    Startup,
    Operator,
    Shutdown,
    Kill,
    Finding {
        control: u32,
        number: Option<u16>,
    },
    Breach {
        rule: Option<u32>,
    },
    AuditLog,
    SessionLost,
    IngressGap,
}

/// What an operator asks of the node, written as the node's journal writes it:
/// `{"halt": {"scope": …}}`, `{"reconcile": {"scope": {"venue": …, "account": …}}}`. Unknown names
/// and fields are refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorCommand {
    Halt {
        scope: OperatorScope,
    },
    /// Halt `scope` and cancel its open orders.
    Kill {
        scope: OperatorScope,
    },
    Cancel {
        client_order_id: ClientOrderId,
    },
    /// Ask for a reconciliation of one account.
    Reconcile {
        scope: AccountScope,
    },
    /// Release the one hold of `source` at `scope` for `reason`.
    ReleaseHold {
        source: HoldSource,
        scope: OperatorScope,
        reason: HoldReason,
    },
}

/// `operator.command`: an operator, authenticated by the publisher, gave a command.
///
/// Whoever may publish on that publisher's subject can halt, cancel and release holds, so a
/// reader takes this event only from the publisher it trusts with commands. The node's
/// `controls.principals` still decides what `principal` may do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorCommanded {
    pub command_id: CommandId,
    /// The principal's tag, as the node's settings know it.
    pub principal: u16,
    /// The time, in milliseconds since the epoch, from which the request this command was
    /// signed in is no longer valid. The node refuses a reconcile or a release from this time; a
    /// halt, a kill and a cancel are carried out whenever they arrive. Required: version 1 of this
    /// event was amended in place, as no release carried it without.
    pub expires_at_ms: i64,
    pub command: OperatorCommand,
}

/// Whether a broker gateway is logged in to its broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    LoggedIn,
    LoggedOut,
}

/// Why a session ended. The names are those of `session::LogoutReason`; a test keeps the two
/// lists equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogoutReason {
    Shutdown,
    HeartbeatTimeout,
    LogonTimeout,
    LogoutTimeout,
    SequenceError,
    SequenceExhausted,
    StaleSendingTime,
    ProtocolError,
    Disconnected,
}

/// `gateway.login_state_changed`: a broker gateway's login state changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayLoginChanged {
    pub state: LoginState,
}

/// `session.logon`: a session with `peer` became active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLogon {
    /// The peer's CompId.
    pub peer: String,
    pub sequence: SequenceNumbers,
}

/// `session.logout`: a session ended, announced by the peer or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLogout {
    /// The peer's CompId; `null` when the session ended before Logon identified one (a logon
    /// timeout, a disconnect on a fresh acceptor).
    pub peer: Option<String>,
    pub reason: LogoutReason,
    pub sequence: SequenceNumbers,
}

/// `session.peer_dead`: `peer` was silent past its deadline and is declared dead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPeerDead {
    pub peer: String,
    pub sequence: SequenceNumbers,
}

/// `session.peer_status_changed`: the status `peer` reports about itself changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPeerStatusChanged {
    pub peer: String,
    /// The peer's own word for its status, passed on as reported.
    pub status: String,
    pub sequence: SequenceNumbers,
}

/// Which way an order trades.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderSide {
    Buy,
    Sell,
}

// Amounts are decimal text ("25.01"), never JSON numbers, so no reader rounds them through a
// float. Absent options are `null`. The `orders` crate validates text as fixed-point `money`
// values and writes it without trailing zeros; these records retain the received text.

/// `order.place`: a command to place an order. `limit_price` is `null` for a market order.
/// `venue`, `account` and `instrument` say what the order is for.
/// `session` and `occurrence` name the one session occurrence whose `phase` the order is for.
/// `deadline_ms` (Unix epoch, UTC) is when the command stops being worth sending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderPlace {
    pub command_id: CommandId,
    pub client_order_id: ClientOrderId,
    pub venue: VenueId,
    pub account: AccountId,
    pub instrument: InstrumentId,
    pub side: OrderSide,
    pub quantity: String,
    pub limit_price: Option<String>,
    pub phase: ExecutionPhase,
    pub session: u64,
    pub occurrence: u64,
    pub deadline_ms: i64,
}

/// `order.modify`: a command to change a working order. A `null` field stays as it is.
/// `phase`, `session` and `occurrence` are the order's own; a modify does not move it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderModify {
    pub command_id: CommandId,
    pub client_order_id: ClientOrderId,
    pub quantity: Option<String>,
    pub limit_price: Option<String>,
    pub phase: ExecutionPhase,
    pub session: u64,
    pub occurrence: u64,
    pub deadline_ms: i64,
}

/// `order.cancel`: a command to cancel an order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderCancel {
    pub command_id: CommandId,
    pub client_order_id: ClientOrderId,
    pub deadline_ms: i64,
}

/// `order.acknowledged`: the venue accepted the order and it is working. `venue` and `account`
/// say whose order it is; the five events a connector publishes all carry them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderAcknowledged {
    pub venue: VenueId,
    pub account: AccountId,
    pub client_order_id: ClientOrderId,
}

/// Why a venue refused an order or a command, as a fixed set. The adapter maps the venue's answer
/// onto it, using `Other` when nothing fits, and records the venue's own text in its journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectCode {
    UnknownInstrument,
    InvalidQuantity,
    InvalidPrice,
    InsufficientFunds,
    MarketClosed,
    RateLimited,
    UnknownOrder,
    /// A modify or cancel arrived after the order could no longer change.
    TooLate,
    NotPermitted,
    Other,
}

/// `order.rejected`: the venue refused the order for good.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRejected {
    pub venue: VenueId,
    pub account: AccountId,
    pub client_order_id: ClientOrderId,
    pub code: RejectCode,
}

/// `order.filled`: one execution. `quantity` and `price` are this fill's, not running totals.
/// `instrument` and `side` are the order's; `currency` is the code of the currency the execution
/// settled in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderFilled {
    pub venue: VenueId,
    pub account: AccountId,
    pub instrument: InstrumentId,
    pub side: OrderSide,
    pub currency: String,
    pub client_order_id: ClientOrderId,
    pub execution_id: ExecutionId,
    pub quantity: String,
    pub price: String,
    /// When the venue executed it, nanoseconds since the Unix epoch (UTC).
    pub executed_at_ns: i64,
}

/// `order.fee`, version 1: one charge the venue made for an execution. A connector publishes one
/// for each commission report, also for an execution it reads again after a reconnect; the
/// execution's own events carry no fee. `amount` is decimal text, zero or more, in `currency`;
/// `evidence_id` names the broker's record that shows the charge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderFee {
    pub venue: VenueId,
    pub account: AccountId,
    pub execution_id: ExecutionId,
    pub fee_id: FeeId,
    pub amount: String,
    pub currency: String,
    /// When the venue charged it, nanoseconds since the Unix epoch (UTC).
    pub charged_at_ns: i64,
    pub evidence_id: EvidenceId,
}

/// `order.cancelled`: the order is cancelled; what it filled before stays filled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderCancelled {
    pub venue: VenueId,
    pub account: AccountId,
    pub client_order_id: ClientOrderId,
}

/// `order.modified`: the order now has this total `quantity` and `limit_price`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderModified {
    pub venue: VenueId,
    pub account: AccountId,
    pub client_order_id: ClientOrderId,
    pub quantity: String,
    pub limit_price: Option<String>,
}

/// Every event this crate defines, at the version this crate writes and reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    GatewayLoginChanged(GatewayLoginChanged),
    SessionLogon(SessionLogon),
    SessionLogout(SessionLogout),
    SessionPeerDead(SessionPeerDead),
    SessionPeerStatusChanged(SessionPeerStatusChanged),
    OrderPlace(OrderPlace),
    OrderModify(OrderModify),
    OrderCancel(OrderCancel),
    OrderAcknowledged(OrderAcknowledged),
    OrderRejected(OrderRejected),
    OrderFilled(OrderFilled),
    OrderCancelled(OrderCancelled),
    OrderModified(OrderModified),
    OrderFee(OrderFee),
    ApprovalDecided(ApprovalDecided),
    OperatorCommand(OperatorCommanded),
    NodeData(NodeData),
}

pub(crate) const NODE_DATA: &str = "node.data";
pub(crate) const APPROVAL_DECIDED: &str = "approval.decided";
pub(crate) const OPERATOR_COMMAND: &str = "operator.command";
pub(crate) const GATEWAY_LOGIN_CHANGED: &str = "gateway.login_state_changed";
pub(crate) const SESSION_LOGON: &str = "session.logon";
pub(crate) const SESSION_LOGOUT: &str = "session.logout";
pub(crate) const SESSION_PEER_DEAD: &str = "session.peer_dead";
pub(crate) const SESSION_PEER_STATUS_CHANGED: &str = "session.peer_status_changed";
pub(crate) const ORDER_PLACE: &str = "order.place";
pub(crate) const ORDER_MODIFY: &str = "order.modify";
pub(crate) const ORDER_CANCEL: &str = "order.cancel";
pub(crate) const ORDER_ACKNOWLEDGED: &str = "order.acknowledged";
pub(crate) const ORDER_REJECTED: &str = "order.rejected";
pub(crate) const ORDER_FILLED: &str = "order.filled";
pub(crate) const ORDER_CANCELLED: &str = "order.cancelled";
pub(crate) const ORDER_MODIFIED: &str = "order.modified";
pub(crate) const ORDER_FEE: &str = "order.fee";

impl Event {
    /// The wire `type`.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::GatewayLoginChanged(_) => GATEWAY_LOGIN_CHANGED,
            Self::SessionLogon(_) => SESSION_LOGON,
            Self::SessionLogout(_) => SESSION_LOGOUT,
            Self::SessionPeerDead(_) => SESSION_PEER_DEAD,
            Self::SessionPeerStatusChanged(_) => SESSION_PEER_STATUS_CHANGED,
            Self::OrderPlace(_) => ORDER_PLACE,
            Self::OrderModify(_) => ORDER_MODIFY,
            Self::OrderCancel(_) => ORDER_CANCEL,
            Self::OrderAcknowledged(_) => ORDER_ACKNOWLEDGED,
            Self::OrderRejected(_) => ORDER_REJECTED,
            Self::OrderFilled(_) => ORDER_FILLED,
            Self::OrderCancelled(_) => ORDER_CANCELLED,
            Self::OrderModified(_) => ORDER_MODIFIED,
            Self::OrderFee(_) => ORDER_FEE,
            Self::ApprovalDecided(_) => APPROVAL_DECIDED,
            Self::OperatorCommand(_) => OPERATOR_COMMAND,
            Self::NodeData(_) => NODE_DATA,
        }
    }

    /// The version of this event's `data` that this crate writes.
    #[must_use]
    pub fn version(&self) -> u32 {
        match self {
            Self::OrderPlace(_)
            | Self::OrderModify(_)
            | Self::OrderAcknowledged(_)
            | Self::OrderRejected(_)
            | Self::OrderFilled(_)
            | Self::OrderCancelled(_)
            | Self::OrderModified(_) => 2,
            Self::GatewayLoginChanged(_)
            | Self::SessionLogon(_)
            | Self::SessionLogout(_)
            | Self::SessionPeerDead(_)
            | Self::SessionPeerStatusChanged(_)
            | Self::OrderCancel(_)
            | Self::OrderFee(_)
            | Self::ApprovalDecided(_)
            | Self::OperatorCommand(_)
            | Self::NodeData(_) => 1,
        }
    }
}

/// An event's `data` as it is written: the fields of the event's own struct, in order.
impl Serialize for Event {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::GatewayLoginChanged(e) => e.serialize(serializer),
            Self::SessionLogon(e) => e.serialize(serializer),
            Self::SessionLogout(e) => e.serialize(serializer),
            Self::SessionPeerDead(e) => e.serialize(serializer),
            Self::SessionPeerStatusChanged(e) => e.serialize(serializer),
            Self::OrderPlace(e) => e.serialize(serializer),
            Self::OrderModify(e) => e.serialize(serializer),
            Self::OrderCancel(e) => e.serialize(serializer),
            Self::OrderAcknowledged(e) => e.serialize(serializer),
            Self::OrderRejected(e) => e.serialize(serializer),
            Self::OrderFilled(e) => e.serialize(serializer),
            Self::OrderCancelled(e) => e.serialize(serializer),
            Self::OrderModified(e) => e.serialize(serializer),
            Self::OrderFee(e) => e.serialize(serializer),
            Self::ApprovalDecided(e) => e.serialize(serializer),
            Self::OperatorCommand(e) => e.serialize(serializer),
            Self::NodeData(e) => e.serialize(serializer),
        }
    }
}

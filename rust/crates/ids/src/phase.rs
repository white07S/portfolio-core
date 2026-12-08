//! Which session occurrence and execution phase an order belongs to.

/// The caller's name for a session stream, such as a venue's regular or evening trading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

impl SessionId {
    #[must_use]
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// How an order may execute. The set is closed and nothing has a default phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionPhase {
    /// Continuous trading.
    Continuous,
    /// The closing auction only.
    ClosingAuction,
}

/// One phase of one occurrence of a session stream, such as one day's closing auction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhaseId {
    pub session: SessionId,
    /// The caller's number for the occurrence, such as a trading date. Within a session stream a
    /// later occurrence has a higher number.
    pub occurrence: u64,
    pub phase: ExecutionPhase,
}

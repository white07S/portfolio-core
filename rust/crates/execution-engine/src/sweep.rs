//! The values of a kill's sweep; the partition's side is in `state`.

/// The sweep's mark on an order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KillMark {
    /// No kill covered the order while it was open.
    #[default]
    None,
    /// Killed, with its cancel still to be requested.
    Due,
    /// Killed and visited. That says nothing about what the venue did.
    Requested,
}

/// Where the sweep stands, over every kill so far. Neither number being zero says a cancel
/// succeeded by itself: only `unresolved` being zero says no killed order may still be open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepProgress {
    /// Killed orders whose cancel is still to be requested.
    pub due: u32,
    /// Killed orders that may still be open, those in `due` included.
    pub unresolved: u32,
}

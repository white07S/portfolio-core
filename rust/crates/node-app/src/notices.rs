//! The position is a wake-up only. The journal owns the pending notice queue.

use journal::{Destination, RecordSeq};
use tokio::sync::watch;

pub(crate) const NOTICES: Destination = Destination(2);

pub(crate) type Commits = watch::Receiver<RecordSeq>;

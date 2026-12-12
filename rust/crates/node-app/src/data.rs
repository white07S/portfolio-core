//! Local sources keep their own bounded queues. The merge never reads ahead.

use closes_file::ClosesSource;
use connector_client::{DataClient, LivenessClient};

#[cfg_attr(test, expect(dead_code, reason = "tests substitute scripted sources"))]
pub(crate) struct Inputs {
    pub(crate) bars: DataClient,
    pub(crate) closes: Option<ClosesSource>,
    pub(crate) session: LivenessClient,
}

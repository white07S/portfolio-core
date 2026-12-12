//! The node's liveness link to a connector: one `session` over a Unix socket, told to the node
//! as `SessionStatus` facts.
//!
//! The session carries no application messages. It is up while the session is active, and down
//! after it ends or while the connector cannot be reached. It is also down for good once the
//! client's own task has ended, whatever ended it.

use std::convert::Infallible;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use ids::VenueId;
use market_data::SourceTag;
use node::{Input, VenueFact};
use node_runtime::{Arrivals, External};
use session::{CompId, Config, Delivered, Heartbeat, Phase, Role, Timeouts};
use session_uds::{
    AppCodec, AppDecodeError, AppMsgType, Endpoint, Report, Reports, TransportConfig, initiate,
};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::settings::SessionSettings;

/// Why the liveness client could not start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LivenessStartError {
    #[error("session.endpoint must name a socket")]
    BadEndpoint,
    #[error("session.venue is not a venue id")]
    BadVenue,
    #[error("session.heartbeat must be whole seconds from 1000 to 3600000 milliseconds")]
    BadHeartbeat,
    #[error("session.timeout must be from 1000 to 300000 milliseconds")]
    BadTimeout,
    #[error("session.node_id and session.connector_id must be two different session ids")]
    BadId,
    #[error("the connector's Unix uid must be less than u32::MAX")]
    BadPeerUid,
    #[error("the client must be started inside a Tokio runtime")]
    NoRuntime,
}

/// An [`Arrivals`] source of [`VenueFact::SessionStatus`]: whether the session with the
/// connector is up.
///
/// A fact is told when that changes, and once at the start when the first attempt settles it. A
/// loss is never skipped: if the session was lost and restored between two polls, both facts are
/// told. Only the latest of several such losses is, so nothing queues up. If the client's task
/// ends (a panic, or its runtime shutting down) the link is told as down, once, and stays so
/// until you start another client. Dropping the client closes the connection without a Logout.
#[derive(Debug)]
pub struct LivenessClient {
    venue: VenueId,
    source: SourceTag,
    link: watch::Receiver<Link>,
    changed: mpsc::Receiver<()>,
    told: Told,
    // Dropping the sender would ask the transport to stop.
    _stop: watch::Sender<bool>,
    session: JoinSet<()>,
}

impl LivenessClient {
    /// Checks the settings and starts the session, which reconnects until the client is
    /// dropped. The connector must run as this process's effective user, but need not be there yet.
    pub fn start(settings: &SessionSettings) -> Result<Self, LivenessStartError> {
        Self::start_with_transport(settings, TransportConfig::default())
    }

    /// Like [`Self::start`], but requires the connector to run as `peer_uid` on every connection.
    /// The transport checks the kernel's peer credentials before Logon. The reserved value
    /// `u32::MAX` returns [`LivenessStartError::BadPeerUid`].
    pub fn start_with_peer_uid(
        settings: &SessionSettings,
        peer_uid: u32,
    ) -> Result<Self, LivenessStartError> {
        let transport = TransportConfig::default()
            .with_peer_uid(peer_uid)
            .map_err(|_| LivenessStartError::BadPeerUid)?;
        Self::start_with_transport(settings, transport)
    }

    fn start_with_transport(
        settings: &SessionSettings,
        transport: TransportConfig,
    ) -> Result<Self, LivenessStartError> {
        let runtime = Handle::try_current().map_err(|_| LivenessStartError::NoRuntime)?;
        if settings.endpoint.is_empty() {
            return Err(LivenessStartError::BadEndpoint);
        }
        let venue = VenueId::new(&settings.venue).map_err(|_| LivenessStartError::BadVenue)?;
        let heartbeat = Heartbeat::new(Duration::from_millis(settings.heartbeat))
            .map_err(|_| LivenessStartError::BadHeartbeat)?;
        let timeouts = Timeouts::default()
            .with_logon(Duration::from_millis(settings.timeout))
            .map_err(|_| LivenessStartError::BadTimeout)?;
        let id = |raw: &str| CompId::new(raw).map_err(|_| LivenessStartError::BadId);
        let role = Role::Initiator {
            target: id(&settings.connector_id)?,
            heartbeat,
        };
        let endpoint = Endpoint {
            socket: settings.endpoint.clone().into(),
            session: Config::new(id(&settings.node_id)?, role, timeouts)
                .map_err(|_| LivenessStartError::BadId)?,
            transport,
            codec: NoMessages,
        };

        let source = SourceTag::new(settings.source);
        Ok(Self::over(venue, source, &runtime, |observe, stopped| {
            let reports: Reports<Infallible> = Arc::new(move |report| {
                if let Some(up) = seen(&report) {
                    observe(up);
                }
            });
            let (_, outgoing) = watch::channel(None);
            async move {
                // It returns only when stopped, or when it can never connect again.
                let _ = initiate(endpoint, outgoing, reports, stopped).await;
            }
        }))
    }

    /// The client over the task that `session` makes. The task tells the link's state through
    /// what it is given; once it has ended, or has dropped that, the link is down.
    fn over<F>(
        venue: VenueId,
        source: SourceTag,
        runtime: &Handle,
        session: impl FnOnce(Observe, watch::Receiver<bool>) -> F,
    ) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (link, linked) = watch::channel(Link::default());
        // One waiting wake-up is enough: the state is read whole.
        let (wake, changed) = mpsc::channel(1);
        let observe: Observe = Arc::new(move |up: bool| {
            if link.send_if_modified(|link| link.observe(up)) {
                let _ = wake.try_send(());
            }
        });
        let (stop, stopped) = watch::channel(false);
        let mut task = JoinSet::new();
        task.spawn_on(session(observe, stopped), runtime);
        Self {
            venue,
            source,
            link: linked,
            changed,
            told: Told::default(),
            _stop: stop,
            session: task,
        }
    }
}

/// Takes what the session task sees of the link.
type Observe = Arc<dyn Fn(bool) + Send + Sync>;

impl Arrivals for LivenessClient {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        loop {
            // Nothing can say the link is up once the task has ended or the channel is closed.
            let gone = self.session.poll_join_next(context).is_ready() || self.changed.is_closed();
            let mut link = *self.link.borrow();
            if gone {
                link.up = Some(false);
            }
            if let Some(connected) = self.told.next(link) {
                let fact = VenueFact::SessionStatus {
                    venue: self.venue,
                    connected,
                };
                // A venue fact is always an external input.
                if let Some(external) = External::new(self.source, None, Input::Venue(fact)) {
                    return Poll::Ready(external);
                }
            }
            match self.changed.poll_recv(context) {
                Poll::Ready(Some(())) => {}
                // It closed just now: look again.
                Poll::Ready(None) if !gone => {}
                Poll::Ready(None) | Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// A loss of the link is itself the fact; nothing else is delivered on it.
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

/// What a transport report says about the link, if anything.
fn seen(report: &Report<Infallible>) -> Option<bool> {
    match report {
        Report::Session {
            event: Delivered::StateChanged { to, .. },
            ..
        } => match to {
            Phase::Active => Some(true),
            Phase::LogoutSent { .. } | Phase::Closed => Some(false),
            // An attempt under way says nothing yet.
            Phase::Connected | Phase::LogonSent => None,
        },
        Report::ConnectFailed { .. } => Some(false),
        Report::Session { .. }
        | Report::NotSent { .. }
        | Report::StreamFailed { .. }
        | Report::Forced { .. }
        | Report::TaskFailed { .. }
        | Report::Refused { .. }
        | Report::AcceptFailed { .. }
        | Report::Reconnecting { .. } => None,
    }
}

/// The link as the transport last saw it.
#[derive(Debug, Clone, Copy, Default)]
struct Link {
    /// `None` until the first attempt settles it.
    up: Option<bool>,
    /// How often an established session was lost.
    losses: u64,
}

impl Link {
    /// Takes one observation; whether it changed anything.
    fn observe(&mut self, up: bool) -> bool {
        if self.up == Some(up) {
            return false;
        }
        if self.up == Some(true) {
            self.losses = self.losses.saturating_add(1);
        }
        self.up = Some(up);
        true
    }
}

/// What the node has been told of the link.
#[derive(Debug, Default)]
struct Told {
    up: Option<bool>,
    losses: u64,
}

impl Told {
    /// The next fact to tell, if the node is behind.
    fn next(&mut self, link: Link) -> Option<bool> {
        let up = link.up?;
        let lost = self.losses != link.losses;
        self.losses = link.losses;
        let next = if lost && self.up == Some(true) { false } else { up };
        if self.up == Some(next) {
            return None;
        }
        self.up = Some(next);
        Some(next)
    }
}

/// The codec of a session that carries no application messages.
pub(crate) struct NoMessages;

impl AppCodec for NoMessages {
    type Msg = Infallible;

    fn msg_type(&self, message: &Infallible) -> AppMsgType {
        match *message {}
    }

    fn encode(&self, message: &Infallible) -> String {
        match *message {}
    }

    fn decode(&self, _: &AppMsgType, _: &str) -> Result<Infallible, AppDecodeError> {
        Err(AppDecodeError::InvalidPayload)
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, poll_fn};
    use std::task::Poll;

    use ids::VenueId;
    use market_data::SourceTag;
    use node::{Input, VenueFact};
    use node_runtime::Arrivals as _;
    use tokio::runtime::Handle;
    use tokio::sync::oneshot;

    use super::{Link, LivenessClient, Observe, Told};

    fn client<F>(session: impl FnOnce(Observe) -> F) -> LivenessClient
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let venue = VenueId::new("V1").unwrap();
        LivenessClient::over(venue, SourceTag::new(4), &Handle::current(), |observe, _| {
            session(observe)
        })
    }

    async fn next(client: &mut LivenessClient) -> bool {
        let external = poll_fn(|context| client.poll_input(context)).await;
        let Input::Venue(VenueFact::SessionStatus { connected, .. }) = external.input() else {
            panic!("not a session status: {external:?}");
        };
        *connected
    }

    async fn nothing_more(client: &mut LivenessClient) {
        for _ in 0..3 {
            tokio::task::yield_now().await;
            poll_fn(|context| {
                assert!(client.poll_input(context).is_pending());
                Poll::Ready(())
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_task_that_panics_after_up_is_told_as_down_once() {
        let (fail, failed) = oneshot::channel::<()>();
        let mut client = client(|observe| async move {
            observe(true);
            failed.await.unwrap();
            panic!("made up");
        });
        assert!(next(&mut client).await);
        fail.send(()).unwrap();
        assert!(!next(&mut client).await);
        nothing_more(&mut client).await;
    }

    #[tokio::test]
    async fn a_producer_closed_for_good_is_told_as_down_once() {
        let (close, closed) = oneshot::channel::<()>();
        let mut client = client(|observe| async move {
            observe(true);
            closed.await.unwrap();
            drop(observe);
            pending::<()>().await;
        });
        assert!(next(&mut client).await);
        close.send(()).unwrap();
        assert!(!next(&mut client).await);
        nothing_more(&mut client).await;
    }

    fn drain(told: &mut Told, link: Link) -> Vec<bool> {
        std::iter::from_fn(|| told.next(link)).collect()
    }

    #[test]
    fn a_change_is_told_once() {
        let (mut link, mut told) = (Link::default(), Told::default());
        assert_eq!(drain(&mut told, link), [] as [bool; 0]);
        for (up, expected) in [(false, false), (true, true), (false, false), (true, true)] {
            assert!(link.observe(up));
            assert!(!link.observe(up));
            assert_eq!(drain(&mut told, link), [expected]);
        }
    }

    #[test]
    fn a_loss_between_two_reads_is_not_skipped() {
        let (mut link, mut told) = (Link::default(), Told::default());
        link.observe(true);
        assert_eq!(drain(&mut told, link), [true]);
        for up in [false, true, false, true] {
            link.observe(up);
        }
        assert_eq!(drain(&mut told, link), [false, true]);
    }

    #[test]
    fn a_session_that_came_and_went_unread_leaves_the_node_where_it_is() {
        let (mut link, mut told) = (Link::default(), Told::default());
        link.observe(true);
        link.observe(false);
        assert_eq!(drain(&mut told, link), [false]);
        link.observe(true);
        link.observe(false);
        assert_eq!(drain(&mut told, link), [] as [bool; 0]);
    }
}

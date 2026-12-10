//! The node's liveness link to a connector: one `session` over a Unix socket, told to the node
//! as `SessionStatus` facts.
//!
//! The session carries no application messages. It is up while the session is active, and down
//! after it ends or while the connector cannot be reached.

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
    #[error("the client must be started inside a Tokio runtime")]
    NoRuntime,
}

/// An [`Arrivals`] source of [`VenueFact::SessionStatus`]: whether the session with the
/// connector is up.
///
/// A fact is told when that changes, and once at the start when the first attempt settles it. A
/// loss is never skipped: if the session was lost and restored between two polls, both facts are
/// told. Only the latest of several such losses is, so nothing queues up. Dropping the client
/// closes the connection without a Logout.
#[derive(Debug)]
pub struct LivenessClient {
    venue: VenueId,
    source: SourceTag,
    link: watch::Receiver<Link>,
    changed: mpsc::Receiver<()>,
    told: Told,
    // Dropping the sender would ask the transport to stop.
    _stop: watch::Sender<bool>,
    _session: JoinSet<()>,
}

impl LivenessClient {
    /// Checks the settings and starts the session, which reconnects until the client is
    /// dropped. The connector need not be there yet.
    pub fn start(settings: &SessionSettings) -> Result<Self, LivenessStartError> {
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
            transport: TransportConfig::default(),
            codec: NoMessages,
        };

        let (link, linked) = watch::channel(Link::default());
        // One waiting wake-up is enough: the state is read whole.
        let (wake, changed) = mpsc::channel(1);
        let observe = Arc::new(move |up: bool| {
            if link.send_if_modified(|link| link.observe(up)) {
                let _ = wake.try_send(());
            }
        });
        let reports: Reports<Infallible> = {
            let observe = Arc::clone(&observe);
            Arc::new(move |report| {
                if let Some(up) = seen(&report) {
                    observe(up);
                }
            })
        };
        let (_, outgoing) = watch::channel(None);
        let (stop, stopped) = watch::channel(false);
        let mut session = JoinSet::new();
        session.spawn_on(
            async move {
                // It returns only when stopped, or when it can never connect again.
                let _ = initiate(endpoint, outgoing, reports, stopped).await;
                observe(false);
            },
            &runtime,
        );
        Ok(Self {
            venue,
            source: SourceTag::new(settings.source),
            link: linked,
            changed,
            told: Told::default(),
            _stop: stop,
            _session: session,
        })
    }
}

impl Arrivals for LivenessClient {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        loop {
            let link = *self.link.borrow();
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
struct NoMessages;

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
    use super::{Link, Told};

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

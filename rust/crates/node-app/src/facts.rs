//! What the full profile admits from its broker: one translation by publisher tag, and the
//! order in which the publishers' gaps reach the runner.

use std::collections::VecDeque;
use std::task::{Context, Poll};

use contracts::{Envelope, Source};
use facts_nats::{Broker, ConnectError, FactsInbound, NatsBroker};
use inbox::{Delivery, PoisonReason, ReceiptRef};
use instruments::InstrumentSet;
use money::Currency;
use node::{Input, SourceTag};
use node_runtime::{Acknowledgement, Inbound};
use orders::Scope;
use tokio::sync::watch;
use tokio::time::timeout;

use crate::config::check_file;
use crate::{ConfigError, Error, relay};

/// Connect the broker that carries the publishers' deliveries, with its durable consumer. The
/// errors name the setting at fault and carry neither an address nor a secret.
pub(crate) async fn connect(settings: &facts_nats::Settings) -> Result<NatsBroker, Error> {
    reach(
        settings.secret_file.as_deref(),
        "facts.secret_file",
        "facts.urls",
        NatsBroker::connect(settings),
    )
    .await
}

/// One connection to the message broker, within its time. `secret` and `urls` name the settings
/// `connecting` reads them from.
pub(crate) async fn reach<T>(
    secret_file: Option<&str>,
    secret: &'static str,
    urls: &'static str,
    connecting: impl Future<Output = Result<T, ConnectError>>,
) -> Result<T, Error> {
    // The secret is held to the rules of every other secret. The connection reads it.
    if let Some(path) = secret_file {
        check_file(path, secret)?;
    }
    let connected = timeout(relay::CONNECT, connecting)
        .await
        .map_err(|_| Error::Connection(urls))?;
    connected.map_err(|error| match error {
        ConnectError::Config(facts_nats::ConfigError::BadSecret) => ConfigError::Secret(secret).into(),
        ConnectError::Config(_) => ConfigError::Invalid(urls).into(),
        ConnectError::Connect(_) => Error::Connection(urls),
        // Only the consumer of `facts` opens these two.
        ConnectError::Stream(_) => Error::Connection("facts.stream"),
        ConnectError::Consumer(_) => Error::Connection("facts.consumer"),
    })
}

/// The publishers' tags and what the connector may speak for.
pub(crate) struct Admitted {
    pub(crate) connector: SourceTag,
    pub(crate) approvals: SourceTag,
    pub(crate) operators: SourceTag,
    pub(crate) scopes: Vec<Scope>,
    pub(crate) instruments: InstrumentSet,
    pub(crate) cash: Vec<Currency>,
}

impl Admitted {
    pub(crate) fn translate(&self, from: SourceTag, envelope: &Envelope) -> Result<Input, PoisonReason> {
        if from == self.connector {
            connector_client::order_event_input(
                self.connector,
                &self.scopes,
                from,
                envelope,
                &self.instruments,
                &self.cash,
            )
        } else if from == self.approvals {
            approval_http::approval_input(self.approvals, from, envelope)
        } else if from == self.operators {
            operator_http::operator_input(self.operators, from, envelope)
        } else {
            // Not reached through the inbound, which has these three publishers and refuses any
            // other itself, as undecodable.
            Err(PoisonReason::UnknownType)
        }
    }
}

pub(crate) type Translate = Box<dyn FnMut(SourceTag, &Envelope) -> Result<Input, PoisonReason> + Send>;

/// The runner holds one gap at a time and drops another that arrives meanwhile, while one lost
/// link is a gap of every publisher. Offer the next only once a gap has been journalled, so
/// that each gets its turn.
#[derive(Default)]
struct Gaps {
    waiting: VecDeque<SourceTag>,
    /// The front one has been given to the runner.
    offered: bool,
}

impl Gaps {
    fn lost(&mut self, source: SourceTag) {
        // One that was offered may already be in its turn: a loss after it is another gap.
        if !self
            .waiting
            .iter()
            .skip(usize::from(self.offered))
            .any(|&waiting| waiting == source)
        {
            self.waiting.push_back(source);
        }
    }

    /// A gap turn was committed. If it was another source's, the runner had no room for the one
    /// offered, which is offered again.
    fn journalled(&mut self, source: SourceTag) {
        if std::mem::take(&mut self.offered) && self.waiting.front() == Some(&source) {
            self.waiting.pop_front();
        }
    }

    fn offer(&mut self) -> Option<SourceTag> {
        if self.offered {
            return None;
        }
        let source = *self.waiting.front()?;
        self.offered = true;
        Some(source)
    }
}

/// [`FactsInbound`] with its gaps in turn.
pub(crate) struct Facts<B: Broker> {
    inbound: FactsInbound<B, Translate>,
    gaps: Gaps,
    /// The source of the last committed gap turn.
    journalled: watch::Receiver<Option<SourceTag>>,
    /// Every outcome the bridge acknowledged with, which the broker is not told.
    #[cfg(test)]
    pub(crate) acknowledged: Vec<Acknowledgement>,
}

impl<B: Broker> Facts<B> {
    pub(crate) fn new(
        inbound: FactsInbound<B, Translate>,
        journalled: watch::Receiver<Option<SourceTag>>,
    ) -> Self {
        Self {
            inbound,
            gaps: Gaps::default(),
            journalled,
            #[cfg(test)]
            acknowledged: Vec::new(),
        }
    }
}

impl<B: Broker> Inbound for Facts<B> {
    type Message = <FactsInbound<B, Translate> as Inbound>::Message;
    type Error = B::Error;

    fn poll_message(&mut self, context: &mut Context<'_>) -> Poll<Self::Message> {
        self.inbound.poll_message(context)
    }

    fn poll_gap(&mut self, context: &mut Context<'_>) -> Poll<SourceTag> {
        // Every commit is followed by another poll, so nothing has to wake for one.
        if self.journalled.has_changed().unwrap_or(false)
            && let Some(source) = *self.journalled.borrow_and_update()
        {
            self.gaps.journalled(source);
        }
        while let Poll::Ready(source) = self.inbound.poll_gap(context) {
            self.gaps.lost(source);
        }
        self.gaps.offer().map_or(Poll::Pending, Poll::Ready)
    }

    fn source_ended(&self) -> bool {
        self.inbound.source_ended()
    }

    fn delivery<'a>(&self, message: &'a Self::Message) -> Delivery<'a> {
        self.inbound.delivery(message)
    }

    fn reference(&self, message: &Self::Message) -> ReceiptRef {
        self.inbound.reference(message)
    }

    fn failed_deliveries(&self, message: &Self::Message) -> u32 {
        self.inbound.failed_deliveries(message)
    }

    fn source(&self, source: &Source) -> SourceTag {
        Inbound::source(&self.inbound, source)
    }

    fn decode(&mut self, delivery: Delivery<'_>) -> Result<Input, PoisonReason> {
        self.inbound.decode(delivery)
    }

    async fn acknowledge(
        &mut self,
        message: Self::Message,
        outcome: Acknowledgement,
    ) -> Result<(), B::Error> {
        #[cfg(test)]
        self.acknowledged.push(outcome);
        self.inbound.acknowledge(message, outcome).await
    }
}

#[cfg(test)]
mod tests {
    use node::SourceTag;

    use super::Gaps;

    #[test]
    fn each_gap_is_offered_until_it_is_journalled() {
        let [a, b, local] = [1, 2, 3].map(SourceTag::new);
        let mut gaps = Gaps::default();
        gaps.lost(a);
        gaps.lost(b);
        gaps.lost(a);
        assert_eq!(gaps.offer(), Some(a));
        assert_eq!(gaps.offer(), None);
        // Another source's gap held the runner's slot.
        gaps.journalled(local);
        assert_eq!(gaps.offer(), Some(a));
        // Lost again while the first may be in its turn.
        gaps.lost(a);
        gaps.journalled(a);
        assert_eq!(gaps.offer(), Some(b));
        gaps.journalled(b);
        assert_eq!(gaps.offer(), Some(a));
        gaps.journalled(a);
        assert_eq!(gaps.offer(), None);
    }
}

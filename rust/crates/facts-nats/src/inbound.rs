//! The bridge's transport port over a broker's deliveries.

use std::collections::VecDeque;
use std::future::Future;
use std::task::{Context, Poll};

use contracts::{Envelope, EventId, Source};
use inbox::{Delivery, PoisonReason, ReceiptRef};
use node::{Input, SourceTag};
use node_runtime::{Acknowledgement, Inbound};

use crate::settings::{Binding, ConfigError, Settings, within};

/// The source of a delivery on a subject that no configured publisher has.
pub const UNKNOWN_PUBLISHER: &str = "unknown-publisher";

/// One delivery as the broker gives it.
#[derive(Debug)]
pub struct Received<H> {
    /// The subject it was published on, which the broker's permissions bind to its publisher.
    pub subject: String,
    pub payload: Vec<u8>,
    /// Its position in the stream, the same for every redelivery.
    pub sequence: u64,
    /// When the broker stored it, nanoseconds since the Unix epoch.
    pub published_ns: u64,
    /// How many times it has been delivered, this time included.
    pub delivered: u64,
    /// What acknowledges it.
    pub handle: H,
}

/// The broker [`FactsInbound`] reads: [`crate::NatsBroker`], or your own. It delivers one
/// message at a time in stream order and again whatever is not acknowledged.
pub trait Broker {
    type Handle;
    type Error;

    /// The next delivery. Return [`Poll::Pending`] when there is none, after arranging for the
    /// waker to be woken.
    fn poll_delivery(&mut self, context: &mut Context<'_>) -> Poll<Received<Self::Handle>>;

    /// Ready once for each time the link dropped, so that deliveries may be missing. If your
    /// broker can stop reading for good, that is one more such time.
    fn poll_lost(&mut self, context: &mut Context<'_>) -> Poll<()>;

    /// Whether it has stopped reading for good, as against an interruption it gets over by
    /// itself. `true` from the [`Broker::poll_lost`] that tells of it. The node then places no
    /// order until it has been started again with a new broker.
    fn has_ended(&self) -> bool;

    /// Acknowledge, and return once the broker has confirmed it.
    fn acknowledge(&mut self, handle: Self::Handle) -> impl Future<Output = Result<(), Self::Error>>;
}

/// A delivery bound to its publisher, as the bridge holds it.
#[derive(Debug)]
pub struct Fact<H> {
    source: Source,
    id: EventId,
    payload: Vec<u8>,
    reference: ReceiptRef,
    failed: u32,
    handle: H,
}

/// [`Inbound`] over a [`Broker`].
///
/// `translate` turns a publisher's envelope into a node input. It is yours: a fill or an order
/// change names only its client order id, and the account, instrument and amounts' rules that a
/// [`node::VenueFact`] needs are your program's. It is asked only for an envelope whose
/// `source` is its publisher's name, and what it refuses is parked.
pub struct FactsInbound<B, T> {
    broker: B,
    translate: T,
    publishers: Vec<Binding>,
    unknown: Source,
    unknown_tag: SourceTag,
    /// Publishers whose gap is still to be reported.
    gaps: VecDeque<SourceTag>,
}

impl<B, T> FactsInbound<B, T>
where
    B: Broker,
    T: FnMut(SourceTag, &Envelope) -> Result<Input, PoisonReason>,
{
    pub fn new(settings: &Settings, broker: B, translate: T) -> Result<Self, ConfigError> {
        let publishers = settings.bindings()?;
        Ok(Self {
            broker,
            translate,
            gaps: VecDeque::with_capacity(publishers.len()),
            publishers,
            unknown: Source::new(UNKNOWN_PUBLISHER).map_err(|_| ConfigError::BadPublisher)?,
            unknown_tag: SourceTag::new(settings.unknown_source_tag),
        })
    }

    pub fn broker_mut(&mut self) -> &mut B {
        &mut self.broker
    }

    /// Bind a delivery to its publisher by its subject alone.
    ///
    /// Its delivery id is its envelope's id, so that an event published twice is one delivery.
    /// Bytes that are not an envelope of that publisher have only the broker's own identity.
    fn bind(&self, received: Received<B::Handle>) -> Option<Fact<B::Handle>> {
        let source = self
            .publishers
            .iter()
            .find(|publisher| within(&received.subject, &publisher.subject))
            .map_or(&self.unknown, |publisher| &publisher.source)
            .clone();
        let Received {
            payload,
            sequence,
            published_ns,
            delivered,
            handle,
            ..
        } = received;
        // The time tells a message from one at the same position of a stream made again.
        let broker_id = EventId::new(format!("stream:{sequence}:{published_ns}")).ok()?;
        let id = match Envelope::decode(&payload) {
            Ok(envelope) if envelope.source == source && source != self.unknown => envelope.id,
            _ => broker_id,
        };
        let mut reference = [0; 16];
        for (to, from) in reference.iter_mut().zip(
            sequence
                .to_be_bytes()
                .into_iter()
                .chain(published_ns.to_be_bytes()),
        ) {
            *to = from;
        }
        Some(Fact {
            source,
            id,
            payload,
            reference: ReceiptRef(reference),
            failed: u32::try_from(delivered.saturating_sub(1)).unwrap_or(u32::MAX),
            handle,
        })
    }
}

impl<B, T> Inbound for FactsInbound<B, T>
where
    B: Broker,
    T: FnMut(SourceTag, &Envelope) -> Result<Input, PoisonReason>,
{
    type Message = Fact<B::Handle>;
    type Error = B::Error;

    fn poll_message(&mut self, context: &mut Context<'_>) -> Poll<Self::Message> {
        while let Poll::Ready(received) = self.broker.poll_delivery(context) {
            // `None` only if two numbers did not make an id, which they always do.
            if let Some(fact) = self.bind(received) {
                return Poll::Ready(fact);
            }
        }
        Poll::Pending
    }

    fn poll_gap(&mut self, context: &mut Context<'_>) -> Poll<SourceTag> {
        if self.broker.poll_lost(context).is_ready() {
            // One broker carries every publisher, so each of them may have lost something.
            self.gaps.clear();
            self.gaps.extend(
                self.publishers
                    .iter()
                    .map(|publisher| SourceTag::new(publisher.tag)),
            );
        }
        self.gaps.pop_front().map_or(Poll::Pending, Poll::Ready)
    }

    fn source_ended(&self) -> bool {
        self.broker.has_ended()
    }

    fn delivery<'a>(&self, message: &'a Self::Message) -> Delivery<'a> {
        Delivery {
            source: &message.source,
            delivery_id: &message.id,
            payload: &message.payload,
        }
    }

    fn reference(&self, message: &Self::Message) -> ReceiptRef {
        message.reference
    }

    fn failed_deliveries(&self, message: &Self::Message) -> u32 {
        message.failed
    }

    fn source(&self, source: &Source) -> SourceTag {
        self.publishers
            .iter()
            .find(|publisher| publisher.source == *source)
            .map_or(self.unknown_tag, |publisher| SourceTag::new(publisher.tag))
    }

    fn decode(&mut self, delivery: Delivery<'_>) -> Result<Input, PoisonReason> {
        if *delivery.source == self.unknown {
            return Err(PoisonReason::Undecodable);
        }
        let envelope = inbox::decode(delivery)?;
        let tag = Inbound::source(self, delivery.source);
        (self.translate)(tag, &envelope)
    }

    async fn acknowledge(&mut self, message: Self::Message, _: Acknowledgement) -> Result<(), B::Error> {
        self.broker.acknowledge(message.handle).await
    }
}

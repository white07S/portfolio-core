//! Receipt-to-turn admission: one delivery at a time, between turns.

use std::future::{Future, poll_fn};
use std::num::NonZeroU32;
use std::task::{Context, Poll};

use clock::Clock;
use inbox::{Delivery, InboxStore, Lookup, Parked, PoisonReason, ReceiptRef};
use journal::{Journal, RecordSeq, SourceKey, TurnId};
use node::{Code, Durable, Engines, Input, LifecycleInput, SourceTag};

use crate::runner::NoArrivals;
use crate::{Arrivals, External, Release, RunError, Runner, Stop, Turned};

/// How a delivery may be acknowledged. Neither says that a business effect occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Acknowledgement {
    /// The journal holds this turn for the delivery: the one just committed, or the original
    /// of a redelivery. Its footer says whether the input was applied.
    Recorded { turn: TurnId, end: RecordSeq },
    /// The delivery is parked for reconciliation and its fault is committed.
    Parked,
}

/// Your broker or other transport, for [`Bridge`].
pub trait Inbound {
    /// One delivery with its acknowledgement handle.
    type Message;
    type Error;

    /// The next delivery. Return [`Poll::Pending`] when there is none, after arranging for the
    /// waker to be woken.
    fn poll_message(&mut self, context: &mut Context<'_>) -> Poll<Self::Message>;

    /// As [`Arrivals::poll_gap`].
    fn poll_gap(&mut self, context: &mut Context<'_>) -> Poll<SourceTag>;

    /// As [`Arrivals::source_ended`]. `false` for a transport that cannot end for good.
    fn source_ended(&self) -> bool;

    /// The transport identity, bound to the authenticated publisher, and the exact bytes.
    fn delivery<'a>(&self, message: &'a Self::Message) -> Delivery<'a>;

    /// A reference that no other delivery has used, the same each time for one message.
    fn reference(&self, message: &Self::Message) -> ReceiptRef;

    /// The completed failed attempts to apply this delivery, as [`inbox::admit`] counts them.
    fn failed_deliveries(&self, message: &Self::Message) -> u32;

    /// The node's tag for a publisher.
    fn source(&self, source: &contracts::Source) -> SourceTag;

    /// The node input of these bytes, or why they must be parked. [`inbox::decode`] reads an
    /// envelope and checks its source.
    fn decode(&mut self, delivery: Delivery<'_>) -> Result<Input, PoisonReason>;

    /// Acknowledge to the transport. After an error the transport delivers it again.
    fn acknowledge(
        &mut self,
        message: Self::Message,
        outcome: Acknowledgement,
    ) -> impl Future<Output = Result<(), Self::Error>>;
}

#[derive(Debug, thiserror::Error)]
pub enum BridgeError<S, A> {
    #[error(transparent)]
    Run(#[from] RunError),
    /// The inbox store failed. Nothing was acknowledged: back off and call again.
    #[error("the inbox store failed")]
    Store(#[source] S),
    /// What the delivery caused is durable; only the acknowledgement failed.
    #[error("the delivery was not acknowledged")]
    Acknowledge(#[source] A),
}

/// What the bridge is doing with the delivery it took.
#[expect(clippy::large_enum_variant, reason = "boxing would allocate; there is one")]
enum State {
    /// Admitted: `external` waits for the runner to take it.
    Admitted {
        external: Option<External>,
        receipt: (SourceTag, SourceKey),
    },
    /// To be parked before any turn.
    Poison(PoisonReason),
    /// Parked; acknowledged once no fault is outstanding.
    Parked,
    /// Its identity holds other bytes. To be parked; the runner is stopped.
    Conflict,
}

struct Fault {
    parked: Parked,
    committed: bool,
}

/// Give the other side first choice after each successful poll.
fn rotate<T>(
    local_first: &mut bool,
    context: &mut Context<'_>,
    local: impl FnOnce(&mut Context<'_>) -> Poll<T>,
    broker: impl FnOnce(&mut Context<'_>) -> Poll<T>,
) -> Poll<T> {
    if *local_first {
        if let Poll::Ready(value) = local(context) {
            *local_first = false;
            return Poll::Ready(value);
        }
        broker(context)
    } else {
        if let Poll::Ready(value) = broker(context) {
            *local_first = true;
            return Poll::Ready(value);
        }
        local(context)
    }
}

struct Feed<'a, I: Inbound, L> {
    bridge: &'a mut Bridge<I>,
    local: &'a mut L,
}

impl<I: Inbound, L: Arrivals> Arrivals for Feed<'_, I, L> {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        rotate(
            &mut self.bridge.local_input_first,
            context,
            |cx| self.local.poll_input(cx),
            |_| offered(&mut self.bridge.current).map_or(Poll::Pending, Poll::Ready),
        )
    }

    fn poll_gap(&mut self, context: &mut Context<'_>) -> Poll<SourceTag> {
        rotate(
            &mut self.bridge.local_gap_first,
            context,
            |cx| self.local.poll_gap(cx),
            |cx| self.bridge.inbound.poll_gap(cx),
        )
    }

    fn source_ended(&self) -> bool {
        self.bridge.inbound.source_ended() || self.local.source_ended()
    }
}

// The bridge's own steps between its ports. None takes the store, and none may allocate.

/// What becomes of a decoded delivery whose receipt is named by `key`.
fn admitted(source: SourceTag, key: SourceKey, input: Input) -> State {
    // A timer or lifecycle input cannot come from outside.
    match External::new(source, Some(key), input) {
        Some(external) => State::Admitted {
            external: Some(external),
            receipt: (source, key),
        },
        None => State::Poison(PoisonReason::UnknownType),
    }
}

/// Hand the input to ingress once, retaining the message and receipt until commit.
fn offered<M>(current: &mut Option<(M, State)>) -> Option<External> {
    match current {
        Some((_, State::Admitted { external, .. })) => external.take(),
        _ => None,
    }
}

/// The admitted delivery that this result records, with how to acknowledge it.
fn settled<M>(current: &mut Option<(M, State)>, turned: Turned) -> Option<(M, Acknowledgement)> {
    let (recorded, turn, end) = match turned {
        Turned::Committed {
            turn,
            end,
            source,
            source_key,
            ..
        } => ((source, source_key?), turn, end),
        Turned::AlreadyRecorded {
            original,
            end,
            source,
            source_key,
        } => ((source, source_key?), original, end),
        Turned::Idle | Turned::ShutDown => return None,
    };
    if !matches!(current, Some((_, State::Admitted { receipt, .. })) if *receipt == recorded) {
        return None;
    }
    let (message, _) = current.take()?;
    Some((message, Acknowledgement::Recorded { turn, end }))
}

/// Turns deliveries into node turns through the inbox receipt. Drive the runner through
/// [`Bridge::turn`] and [`Bridge::wait`], or [`Bridge::turn_with`] and [`Bridge::wait_with`]
/// for a mix of deliveries and local arrivals, in place of its own methods.
///
/// It takes one delivery at a time and the next only once that one is acknowledged or dropped.
/// Its own steps, from an admitted delivery to the turn's input and from the turn's result to
/// the acknowledgement, allocate nothing.
pub struct Bridge<I: Inbound> {
    inbound: I,
    max_deliveries: NonZeroU32,
    /// Taken from the transport, not looked at yet.
    next: Option<I::Message>,
    current: Option<(I::Message, State)>,
    // Keep both rotations across waits and turns, even with a single ingress slot.
    local_input_first: bool,
    local_gap_first: bool,
    fault: Option<Fault>,
    /// The store may hold a parked input whose fault is not committed.
    recover: bool,
}

impl<I: Inbound> Bridge<I> {
    /// `max_deliveries` is the number of failed attempts at which a delivery is parked. The
    /// first call of [`Bridge::turn`] recovers parked inputs left by an earlier process.
    #[must_use]
    pub fn new(inbound: I, max_deliveries: NonZeroU32) -> Self {
        Self {
            inbound,
            max_deliveries,
            next: None,
            current: None,
            local_input_first: false,
            local_gap_first: false,
            fault: None,
            recover: true,
        }
    }

    pub fn inbound_mut(&mut self) -> &mut I {
        &mut self.inbound
    }

    /// Wait until there is something for [`Bridge::turn`]. As [`Runner::wait`], a due timer
    /// does not end this wait, and dropping the future loses nothing.
    pub async fn wait<N, E, J, C, R>(&mut self, runner: &mut Runner<N, E, J, C, R>)
    where
        N: Durable<CommandData: Sync>,
        E: Engines<N>,
        J: Journal,
        C: Clock,
        R: Release<N::CommandData>,
    {
        self.wait_with(runner, &mut NoArrivals).await;
    }

    /// After an idle [`Bridge::turn_with`], wait for either source, a gap or a send result.
    /// The driver must also wait for the next timer deadline.
    ///
    /// # Cancel safety
    /// Dropping this wait loses nothing. The bridge keeps the message and the runner keeps
    /// any queued arrivals.
    pub async fn wait_with<N, E, J, C, R>(
        &mut self,
        runner: &mut Runner<N, E, J, C, R>,
        local: &mut impl Arrivals,
    ) where
        N: Durable<CommandData: Sync>,
        E: Engines<N>,
        J: Journal,
        C: Clock,
        R: Release<N::CommandData>,
    {
        poll_fn(|context| {
            if self.recover || self.next.is_some() {
                return Poll::Ready(());
            }
            if self.current.is_none()
                && let Poll::Ready(message) = self.inbound.poll_message(context)
            {
                self.next = Some(message);
                return Poll::Ready(());
            }
            runner.poll_wait(&mut Feed { bridge: self, local }, context)
        })
        .await;
    }

    /// Admit at most one delivery, run at most one turn and acknowledge what that settles.
    ///
    /// - A committed turn, or a redelivery of one, acknowledges with that turn.
    /// - A poison input is parked, then committed as [`LifecycleInput::InputFault`], then its
    ///   obligation is resolved and it is acknowledged.
    /// - A conflicting delivery stops the runner with [`Stop::ReceiptConflict`] and is parked,
    ///   unacknowledged. Restore the node: a new bridge commits its fault, and acknowledges the
    ///   redelivery.
    pub async fn turn<N, E, J, C, R>(
        &mut self,
        runner: &mut Runner<N, E, J, C, R>,
    ) -> Result<Turned, BridgeError<J::Error, I::Error>>
    where
        N: Durable<CommandData: Sync>,
        E: Engines<N>,
        J: Journal + InboxStore<Key = SourceKey, Original = (TurnId, RecordSeq)>,
        C: Clock,
        R: Release<N::CommandData>,
    {
        self.turn_with(runner, &mut NoArrivals).await
    }

    /// As [`Bridge::turn`], with local arrivals taking turns with the held delivery at
    /// ingress. Gaps rotate independently. Keep using the same local source across calls.
    /// Only a matching receipt settles a delivery, even if its turn was not applied.
    pub async fn turn_with<N, E, J, C, R>(
        &mut self,
        runner: &mut Runner<N, E, J, C, R>,
        local: &mut impl Arrivals,
    ) -> Result<Turned, BridgeError<J::Error, I::Error>>
    where
        N: Durable<CommandData: Sync>,
        E: Engines<N>,
        J: Journal + InboxStore<Key = SourceKey, Original = (TurnId, RecordSeq)>,
        C: Clock,
        R: Release<N::CommandData>,
    {
        self.park(runner).await?;
        self.settle(runner).await?;
        self.admit(runner).await?;
        self.park(runner).await?;
        self.settle(runner).await?;

        let turned = match runner.turn(&mut Feed { bridge: self, local }).await {
            Ok(turned) => turned,
            Err(error) => {
                let conflict = matches!(
                    error,
                    RunError::Stopped {
                        reason: Stop::ReceiptConflict,
                        ..
                    }
                );
                if conflict
                    && let Some((_, state)) = &mut self.current
                    && let State::Admitted { receipt, .. } = state
                    && runner.pending_receipt() == Some(*receipt)
                {
                    *state = State::Conflict;
                    self.park(runner).await?;
                }
                return Err(error.into());
            }
        };

        // The reserved slot is empty after a commit only if its turn is this or an earlier one.
        if matches!(turned, Turned::Committed { .. })
            && let Some(fault) = &mut self.fault
            && !runner.has_request()
        {
            fault.committed = true;
        }
        if let Some((message, outcome)) = settled(&mut self.current, turned) {
            self.acknowledge(message, outcome).await?;
        }
        self.settle(runner).await?;
        Ok(turned)
    }

    async fn acknowledge<S>(
        &mut self,
        message: I::Message,
        outcome: Acknowledgement,
    ) -> Result<(), BridgeError<S, I::Error>> {
        self.inbound
            .acknowledge(message, outcome)
            .await
            .map_err(BridgeError::Acknowledge)
    }

    /// Take one delivery, if the runner can run it and nothing is outstanding.
    async fn admit<N, E, J, C, R>(
        &mut self,
        runner: &mut Runner<N, E, J, C, R>,
    ) -> Result<(), BridgeError<J::Error, I::Error>>
    where
        N: Durable<CommandData: Sync>,
        E: Engines<N>,
        J: Journal + InboxStore<Key = SourceKey, Original = (TurnId, RecordSeq)>,
        C: Clock,
        R: Release<N::CommandData>,
    {
        if self.current.is_some() || self.recover || self.fault.is_some() || !runner.admits() {
            return Ok(());
        }
        if self.next.is_none() {
            self.next = poll_fn(|context| {
                Poll::Ready(match self.inbound.poll_message(context) {
                    Poll::Ready(message) => Some(message),
                    Poll::Pending => None,
                })
            })
            .await;
        }
        let Some(message) = &self.next else {
            return Ok(());
        };
        let delivery = self.inbound.delivery(message);
        let source = self.inbound.source(delivery.source);
        let store = runner.journal_mut();
        // The receipt answers first: a recorded identity is a redelivery or a conflict, whatever
        // its failed attempts and whether or not its bytes decode.
        let lookup = store
            .lookup(source.get(), delivery)
            .await
            .map_err(BridgeError::Store)?;
        if let Lookup::Duplicate((turn, end)) = lookup {
            if let Some(message) = self.next.take() {
                self.acknowledge(message, Acknowledgement::Recorded { turn, end })
                    .await?;
            }
            return Ok(());
        }
        // A delivery whose fault is committed is finished, a reconciled conflict included.
        if store.resolved(delivery).await.map_err(BridgeError::Store)? {
            if let Some(message) = self.next.take() {
                self.acknowledge(message, Acknowledgement::Parked).await?;
            }
            return Ok(());
        }
        if lookup == Lookup::Conflict {
            runner.stop_on_receipt_conflict();
            self.current = self.next.take().map(|message| (message, State::Conflict));
            return Ok(());
        }
        let decoded = if self.inbound.failed_deliveries(message) >= self.max_deliveries.get() {
            Err(PoisonReason::MaxDeliveries)
        } else {
            self.inbound.decode(delivery)
        };
        let state = match decoded {
            Ok(input) => {
                let key = store
                    .hold(source.get(), self.inbound.reference(message), delivery)
                    .map_err(BridgeError::Store)?;
                admitted(source, key, input)
            }
            Err(reason) => State::Poison(reason),
        };
        self.current = self.next.take().map(|message| (message, state));
        Ok(())
    }

    /// Park the delivery that must not be applied. Kept until the store has it.
    async fn park<N, E, J, C, R>(
        &mut self,
        runner: &mut Runner<N, E, J, C, R>,
    ) -> Result<(), BridgeError<J::Error, I::Error>>
    where
        N: Durable<CommandData: Sync>,
        E: Engines<N>,
        J: Journal + InboxStore<Key = SourceKey>,
        C: Clock,
        R: Release<N::CommandData>,
    {
        let Some((message, state)) = &mut self.current else {
            return Ok(());
        };
        let reason = match state {
            State::Poison(reason) => *reason,
            State::Conflict => PoisonReason::ConflictingDuplicate,
            State::Admitted { .. } | State::Parked => return Ok(()),
        };
        let poison = inbox::Poison {
            delivery: self.inbound.delivery(message),
            reason,
        };
        runner
            .journal_mut()
            .park(poison)
            .await
            .map_err(BridgeError::Store)?;
        self.recover = true;
        if matches!(state, State::Conflict) {
            // Its redelivery is acknowledged once a restored node has committed the fault.
            self.current = None;
        } else {
            *state = State::Parked;
        }
        Ok(())
    }

    /// Move parked inputs towards resolution: request the fault of the oldest, resolve it once
    /// committed, and acknowledge a parked delivery when none is left.
    async fn settle<N, E, J, C, R>(
        &mut self,
        runner: &mut Runner<N, E, J, C, R>,
    ) -> Result<(), BridgeError<J::Error, I::Error>>
    where
        N: Durable<CommandData: Sync>,
        E: Engines<N>,
        J: Journal + InboxStore<Key = SourceKey>,
        C: Clock,
        R: Release<N::CommandData>,
    {
        // A stopped runner commits no fault: a restored one does.
        if runner.stopped().is_some() {
            return Ok(());
        }
        if let Some(fault) = &self.fault {
            if !fault.committed {
                return Ok(());
            }
            runner
                .journal_mut()
                .alert(fault.parked.poison())
                .await
                .map_err(BridgeError::Store)?;
            self.fault = None;
            self.recover = true;
        }
        if self.recover {
            let parked = runner
                .journal_mut()
                .unresolved()
                .await
                .map_err(BridgeError::Store)?;
            if let Some(parked) = parked {
                let code = match parked.reason {
                    PoisonReason::ConflictingDuplicate => Code::DuplicateConflict,
                    PoisonReason::Undecodable
                    | PoisonReason::UnknownType
                    | PoisonReason::UnknownVersion
                    | PoisonReason::MaxDeliveries => Code::InvalidInput,
                };
                let source = self.inbound.source(&parked.source);
                // A taken slot is asked for again on the next call.
                if runner
                    .request(LifecycleInput::InputFault { source, code })
                    .is_ok()
                {
                    self.fault = Some(Fault {
                        parked,
                        committed: false,
                    });
                    self.recover = false;
                }
                return Ok(());
            }
            self.recover = false;
        }
        if matches!(self.current, Some((_, State::Parked)))
            && let Some((message, _)) = self.current.take()
        {
            self.acknowledge(message, Acknowledgement::Parked).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test fails by panicking")]

    use ids::CommandId;
    use journal::{Disposition, RecordSeq, SourceKey, TurnId};
    use node::{Input, LifecycleInput, OperatorCommand, OperatorInput, PrincipalTag, Scope, SourceTag};

    use super::{State, admitted, offered, settled};
    use crate::Turned;

    // The steps are run without a store, so nothing a store allocates is counted or hidden.
    #[test]
    fn the_bridges_own_steps_allocate_nothing() {
        let source = SourceTag::new(7);
        let key = SourceKey::new("1").unwrap();
        let end = RecordSeq::new(5).unwrap();
        let turn = TurnId::new(RecordSeq::new(4).unwrap()).unwrap();
        let results = [
            Turned::Committed {
                turn,
                end,
                disposition: Disposition::Applied,
                source,
                source_key: Some(key),
            },
            Turned::AlreadyRecorded {
                original: turn,
                end,
                source,
                source_key: Some(key),
            },
        ];
        for turned in results {
            let input = Input::Operator(OperatorInput {
                command_id: CommandId::new("command-1").unwrap(),
                principal: PrincipalTag(1),
                expires_at: clock::Timestamp::from_unix_nanos(3_000_000_000_000),
                command: OperatorCommand::Halt { scope: Scope::Node },
            });
            let allocated = allocation_counter::measure(|| {
                let mut current = Some(((), admitted(source, key, input)));
                let external = offered(&mut current);
                assert_eq!(external.and_then(|external| external.source_key), Some(key));
                assert!(settled(&mut current, turned).is_some());
                assert!(current.is_none());
            });
            assert_eq!(allocated.count_total, 0);
        }
        let lifecycle = Input::Lifecycle(LifecycleInput::Start);
        assert!(matches!(admitted(source, key, lifecycle), State::Poison(_)));
    }
}

//! The dispatch boundary: committed order commands, guarded, sent once, and their results
//! returned as inputs.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::num::NonZeroUsize;
use std::task::{Context, Poll};

use clock::Clock;
use ids::{ClientOrderId, CommandId};
use journal::{
    Deliveries, Destination, Disposition, Journal, Obligation, Progress, RecordSeq, StoreError, TurnId,
};
use node::{
    Code, DispatchGuard, Durable, DurableTurn, Eligibility, Engines, Input, LifecycleInput, OutputData,
    VenueFact,
};
use orders::CommandOutcome;

use crate::{Release, Runner, SetupError};

/// The committed dispatch capability: one command of a committed turn that the guard has just
/// found eligible. Only the runtime makes it, and the port takes it by value.
///
/// ```compile_fail,E0451
/// let forged = node_runtime::Dispatch {
///     record: journal::RecordSeq::FIRST,
///     command: 1,
/// };
/// ```
#[derive(Debug)]
pub struct Dispatch<C> {
    record: RecordSeq,
    command: C,
}

impl<C> Dispatch<C> {
    /// The command's journal record. Report its [`SendResult`] under this.
    #[must_use]
    pub fn record(&self) -> RecordSeq {
        self.record
    }

    #[must_use]
    pub fn command(&self) -> &C {
        &self.command
    }
}

/// The ids under which a command's result returns to the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandIdentity {
    pub command_id: CommandId,
    pub client_order_id: ClientOrderId,
}

/// What became of a [`Dispatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// The call was made. A timeout or a lost reply is [`CommandOutcome::Unknown`], never a
    /// refusal. Returns as [`VenueFact::CommandDelivery`].
    Called(CommandOutcome),
    /// Nothing left this process and nothing will. Returns as
    /// [`LifecycleInput::DeliveryFailed`], which the production chain records as an unknown
    /// outcome: a question to the venue settles it.
    NotSent(Code),
    /// A port that holds no transport withheld the command, as it does every placement: the
    /// order is closed as never sent, no hold is raised and the account is not halted. Only
    /// [`crate::ShadowOrders`] makes it, and each is for one record: under any other record it is
    /// taken as a command of unknown outcome, never as withheld.
    Withheld(Withheld),
}

/// The proof that a port withheld one command. Only this crate makes it, for the record of the
/// [`Dispatch`] it answers; it says nothing of any other command.
///
/// ```compile_fail,E0451
/// let forged = node_runtime::Withheld {
///     record: journal::RecordSeq::FIRST,
/// };
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Withheld {
    record: RecordSeq,
}

impl Withheld {
    /// For the command of `dispatch`.
    pub(crate) fn of<C>(dispatch: &Dispatch<C>) -> Self {
        Self {
            record: dispatch.record,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendResult {
    pub record: RecordSeq,
    pub transport: Transport,
}

/// Your transport to the venue.
pub trait OrdersPort<C> {
    fn identity(&self, command: &C) -> CommandIdentity;

    /// Start sending, under the command's own ids. Must not block: no turn runs meanwhile.
    fn send(&mut self, dispatch: Dispatch<C>);

    /// The next result, one for each [`OrdersPort::send`]. Give a send a time limit of your own.
    /// Return [`Poll::Pending`] after arranging for the waker.
    fn poll_result(&mut self, context: &mut Context<'_>) -> Poll<SendResult>;
}

/// What one [`Runner::dispatch`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatched {
    /// No command is waiting to be sent.
    Idle,
    /// Nothing can be done now: run a turn, or wait for a result.
    Blocked,
    /// The command was given to the port.
    Sent { record: RecordSeq },
    /// The guard held the command back. Its [`LifecycleInput::DeliveryCheck`] is the next turn.
    Held {
        record: RecordSeq,
        code: Code,
        command_id: CommandId,
    },
    /// A command this dispatcher does not hold is still owed. It is not sent: it returns to the
    /// node, by its ids, in the next turn.
    Returned { record: RecordSeq },
}

/// An input on its way to a turn, and the record it settles.
#[derive(Debug)]
struct Report {
    input: Input,
    record: RecordSeq,
    /// Not sent: the obligation is suppressed, not acknowledged.
    suppresses: bool,
    taken: bool,
}

/// The [`Release`] of a runner that sends orders. Commands are owed to its destination and kept
/// until [`Runner::dispatch`] sends them; every committed turn also goes to your own `inner`.
///
/// Nothing allocates after [`Dispatcher::try_new`], if your port, guard, `inner` and the
/// command record's `Clone` do not, except to read back from the journal a command it does not
/// hold (see [`Runner::dispatch`]).
pub struct Dispatcher<C, R, P, G> {
    inner: R,
    port: P,
    guard: G,
    orders: Destination,
    capacity: usize,
    /// Committed by this process and not sent yet, in journal order.
    queue: VecDeque<(RecordSeq, C)>,
    in_flight: Vec<(RecordSeq, CommandIdentity)>,
    report: Option<Report>,
    settlement: Option<(Obligation, Progress)>,
    /// Owed commands up to here may be only in the journal: those of earlier processes, and
    /// those the queue had no room for.
    unheld_through: RecordSeq,
    /// The journal has been searched for them up to here.
    scanned: RecordSeq,
    /// Whether this process has committed a turn.
    started: bool,
    /// A turn end from which the next such command is searched for.
    searched: RecordSeq,
    /// The end of the last turn released.
    released: RecordSeq,
}

impl<C, R, P, G> Dispatcher<C, R, P, G> {
    /// `orders` is the destination of every command: `inner` must give it to no other output.
    /// At most `capacity` commands wait to be sent, and as many wait for a result.
    pub fn try_new(
        inner: R,
        port: P,
        guard: G,
        orders: Destination,
        capacity: NonZeroUsize,
    ) -> Result<Self, SetupError> {
        let capacity = capacity.get();
        let mut queue = VecDeque::new();
        queue
            .try_reserve_exact(capacity)
            .map_err(|_| SetupError::Memory)?;
        let mut in_flight = Vec::new();
        in_flight
            .try_reserve_exact(capacity)
            .map_err(|_| SetupError::Memory)?;
        Ok(Self {
            inner,
            port,
            guard,
            orders,
            capacity,
            queue,
            in_flight,
            report: None,
            settlement: None,
            unheld_through: RecordSeq::BEFORE_FIRST,
            scanned: RecordSeq::BEFORE_FIRST,
            started: false,
            searched: RecordSeq::BEFORE_FIRST,
            released: RecordSeq::BEFORE_FIRST,
        })
    }

    pub fn inner_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    pub fn port_mut(&mut self) -> &mut P {
        &mut self.port
    }

    pub fn guard_mut(&mut self) -> &mut G {
        &mut self.guard
    }

    fn give_back(&mut self, record: RecordSeq, input: LifecycleInput) {
        self.report = Some(Report {
            input: Input::Lifecycle(input),
            record,
            suppresses: true,
            taken: false,
        });
    }

    /// The input of the committed turn `by` was the report: owe its settlement. A turn that was
    /// not applied settles nothing, so a restart returns the command again.
    fn reported(&mut self, by: TurnId, disposition: Disposition) {
        let Some(report) = self.report.take_if(|report| report.taken) else {
            return;
        };
        if disposition == Disposition::Applied {
            let obligation = Obligation {
                seq: report.record,
                destination: self.orders,
            };
            let progress = if report.suppresses {
                Progress::Suppressed { by }
            } else {
                Progress::Acknowledged
            };
            self.settlement = Some((obligation, progress));
        }
    }
}

impl<C, R, P, G> Release<C> for Dispatcher<C, R, P, G>
where
    C: Clone,
    R: Release<C>,
    P: OrdersPort<C>,
{
    fn destination(&self, output: &OutputData<C>) -> Option<Destination> {
        match output {
            OutputData::Command(_) => Some(self.orders),
            OutputData::Fact(_)
            | OutputData::Notice(_)
            | OutputData::StrategyRecord(_)
            | OutputData::HoldRequest(_) => self.inner.destination(output),
        }
    }

    fn release(&mut self, turn: &DurableTurn<C>) {
        self.inner.release(turn);
        if !self.started {
            // Everything owed from before this turn was left by an earlier process.
            self.started = true;
            self.unheld_through = turn.input().seq();
        }
        self.reported(turn.input().turn_id(), turn.footer().disposition);
        for record in turn.outputs() {
            let OutputData::Command(command) = record.payload() else {
                continue;
            };
            if self.queue.len() >= self.capacity {
                // With no older command left to find, the search can begin at this turn.
                if self.scanned >= self.unheld_through {
                    self.searched = self.released;
                }
                self.unheld_through = record.seq();
            } else {
                self.queue.push_back((record.seq(), command.clone()));
            }
        }
        self.released = turn.footer().end;
    }

    fn poll_report(&mut self, context: &mut Context<'_>) -> Poll<()> {
        // One report at a time, and its settlement before the next: the port keeps the rest.
        while self.report.is_none() && self.settlement.is_none() {
            let Poll::Ready(result) = self.port.poll_result(context) else {
                return Poll::Pending;
            };
            // A result that no send is waiting for says nothing.
            let Some(index) = self
                .in_flight
                .iter()
                .position(|(record, _)| *record == result.record)
            else {
                continue;
            };
            let (record, identity) = self.in_flight.swap_remove(index);
            match result.transport {
                Transport::Called(outcome) => {
                    self.report = Some(Report {
                        input: Input::Venue(VenueFact::CommandDelivery {
                            command_id: identity.command_id,
                            client_order_id: identity.client_order_id,
                            outcome,
                        }),
                        record,
                        suppresses: false,
                        taken: false,
                    });
                }
                Transport::Withheld(proof) if proof.record == record => {
                    // The guard's hold-back, with a code of its own: the order closes as never
                    // sent and nothing is asked of the venue.
                    let withheld = LifecycleInput::DeliveryCheck {
                        record,
                        command_id: identity.command_id,
                        client_order_id: identity.client_order_id,
                        code: Code::ShadowWithheld,
                    };
                    self.give_back(record, withheld);
                }
                // The proof is for another command: nothing says this one was not sent.
                Transport::Withheld(_) => {
                    let unknown = LifecycleInput::DeliveryFailed {
                        record,
                        command_id: identity.command_id,
                        client_order_id: identity.client_order_id,
                        code: Code::DeliveryUnknown,
                    };
                    self.give_back(record, unknown);
                }
                Transport::NotSent(code) => {
                    let failed = LifecycleInput::DeliveryFailed {
                        record,
                        command_id: identity.command_id,
                        client_order_id: identity.client_order_id,
                        code,
                    };
                    self.give_back(record, failed);
                }
            }
        }
        if self.report.as_ref().is_some_and(|report| !report.taken) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    fn take_report(&mut self) -> Option<Input> {
        let report = self.report.as_mut().filter(|report| !report.taken)?;
        report.taken = true;
        Some(report.input.clone())
    }
}

impl<N, E, J, C, R, P, G> Runner<N, E, J, C, Dispatcher<N::CommandData, R, P, G>>
where
    N: Durable<CommandData: Sync>,
    E: Engines<N>,
    J: Journal + Deliveries,
    C: Clock,
    R: Release<N::CommandData>,
    P: OrdersPort<N::CommandData>,
    G: DispatchGuard<N>,
{
    /// Deal with at most one owed command. Call it after each turn, until it answers
    /// [`Dispatched::Idle`] or [`Dispatched::Blocked`].
    ///
    /// The guard is asked and the port called with no turn in between. Nothing is sent before
    /// `Start` is committed, while a turn is unresolved, while the clock is behind, once the
    /// runner is stopping or stopped, or while a result or a held command waits for its turn.
    ///
    /// A command that is owed but not held here, left by an earlier process or beyond the
    /// capacity, may have been sent: it is never sent from that record, but returns as
    /// [`LifecycleInput::DeliveryFailed`] with [`Code::DeliveryUnknown`] and its ids, which are
    /// read back from the journal. A retry is a new command your engines commit under the same
    /// ids.
    ///
    /// A [`StoreError`] sends nothing; call again.
    pub async fn dispatch(&mut self) -> Result<Dispatched, StoreError> {
        poll_fn(|context| {
            // Collect a result that is already there.
            let _ = self.release_mut().poll_report(context);
            Poll::Ready(())
        })
        .await;
        if let Some((obligation, progress)) = self.release_mut().settlement {
            self.journal_mut().settle(obligation, progress).await?;
            self.release_mut().settlement = None;
        }
        if self.send_parts().is_none() || self.release_mut().report.is_some() {
            return Ok(Dispatched::Blocked);
        }
        loop {
            let dispatcher = self.release_mut();
            let (orders, after) = (dispatcher.orders, dispatcher.scanned);
            if after >= dispatcher.unheld_through {
                break;
            }
            let mut owed = [RecordSeq::BEFORE_FIRST];
            let found = self.journal_mut().pending(orders, after, &mut owed).await?;
            let dispatcher = self.release_mut();
            let [record] = owed;
            if found == 0 || record > dispatcher.unheld_through {
                dispatcher.scanned = dispatcher.unheld_through;
                break;
            }
            // Journal order: a queued command that is older goes first.
            if dispatcher
                .queue
                .front()
                .is_some_and(|(queued, _)| *queued <= record)
            {
                break;
            }
            if dispatcher.in_flight.iter().any(|(sent, _)| *sent == record) {
                dispatcher.scanned = record;
                continue;
            }
            let mut searched = dispatcher.searched;
            let command = self.committed_command(&mut searched, record).await?;
            let dispatcher = self.release_mut();
            (dispatcher.searched, dispatcher.scanned) = (searched, record);
            let identity = dispatcher.port.identity(&command);
            let failed = LifecycleInput::DeliveryFailed {
                record,
                command_id: identity.command_id,
                client_order_id: identity.client_order_id,
                code: Code::DeliveryUnknown,
            };
            dispatcher.give_back(record, failed);
            return Ok(Dispatched::Returned { record });
        }
        let Some((node, dispatcher, now, latch)) = self.send_parts() else {
            return Ok(Dispatched::Blocked);
        };
        if dispatcher.in_flight.len() >= dispatcher.capacity {
            return Ok(Dispatched::Blocked);
        }
        let Some((record, command)) = dispatcher.queue.pop_front() else {
            return Ok(Dispatched::Idle);
        };
        let verdict = node.read(|state| {
            let views = state.get().views();
            dispatcher.guard.check(&command, views, now, latch)
        });
        match verdict {
            Eligibility::Eligible => {
                let identity = dispatcher.port.identity(&command);
                dispatcher.in_flight.push((record, identity));
                dispatcher.port.send(Dispatch { record, command });
                Ok(Dispatched::Sent { record })
            }
            Eligibility::NeedsDisposition { code, command_id } => {
                let check = LifecycleInput::DeliveryCheck {
                    record,
                    command_id,
                    client_order_id: dispatcher.port.identity(&command).client_order_id,
                    code,
                };
                dispatcher.give_back(record, check);
                Ok(Dispatched::Held {
                    record,
                    code,
                    command_id,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "a test fails by panicking")]

    use std::num::NonZeroUsize;
    use std::task::{Context, Poll, Waker};

    use ids::{ClientOrderId, CommandId};
    use journal::{Destination, RecordSeq};
    use node::{Code, Input, LifecycleInput, OutputData};

    use super::{
        CommandIdentity, Dispatch, Dispatcher, OrdersPort, Release, SendResult, Transport, Withheld,
    };

    struct Nothing;

    impl Release<u32> for Nothing {
        fn destination(&self, _: &OutputData<u32>) -> Option<Destination> {
            None
        }

        fn release(&mut self, _: &node::DurableTurn<u32>) {}
    }

    /// A port that has one result to give.
    struct Answering(Option<SendResult>);

    impl OrdersPort<u32> for Answering {
        fn identity(&self, _: &u32) -> CommandIdentity {
            CommandIdentity {
                command_id: CommandId::new("c").unwrap(),
                client_order_id: ClientOrderId::new("a").unwrap(),
            }
        }

        fn send(&mut self, _: Dispatch<u32>) {}

        fn poll_result(&mut self, _: &mut Context<'_>) -> Poll<SendResult> {
            self.0.take().map_or(Poll::Pending, Poll::Ready)
        }
    }

    /// What the dispatcher turns a withheld result for `proof` into, for the command at record 2.
    fn input_for(proof: u64) -> Input {
        let record = RecordSeq::new(2).unwrap();
        let result = SendResult {
            record,
            transport: Transport::Withheld(Withheld {
                record: RecordSeq::new(proof).unwrap(),
            }),
        };
        let mut dispatcher = Dispatcher::try_new(
            Nothing,
            Answering(Some(result)),
            (),
            Destination(1),
            NonZeroUsize::new(1).unwrap(),
        )
        .unwrap();
        let identity = dispatcher.port.identity(&0);
        dispatcher.in_flight.push((record, identity));
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(dispatcher.poll_report(&mut context), Poll::Ready(()));
        dispatcher.take_report().unwrap()
    }

    #[test]
    fn a_withheld_result_is_taken_as_withheld_for_its_own_record_only() {
        let Input::Lifecycle(LifecycleInput::DeliveryCheck { code, .. }) = input_for(2) else {
            panic!("withheld is a delivery check");
        };
        assert_eq!(code, Code::ShadowWithheld);

        // The proof made for record 1, attached to the result of record 2.
        let Input::Lifecycle(LifecycleInput::DeliveryFailed { code, .. }) = input_for(1) else {
            panic!("a proof for another command is an unknown outcome");
        };
        assert_eq!(code, Code::DeliveryUnknown);
    }
}

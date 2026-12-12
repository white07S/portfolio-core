//! An orders port that sends nothing, for running a node on live data without trading.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::task::{Context, Poll};

use node::Code;
use orders::Command;

use crate::SetupError;
use crate::dispatch::{CommandIdentity, Dispatch, OrdersPort, SendResult, Transport, Withheld};

/// An [`OrdersPort`] with no transport: nothing it is built from can send an order.
///
/// It answers every placement with [`Transport::Withheld`], so the node closes the order as
/// never sent and goes on. It keeps no record: the journal holds each command the node
/// committed and its closing as withheld, which is what would have been sent.
///
/// The proof it gives, [`Withheld`], is made only here and is for the one command it answers. A
/// modify or a cancel is answered [`Transport::NotSent`] with [`Code::VenueUnreachable`]. A cancel
/// can reach the port: one committed while its placement still waits to be sent is sent after the
/// placement's withholding is applied, which has closed the order, so the answer changes nothing.
/// A cancel of an order that is working at a venue cannot leave: a shadow run starts on a journal
/// with no open orders.
#[derive(Debug)]
pub struct ShadowOrders {
    results: VecDeque<SendResult>,
}

impl ShadowOrders {
    /// `capacity` is the dispatcher's, the most results waiting at once.
    pub fn try_new(capacity: NonZeroUsize) -> Result<Self, SetupError> {
        let mut results = VecDeque::new();
        results
            .try_reserve_exact(capacity.get())
            .map_err(|_| SetupError::Memory)?;
        Ok(Self { results })
    }
}

impl<C: Clone + Into<Command>> OrdersPort<C> for ShadowOrders {
    fn identity(&self, command: &C) -> CommandIdentity {
        let command: Command = command.clone().into();
        CommandIdentity {
            command_id: *command.command_id(),
            client_order_id: *command.client_order_id(),
        }
    }

    fn send(&mut self, dispatch: Dispatch<C>) {
        let command: Command = dispatch.command().clone().into();
        let transport = match command {
            Command::Place(_) => Transport::Withheld(Withheld::of(&dispatch)),
            Command::Modify(_) | Command::Cancel(_) => Transport::NotSent(Code::VenueUnreachable),
        };
        self.results.push_back(SendResult {
            record: dispatch.record(),
            transport,
        });
    }

    fn poll_result(&mut self, _: &mut Context<'_>) -> Poll<SendResult> {
        self.results.pop_front().map_or(Poll::Pending, Poll::Ready)
    }
}

# node

The composition layer of a trading node: its closed message sets, fixed-size turn errors, the
state built from the engines' partitions, the emitters the engines write to and the turn that
runs them, with the fault path of a failed turn. It does no I/O. Timer scheduling, direct fill
booking from execution to portfolio and the durable form of these values are not built yet; see
[the design](../../../docs/architecture.md#node).

## What you supply

| Trait | You name |
|---|---|
| `Chain` | the engine-owned intent, passed order, cleared order and order command, and how to tell a command's id and whether it cancels |
| `Partitions` | each engine's state type, a `cache::State`; controls' type is also a `ControlsState` |

Give a proof private fields and no public constructor, so that only the engine that checks an
order can build it. An engine declares a small output trait and names neither this crate nor the
bus; your composition implements that trait for the engine's emitter.

```rust
use cache::{Banks, State};
use clock::Timestamp;
use journal::{RecordSeq, TurnId};
use node::{
    Chain, Code, ControlsState, HoldChange, HoldRequest, Input, LifecycleInput, Mailbox, NodeState,
    Partitions, StateConfig, TradingState,
};

#[derive(Default)]
struct Count(u64);
impl State for Count {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self::default())
    }
    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
    }
}

#[derive(Default)]
struct Holds {
    fault: Option<Code>,
}
impl State for Holds {
    type Config = ();
    type Error = std::convert::Infallible;
    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self::default())
    }
    fn copy_from(&mut self, source: &Self) {
        self.fault = source.fault;
    }
}
impl ControlsState for Holds {
    fn apply_fault_hold(&mut self, code: Code, _now: Timestamp) -> HoldChange {
        self.fault = Some(code);
        HoldChange {
            hold: HoldRequest::fault(code),
            placed: true,
            state: TradingState::Halted,
        }
    }
    fn fault_hold(&self) -> Option<Code> {
        self.fault
    }
}

struct Example;
impl Chain for Example {
    type Intent = u64;
    type Passed = ();
    type Cleared = ();
    type Command = ();
    fn is_cancel((): &()) -> bool {
        false
    }
    fn command_id((): &()) -> ids::CommandId {
        // A real command carries its own id.
        ids::CommandId::new("command-1").unwrap()
    }
}
impl Partitions for Example {
    type Data = Count;
    type Strategy = Count;
    type Risk = Count;
    type Controls = Holds;
    type Execution = Count;
    type Portfolio = Count;
}

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let config = StateConfig::<Example> {
    timers: 16,
    data: (),
    strategy: (),
    risk: (),
    controls: (),
    execution: (),
    portfolio: (),
};
let mut banks = Banks::<NodeState<Example>>::try_new(&config)?;
let mut mailbox = Mailbox::<Example>::new(64)?;

banks.reset();
mailbox.begin(TurnId::new(RecordSeq::FIRST)?, Input::Lifecycle(LifecycleInput::Start))?;
while let Some(_delivery) = mailbox.deliver() {
    banks.with_working(|state| {
        // One engine's write handle, with read views of the other partitions.
        let (mut strategy, views) = state.strategy();
        strategy.get_mut().0 += views.data.get().0 + 1;
    });
}
banks.commit();
# Ok(())
# }
```

## The turn

Implement `Engines` over your engines and give `Node::try_new` the capacities and the
subscriptions. `Node::step` runs one `ReceivedInput` on a copy of the committed state and returns
a `Candidate` with the outputs. Record them durably, then call `commit`; dropping the candidate
discards the turn.

- Delivery is breadth first. Subscribers of an input or fact are called as validators, data,
  strategy, risk, controls, execution, portfolio, whatever the order of `subscribe`.
- An intent goes to `check`, a passed order to `clear` and a cleared order to `place`. These need
  no subscription.
- A strategy can subscribe only to `DataFact`, `PortfolioFact` and `TimerInput`, and is not given
  refused data. Which strategy owns a timer is not checked yet.
- Before each strategy call, controls applies the pending hold requests (`apply_hold`); before
  the first one of a turn it also runs `preventative`.
- Commands wait until the queue is empty and every hold request is applied. Controls then
  `permit`s or refuses each one, reading its state without changing it. A hold request made there,
  or any later delivery to a subscriber, has them all judged again. A refusal publishes a
  `Fact::Command`. A command for which `Chain::is_cancel` is true is not judged.
- Outputs are facts, notices and hold requests in delivery order, then the released commands.

## A failed turn

An engine's error, or a full queue or output list, discards every change and output of the turn.
The candidate's `disposition` is then `NotApplied` and `fault` says why. Keep the input for
reconciliation; record and commit the candidate like any other. On the committed state:

- the firing of a timer input is suspended, so it is not selected again;
- controls places the node-wide halt of `HoldRequest::fault` in its own partition.

The node keeps no hold of its own. Your controls partition implements `ControlsState`:

- `apply_fault_hold(code, now)` places the halt, or updates it on a later fault, and returns the
  `HoldChange`. It cannot fail and must not allocate: reserve its slot when the partition is
  built, apart from the room for other holds.
- `fault_hold()` returns the code while the halt is in force.

While it is in force, a command other than a cancel is not released and `permit` is not asked:
the node publishes a refused `Fact::Command` with that code. The node releases no hold; release
belongs to controls and needs reconciliation, which is not built.

The candidate has exactly three outputs, from `Engine::Kernel`: a critical `Notice` with the
error's code, scope and ids, the `HoldRequest` and the `Fact::Hold` change that controls returned.
Their room does not depend on the `outputs` setting. No subscriber is called with them.

## Messages

`Input`, `Output` and `Message` are closed enums. Values are fixed-size and hold no pointers.
Each envelope (`ReceivedInput`, `OutputEnvelope`, `Delivery`) is at most 512 bytes with at most
16-byte alignment; an engine type that breaks this does not compile. The compiler cannot check
that your engine types hold no heap data: keep them plain.

`TurnError` is a closed `Code` with a `Scope` and the ids to correlate it. `Code::wire_name`
is the stable name under which a code is persisted.

## Configuration

`NodeConfig` takes `messages`, the most messages one turn may append, its input included, and
`outputs`, the most outputs of one turn (each at least 1, at most `u32::MAX`), the
`subscriptions` and a `StateConfig` with the timer capacity and every partition's own
configuration. All are required. Nothing allocates after construction. `Mailbox::new` takes the
same message capacity if you drive a mailbox yourself.

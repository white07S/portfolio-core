# node

The composition layer of a trading node: its closed message sets, fixed-size turn errors, the
state built from the engines' partitions and the emitters the engines write to. It does no I/O.
The turn that runs the engines, rollback after a failure and the durable form of these values are
not built yet; see [the design](../../../docs/architecture.md#node).

## What you supply

| Trait | You name |
|---|---|
| `Chain` | the engine-owned intent, passed order, cleared order and order command |
| `Partitions` | each engine's state type, a `cache::State` |

Give a proof private fields and no public constructor, so that only the engine that checks an
order can build it. An engine declares a small output trait and names neither this crate nor the
bus; your composition implements that trait for the engine's emitter.

```rust
use cache::{Banks, State};
use journal::{RecordSeq, TurnId};
use node::{Chain, Input, LifecycleInput, Mailbox, NodeState, Partitions, StateConfig};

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

struct Example;
impl Chain for Example {
    type Intent = u64;
    type Passed = ();
    type Cleared = ();
    type Command = ();
}
impl Partitions for Example {
    type Data = Count;
    type Strategy = Count;
    type Risk = Count;
    type Controls = Count;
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

## Messages

`Input`, `Output` and `Message` are closed enums. Values are fixed-size and hold no pointers.
Each envelope (`ReceivedInput`, `OutputEnvelope`, `Delivery`) is at most 512 bytes with at most
16-byte alignment; an engine type that breaks this does not compile. The compiler cannot check
that your engine types hold no heap data: keep them plain.

`TurnError` is a closed `Code` with a `Scope` and the ids to correlate it. `Code::wire_name`
is the stable name under which a code is persisted.

## Configuration

`Mailbox::new(capacity)` is the most messages one turn may append, its input included (at least
1, at most `u32::MAX`). `StateConfig` takes the timer capacity and every partition's own
configuration. All are required. Nothing allocates after construction.

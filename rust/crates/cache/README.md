# cache

Generic committed/working state banks for a synchronous decision kernel. No project or external
dependencies, I/O, locks or runtime. This crate has no stable Rust API yet and is not published
separately; the workspace's version policy applies.

`State` is implemented by the owner of the composed state. It supplies fallible startup
construction and bounded, allocation-free copying into existing storage. Unlike `Clone`, that
contract covers full partitions and removal of old entries. The crate adds no accounting rules
or tables. Heap-backed partition implementations must test their own copy and mutation paths
with an allocation counter; implementing the trait alone does not prove those properties.

`Banks::try_new(&config)` requires explicit state-specific capacities (no default). It constructs
both independent banks or returns the state owner's error. The state owner validates its memory
sizes with checked arithmetic; the kernel budgets both banks plus its other buffers before
starting. A full partition must refuse an operation without growing or evicting another entry.

The kernel alone owns `Banks`, calls `reset` before a turn, and uses `with_working` to split its
composed state into borrowed `Read` and `Write` handles. An engine receives one `Write` for its
own partition and only `Read` handles for other partitions. Handles cannot reset or commit a
bank, and the write handle cannot be cloned. Rust borrowing prevents overlapping mutable views.
The constructors wrap existing borrows; they do not grant access to live state. Keeping the bank
owner and composition closure private to the kernel is the application's responsibility.

`read` observes only committed state. Working calls see earlier changes in the same turn; a
failed turn is discarded with `reset`. After durable commit, `commit` swaps the two banks.
Nothing here writes a journal or decides whether a commit is durable. Both closure APIs prevent
borrowed state from escaping the call. Partition APIs must not expose interior mutation through
read views or share mutable storage between banks.

```rust
use cache::{Banks, Read, State, Write};
use std::convert::Infallible;

struct DecisionState {
    market: [u64; 4],
    strategy: u64,
}

impl State for DecisionState {
    type Config = [u64; 4]; // This example has fixed, inline capacity.
    type Error = Infallible;

    fn try_new(market: &Self::Config) -> Result<Self, Self::Error> {
        Ok(Self { market: *market, strategy: 0 })
    }

    fn copy_from(&mut self, source: &Self) {
        self.market = source.market;
        self.strategy = source.strategy;
    }
}

fn strategy(mut own: Write<'_, u64>, market: Read<'_, [u64; 4]>) {
    *own.get_mut() = market.get().iter().copied().max().unwrap_or(0);
}

let mut banks = Banks::<DecisionState>::try_new(&[10, 20, 30, 40])?;
banks.reset();
banks.with_working(|state| {
    strategy(Write::new(&mut state.strategy), Read::new(&state.market));
});
assert_eq!(banks.read(|state| state.get().strategy), 0);
// Persist the complete turn before installing it:
banks.commit();
assert_eq!(banks.read(|state| state.get().strategy), 40);
# Ok::<(), Infallible>(())
```

Read views cannot mutate:

```compile_fail
use cache::Read;
let value = 0_u64;
let view = Read::new(&value);
*view.get() = 1;
```

Write handles cannot be duplicated:

```compile_fail
use cache::Write;
let mut value = 0_u64;
let write = Write::new(&mut value);
let duplicate = write.clone();
```

Nor can two live write handles alias a partition:

```compile_fail
use cache::Write;
let mut value = 0_u64;
let mut first = Write::new(&mut value);
let mut second = Write::new(&mut value);
*first.get_mut() = 1;
*second.get_mut() = 2;
```

Committed and working borrows cannot escape the kernel call:

```compile_fail
use cache::{Banks, Read, State};
fn escape<S: State>(banks: &Banks<S>) -> Read<'_, S> {
    banks.read(|view| view)
}
```

```compile_fail
use cache::{Banks, State, Write};
fn escape<S: State>(banks: &mut Banks<S>) -> Write<'_, S> {
    banks.with_working(Write::new)
}
```

The 512-byte message budget does not apply to banks or borrowed call arguments. State size is
determined by the configured partitions; this crate introduces no bus envelopes. Handle layout
is pinned in tests as one reference, not a serialization format.

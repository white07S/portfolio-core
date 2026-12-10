//! The production chain's messages carry the engines' proofs, which nothing else makes. A passed
//! order is used once:
//!
//! ```compile_fail,E0599
//! fn twice(order: &risk_engine::PassedOrder) -> node::Passed {
//!     node::Passed::Order(order.clone())
//! }
//! ```
//!
//! and a cleared one cannot be written:
//!
//! ```compile_fail,E0451
//! fn forge(proposal: strategy_engine::Proposal) -> node::Cleared {
//!     node::Cleared::Order(controls_engine::Submitted::Cleared(controls_engine::ClearedOrder {
//!         proposal,
//!         strategy: ids::StrategyTag(1),
//!         generation: 0,
//!         rule_version: 0,
//!         reference_revision: 0,
//!         reduces_exposure: true,
//!         command_deadline: clock::Timestamp::from_unix_nanos(0),
//!         epoch: 0,
//!     }))
//! }
//! ```
//!
//! What must not compile, each beside the valid path it differs from.
//!
//! A proof comes from its engine:
//!
//! ```no_run
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn passed() -> risk::Passed { unimplemented!() }
//! fn main() {
//!     let mut mailbox = Mailbox::<Test>::new(4).unwrap();
//!     controls::clear(passed(), &mut mailbox.controls()).ok();
//! }
//! ```
//!
//! and cannot be built outside it:
//!
//! ```compile_fail,E0451
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn main() {
//!     let _ = risk::Passed { quantity: 1 };
//! }
//! ```
//!
//! nor a cleared order:
//!
//! ```compile_fail,E0451
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn main() {
//!     let _ = controls::Cleared { quantity: 1 };
//! }
//! ```
//!
//! An engine emits through its own emitter:
//!
//! ```
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn main() {
//!     let mut mailbox = Mailbox::<Test>::new(4).unwrap();
//!     mailbox.strategy().intent(strategy::Intent(1)).unwrap();
//! }
//! ```
//!
//! and the strategy's has no way to emit a proof:
//!
//! ```compile_fail,E0599
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn passed() -> risk::Passed { unimplemented!() }
//! fn main() {
//!     let mut mailbox = Mailbox::<Test>::new(4).unwrap();
//!     mailbox.strategy().passed(passed()).unwrap();
//! }
//! ```
//!
//! or a command:
//!
//! ```compile_fail,E0599
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn command() -> engines::execution::Command { unimplemented!() }
//! fn main() {
//!     let mut mailbox = Mailbox::<Test>::new(4).unwrap();
//!     mailbox.strategy().command(command()).unwrap();
//! }
//! ```
//!
//! The bus is private:
//!
//! ```compile_fail,E0616
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn main() {
//!     let mut mailbox = Mailbox::<Test>::new(4).unwrap();
//!     let _ = &mailbox.strategy().queue;
//! }
//! ```
//!
//! One write handle at a time, with views of the rest:
//!
//! ```
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn split(state: &mut NodeState<Test>) {
//!     let (mut own, others) = state.risk();
//!     own.get_mut().0 += others.data.get().0;
//!     state.execution().0.get_mut().0 += 1;
//! }
//! fn main() {}
//! ```
//!
//! A second write handle cannot overlap the first:
//!
//! ```compile_fail,E0499
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn split(state: &mut NodeState<Test>) {
//!     let (mut own, _) = state.risk();
//!     let (mut other, _) = state.execution();
//!     own.get_mut().0 += other.get_mut().0;
//! }
//! fn main() {}
//! ```
//!
//! A view cannot write:
//!
//! ```compile_fail,E0599
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn split(state: &mut NodeState<Test>) {
//!     let (_, others) = state.risk();
//!     others.data.get_mut().0 += 1;
//! }
//! fn main() {}
//! ```
//!
//! A write handle cannot be cloned:
//!
//! ```compile_fail,E0599
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn split(state: &mut NodeState<Test>) {
//!     let (own, _) = state.risk();
//!     let _ = own.clone();
//! }
//! fn main() {}
//! ```
//!
//! The partitions themselves are private:
//!
//! ```compile_fail,E0616
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn split(state: &mut NodeState<Test>) {
//!     state.risk.0 += 1;
//! }
//! fn main() {}
//! ```
//!
//! A chain within the envelope budget has a mailbox:
//!
//! ```
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! struct Small;
//! impl node::Chain for Small {
//!     type Intent = [u8; 64];
//!     type Passed = ();
//!     type Cleared = ();
//!     type Command = ();
//!     fn is_cancel((): &()) -> bool { false }
//!     fn command_id((): &()) -> ids::CommandId { unimplemented!() }
//! }
//! fn main() { Mailbox::<Small>::new(1).unwrap(); }
//! ```
//!
//! one over it does not compile:
//!
//! ```compile_fail,E0080
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! struct Big;
//! impl node::Chain for Big {
//!     type Intent = [u8; 600];
//!     type Passed = ();
//!     type Cleared = ();
//!     type Command = ();
//!     fn is_cancel((): &()) -> bool { false }
//!     fn command_id((): &()) -> ids::CommandId { unimplemented!() }
//! }
//! fn main() { let _ = Mailbox::<Big>::new(1); }
//! ```
//!
//! Controls' partition holds the fault hold:
//!
//! ```
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! struct Parts;
//! impl node::Partitions for Parts {
//!     type Data = engines::Counter;
//!     type Strategy = engines::Counter;
//!     type Risk = engines::Counter;
//!     type Controls = wiring::Holds;
//!     type Execution = engines::Counter;
//!     type Portfolio = engines::Counter;
//! }
//! fn main() {}
//! ```
//!
//! so one with no place for it is not a partition of controls:
//!
//! ```compile_fail,E0277
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! struct Parts;
//! impl node::Partitions for Parts {
//!     type Data = engines::Counter;
//!     type Strategy = engines::Counter;
//!     type Risk = engines::Counter;
//!     type Controls = engines::Counter;
//!     type Execution = engines::Counter;
//!     type Portfolio = engines::Counter;
//! }
//! fn main() {}
//! ```
//!
//! The kernel's partition has its timers:
//!
//! ```
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn held(state: &mut NodeState<Test>) {
//!     let views = state.views();
//!     let _ = &views.kernel.get().timers;
//! }
//! fn main() {}
//! ```
//!
//! and no hold of its own:
//!
//! ```compile_fail,E0609
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{Mailbox, NodeState};
//! fn held(state: &mut NodeState<Test>) {
//!     let views = state.views();
//!     let _ = &views.kernel.get().fault_hold;
//! }
//! fn main() {}
//! ```
//!
//! Only the node makes the [`crate::Books`] of a fill, and one call books one execution:
//!
//! ```
//! use node::Books;
//! use orders::{NewExecution, Order};
//! use portfolio_engine::PortfolioState;
//! fn once(books: Books<'_, PortfolioState>, new: NewExecution<'_>, order: &mut Order) {
//!     let _ = books.apply(new, order);
//! }
//! fn main() {}
//! ```
//!
//! ```compile_fail,E0382
//! use node::Books;
//! use orders::{NewExecution, Order};
//! use portfolio_engine::PortfolioState;
//! fn twice(
//!     books: Books<'_, PortfolioState>,
//!     first: NewExecution<'_>,
//!     second: NewExecution<'_>,
//!     order: &mut Order,
//! ) {
//!     let _ = books.apply(first, order);
//!     let _ = books.apply(second, order);
//! }
//! fn main() {}
//! ```
//!
//! ```compile_fail,E0451
//! fn forge(
//!     books: &mut portfolio_engine::PortfolioState,
//! ) -> node::Books<'_, portfolio_engine::PortfolioState> {
//!     node::Books { books, booked: unimplemented!(), now: unimplemented!() }
//! }
//! fn main() {}
//! ```
//!
//! No one else takes execution's and the portfolio's write handles together:
//!
//! ```compile_fail,E0624
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::NodeState;
//! fn both(state: &mut NodeState<Test>) {
//!     let _ = state.fill();
//! }
//! fn main() {}
//! ```
//!
//! Only the portfolio engine's emitter states accounting facts:
//!
//! ```compile_fail,E0599
//! # mod engines { include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/mod.rs")); }
//! # use engines::{controls, risk, strategy};
//! # mod wiring { use crate::engines; include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engines/wiring.rs")); }
//! # use wiring::Test;
//! # use node::{FeeChange, Mailbox};
//! fn state_a_fee(mailbox: &mut Mailbox<Test>, change: FeeChange) {
//!     mailbox.strategy().fee(change);
//! }
//! fn main() {}
//! ```

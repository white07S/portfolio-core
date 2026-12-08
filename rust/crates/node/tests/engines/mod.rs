// Small test engines. Like real engine crates they name neither the bus nor `node`: each owns
// its proof, with a private field, and the output trait it emits through.

/// The output could not take another value.
#[derive(Debug)]
pub struct Refused;

/// A partition for any test engine.
#[derive(Debug, Default)]
pub struct Counter(pub u32);

impl cache::State for Counter {
    type Config = ();
    type Error = std::convert::Infallible;

    fn try_new((): &()) -> Result<Self, Self::Error> {
        Ok(Self::default())
    }

    fn copy_from(&mut self, source: &Self) {
        self.0 = source.0;
    }
}

pub mod strategy {
    use cache::Write;

    use super::{Counter, Refused};

    #[derive(Debug)]
    pub struct Intent(pub u32);

    pub trait Output {
        fn intent(&mut self, intent: Intent) -> Result<(), Refused>;
    }

    pub fn decide(mut state: Write<'_, Counter>, out: &mut impl Output) -> Result<(), Refused> {
        state.get_mut().0 += 1;
        out.intent(Intent(state.get_mut().0))
    }
}

pub mod risk {
    use cache::Write;

    use super::{Counter, Refused, strategy::Intent};

    /// Built only by [`check`].
    #[derive(Debug)]
    pub struct Passed {
        quantity: u32,
    }

    impl Passed {
        pub fn quantity(&self) -> u32 {
            self.quantity
        }
    }

    pub trait Output {
        fn passed(&mut self, order: Passed) -> Result<(), Refused>;
    }

    pub fn check(
        intent: Intent,
        mut state: Write<'_, Counter>,
        out: &mut impl Output,
    ) -> Result<(), Refused> {
        state.get_mut().0 += intent.0;
        out.passed(Passed { quantity: intent.0 })
    }
}

pub mod controls {
    use super::{Refused, risk::Passed};

    /// Built only by [`clear`], from a passed order.
    #[derive(Debug)]
    pub struct Cleared {
        quantity: u32,
    }

    impl Cleared {
        pub fn quantity(&self) -> u32 {
            self.quantity
        }
    }

    pub trait Output {
        fn cleared(&mut self, order: Cleared) -> Result<(), Refused>;
    }

    pub fn clear(order: Passed, out: &mut impl Output) -> Result<(), Refused> {
        out.cleared(Cleared {
            quantity: order.quantity(),
        })
    }
}

pub mod execution {
    use cache::Write;

    use super::{Counter, Refused, controls::Cleared};

    /// An opaque order command.
    #[derive(Debug)]
    pub struct Command {
        quantity: u32,
    }

    impl Command {
        pub fn quantity(&self) -> u32 {
            self.quantity
        }
    }

    pub trait Output {
        fn command(&mut self, command: Command) -> Result<(), Refused>;
    }

    /// A command of quantity zero stands for a cancel, which needs no proof.
    #[allow(dead_code, reason = "not every test that includes these engines cancels")]
    pub fn cancel(out: &mut impl Output) -> Result<(), Refused> {
        out.command(Command { quantity: 0 })
    }

    pub fn place(
        order: Cleared,
        mut state: Write<'_, Counter>,
        out: &mut impl Output,
    ) -> Result<(), Refused> {
        state.get_mut().0 += 1;
        out.command(Command {
            quantity: order.quantity(),
        })
    }
}

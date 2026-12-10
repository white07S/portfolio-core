//! A moving-average crossover on closed bars, long or flat in one instrument.

use std::io::Write;

use clock::Timestamp;
use contracts::OrderSide;
use data_engine::Value;
use ids::{ClientOrderId, ExecutionPhase, InstrumentId, PhaseId, SessionId};
use money::arithmetic::{exact_add, exact_mul};
use money::{Price, Quantity};
use orders::{Scope, Status};
use rust_decimal::Decimal;
use strategy_engine::{
    Context, Emitter, Event, Output, Proposal, RegistrationSettings, Strategy, StrategyFault,
};

/// A registration that [`MovingAverageCrossover`] cannot run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParameterError {
    #[error("the parameter {0} is missing or not valid")]
    Parameter(&'static str),
    #[error("the parameter {0} is not one of this strategy's")]
    Unknown(String),
    #[error("capacity.state_bytes must be at least {needed}")]
    State { needed: usize },
    #[error("the registration does not list the account and instrument of the parameters")]
    Scope,
}

/// The offsets of the state: the number of orders placed, the close time of the last bar taken,
/// the number of closes held, where the next one goes, and how the means last compared. The
/// window of `slow` closes follows.
const PLACED: usize = 0;
const LAST: usize = 8;
const HELD: usize = 16;
const NEXT: usize = 18;
const RELATION: usize = 20;
const WINDOW: usize = 24;
const CLOSE: usize = 16;

/// [`RELATION`] before the window has been full once is zero.
const NOT_ABOVE: u8 = 1;
const ABOVE: u8 = 2;

#[derive(Debug, Clone, Copy)]
struct Parameters {
    fast: u16,
    slow: u16,
    account: Scope,
    instrument: InstrumentId,
    quantity: Quantity,
    phase: PhaseId,
    /// Nanoseconds.
    order_ttl: i64,
}

impl Parameters {
    fn parse<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Result<Self, ParameterError> {
        fn read<T>(
            value: Option<&str>,
            name: &'static str,
            parse: impl FnOnce(&str) -> Option<T>,
        ) -> Result<T, ParameterError> {
            value.and_then(parse).ok_or(ParameterError::Parameter(name))
        }
        let number = |name: &'static str| read(get(name), name, |text| text.parse::<u64>().ok());
        let window = |name: &'static str| read(get(name), name, |text| text.parse::<u16>().ok());
        let venue = get("venue").ok_or(ParameterError::Parameter("venue"))?;
        let account = read(get("account"), "account", |account| {
            Scope::new(venue, account).ok()
        })?;
        let instrument = read(get("instrument"), "instrument", |text| {
            InstrumentId::new(text).ok()
        })?;
        let quantity = read(get("quantity"), "quantity", |text| {
            Quantity::from_decimal(Decimal::from_str_exact(text).ok()?).ok()
        })?;
        let (fast, slow) = (window("fast")?, window("slow")?);
        if fast == 0 {
            return Err(ParameterError::Parameter("fast"));
        }
        if slow <= fast {
            return Err(ParameterError::Parameter("slow"));
        }
        let order_ttl = read(get("order_ttl"), "order_ttl", |text| {
            text.parse::<i64>().ok().filter(|ttl| *ttl > 0)
        })?;
        Ok(Self {
            fast,
            slow,
            account,
            instrument,
            quantity,
            phase: PhaseId {
                session: SessionId::new(number("session")?),
                occurrence: number("occurrence")?,
                phase: ExecutionPhase::Continuous,
            },
            order_ttl,
        })
    }

    fn state_bytes(&self) -> usize {
        usize::from(self.slow)
            .saturating_mul(CLOSE)
            .saturating_add(WINDOW)
    }
}

/// Buys when the mean of the last `fast` closes rises above the mean of the last `slow`, and
/// sells what it holds while that mean is below. See the crate's documentation for the rules and
/// the parameters.
#[derive(Debug, Clone, Copy, Default)]
pub struct MovingAverageCrossover;

impl MovingAverageCrossover {
    /// The name a registration of this strategy uses.
    pub const IMPLEMENTATION: &'static str = "moving_average_crossover";
    pub const VERSION: u32 = 1;
    pub const STATE_SCHEMA_VERSION: u32 = 1;
    /// The names of the parameters a registration gives, all of them required.
    pub const PARAMETERS: [&'static str; 9] = [
        "venue",
        "account",
        "instrument",
        "fast",
        "slow",
        "quantity",
        "session",
        "occurrence",
        "order_ttl",
    ];

    /// Checks a registration at start-up, so that a mistake in it does not first show as a
    /// fault of a running node.
    ///
    /// # Errors
    /// The first parameter, capacity or scope that does not fit.
    pub fn check(registration: &RegistrationSettings) -> Result<(), ParameterError> {
        if let Some(name) = registration
            .parameters
            .keys()
            .find(|name| !Self::PARAMETERS.contains(&name.as_str()))
        {
            return Err(ParameterError::Unknown(name.clone()));
        }
        let parameters = Parameters::parse(|name| registration.parameters.get(name).map(String::as_str))?;
        let needed = parameters.state_bytes();
        if (registration.capacity.state_bytes as usize) < needed {
            return Err(ParameterError::State { needed });
        }
        let account = parameters.account;
        let listed = registration
            .accounts
            .iter()
            .any(|given| Scope::new(&given.venue, &given.account).is_ok_and(|scope| scope == account));
        let traded = registration
            .instruments
            .iter()
            .any(|given| given == parameters.instrument.as_str());
        if listed && traded {
            Ok(())
        } else {
            Err(ParameterError::Scope)
        }
    }
}

fn field<const N: usize>(state: &[u8], at: usize) -> Result<[u8; N], StrategyFault> {
    state
        .get(at..)
        .and_then(|rest| rest.first_chunk::<N>())
        .copied()
        .ok_or(StrategyFault)
}

fn put(state: &mut [u8], at: usize, bytes: &[u8]) -> Result<(), StrategyFault> {
    at.checked_add(bytes.len())
        .and_then(|end| state.get_mut(at..end))
        .ok_or(StrategyFault)?
        .copy_from_slice(bytes);
    Ok(())
}

fn slot(index: usize) -> Result<usize, StrategyFault> {
    index
        .checked_mul(CLOSE)
        .and_then(|at| at.checked_add(WINDOW))
        .ok_or(StrategyFault)
}

/// Adds `close` to the window, and gives the sums of the last `fast` and `slow` closes once
/// there are `slow` of them.
fn push(
    state: &mut [u8],
    parameters: &Parameters,
    close: Price,
) -> Result<Option<(Decimal, Decimal)>, StrategyFault> {
    let (fast, slow) = (usize::from(parameters.fast), usize::from(parameters.slow));
    let next = usize::from(u16::from_le_bytes(field(state, NEXT)?));
    put(state, slot(next)?, &close.to_decimal().serialize())?;
    let held = u16::from_le_bytes(field(state, HELD)?)
        .saturating_add(1)
        .min(parameters.slow);
    put(state, HELD, &held.to_le_bytes())?;
    let after = next.saturating_add(1).checked_rem(slow).ok_or(StrategyFault)?;
    put(
        state,
        NEXT,
        &u16::try_from(after).map_err(|_| StrategyFault)?.to_le_bytes(),
    )?;
    if usize::from(held) < slow {
        return Ok(None);
    }
    let (mut short, mut long) = (Decimal::ZERO, Decimal::ZERO);
    // From the newest close back.
    for age in 0..slow {
        let index = next
            .saturating_add(slow)
            .saturating_sub(age)
            .checked_rem(slow)
            .ok_or(StrategyFault)?;
        let value = Decimal::deserialize(field(state, slot(index)?)?);
        long = exact_add(long, value).map_err(|_| StrategyFault)?;
        if age < fast {
            short = exact_add(short, value).map_err(|_| StrategyFault)?;
        }
    }
    Ok(Some((short, long)))
}

/// `ma-<tag>-<number>`, written without allocating.
fn order_id(tag: u16, number: u64) -> Result<ClientOrderId, StrategyFault> {
    let mut buffer = [0_u8; 32];
    let mut rest = buffer.as_mut_slice();
    write!(rest, "ma-{tag}-{number}").map_err(|_| StrategyFault)?;
    let left = rest.len();
    let written = buffer
        .len()
        .checked_sub(left)
        .and_then(|len| buffer.get(..len))
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .ok_or(StrategyFault)?;
    ClientOrderId::new(written).map_err(|_| StrategyFault)
}

impl Strategy for MovingAverageCrossover {
    fn on_event<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let Event::Observation(admitted) = context.event else {
            return Ok(());
        };
        let Value::Bar(bar, _) = admitted.observation.value else {
            return Ok(());
        };
        let parameters = Parameters::parse(|name| context.parameters.get(name)).map_err(|_| StrategyFault)?;
        if bar.header.instrument != parameters.instrument {
            return Ok(());
        }
        // A bar that closes no later than the last one taken, such as a correction, is not a
        // new close.
        let closed = bar.header.event_time.unix_nanos();
        let held = u16::from_le_bytes(field(state, HELD)?);
        if held > 0 && closed <= i64::from_le_bytes(field(state, LAST)?) {
            return Ok(());
        }
        put(state, LAST, &closed.to_le_bytes())?;
        let Some((short, long)) = push(state, &parameters, bar.close)? else {
            return Ok(());
        };
        // short / fast against long / slow, without dividing.
        let short = exact_mul(short, Decimal::from(parameters.slow)).map_err(|_| StrategyFault)?;
        let long = exact_mul(long, Decimal::from(parameters.fast)).map_err(|_| StrategyFault)?;
        let [before] = field(state, RELATION)?;
        put(state, RELATION, &[if short > long { ABOVE } else { NOT_ABOVE }])?;

        // One order at a time: nothing is decided while one is open.
        let open = context.orders.iter().any(|order| match order.status() {
            Status::WaitingForApproval | Status::PendingNew | Status::Working | Status::PartiallyFilled => {
                true
            }
            Status::Filled | Status::Cancelled | Status::Rejected | Status::NeverSent => false,
        });
        if open {
            return Ok(());
        }
        let position = context
            .accounts
            .book(&parameters.account)
            .and_then(|book| book.position(&parameters.instrument))
            .map_or(Decimal::ZERO, |position| position.quantity());
        let (side, quantity) = if position.is_zero() && before == NOT_ABOVE && short > long {
            (OrderSide::Buy, parameters.quantity)
        } else if position > Decimal::ZERO && short < long {
            let held = Quantity::from_decimal(position).map_err(|_| StrategyFault)?;
            (OrderSide::Sell, held)
        } else {
            return Ok(());
        };
        let number = u64::from_le_bytes(field(state, PLACED)?)
            .checked_add(1)
            .ok_or(StrategyFault)?;
        put(state, PLACED, &number.to_le_bytes())?;
        let deadline = context
            .now
            .unix_nanos()
            .checked_add(parameters.order_ttl)
            .map(Timestamp::from_unix_nanos)
            .ok_or(StrategyFault)?;
        out.place(Proposal {
            client_order_id: order_id(context.tag.0, number)?,
            account: parameters.account,
            instrument: parameters.instrument,
            side,
            quantity,
            limit: bar.close,
            phase: parameters.phase,
            deadline,
        })?;
        Ok(())
    }
}

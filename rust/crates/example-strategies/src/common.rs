//! What the example strategies share: the order they place, the checks of a registration and a
//! rolling window of values in the strategy's state.

use std::io::Write;

use clock::Timestamp;
use contracts::OrderSide;
use ids::{ClientOrderId, ExecutionPhase, InstrumentId, PhaseId, SessionId};
use money::arithmetic::exact_add;
use money::{Price, Quantity};
use orders::{Scope, Status};
use rust_decimal::Decimal;
use strategy_engine::{Context, Emitter, Output, Proposal, RegistrationSettings, StrategyFault};

/// A registration that an example strategy cannot run.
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

/// The parameter `name`, as `parse` reads it.
pub(crate) fn read<T>(
    value: Option<&str>,
    name: &'static str,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Result<T, ParameterError> {
    value.and_then(parse).ok_or(ParameterError::Parameter(name))
}

/// Where the state keeps the number of orders placed.
const PLACED: usize = 0;

/// What every example strategy trades, and how its orders are placed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target {
    pub(crate) account: Scope,
    pub(crate) instrument: InstrumentId,
    /// What to buy.
    pub(crate) quantity: Quantity,
    phase: PhaseId,
    /// Nanoseconds.
    order_ttl: i64,
}

impl Target {
    pub(crate) fn parse<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Result<Self, ParameterError> {
        let number = |name: &'static str| read(get(name), name, |text| text.parse::<u64>().ok());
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
        let order_ttl = read(get("order_ttl"), "order_ttl", |text| {
            text.parse::<i64>().ok().filter(|ttl| *ttl > 0)
        })?;
        Ok(Self {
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

    /// What the account holds of the instrument.
    pub(crate) fn position(&self, context: &Context<'_>) -> Decimal {
        context
            .accounts
            .book(&self.account)
            .and_then(|book| book.position(&self.instrument))
            .map_or(Decimal::ZERO, |position| position.quantity())
    }

    /// Places a limit order with the id `<prefix>-<tag>-<number>`, counting it in the state.
    pub(crate) fn place<O: Output>(
        &self,
        context: &Context<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
        prefix: &str,
        (side, quantity, limit): (OrderSide, Quantity, Price),
    ) -> Result<(), StrategyFault> {
        let number = u64::from_le_bytes(field(state, PLACED)?)
            .checked_add(1)
            .ok_or(StrategyFault)?;
        put(state, PLACED, &number.to_le_bytes())?;
        let deadline = context
            .now
            .unix_nanos()
            .checked_add(self.order_ttl)
            .map(Timestamp::from_unix_nanos)
            .ok_or(StrategyFault)?;
        out.place(Proposal {
            client_order_id: order_id(prefix, context.tag.0, number)?,
            account: self.account,
            instrument: self.instrument,
            side,
            quantity,
            limit,
            phase: self.phase,
            deadline,
        })?;
        Ok(())
    }
}

/// Whether one of the strategy's orders may still fill.
pub(crate) fn has_open_order(context: &Context<'_>) -> bool {
    context.orders.iter().any(|order| match order.status() {
        Status::WaitingForApproval | Status::PendingNew | Status::Working | Status::PartiallyFilled => true,
        Status::Filled | Status::Cancelled | Status::Rejected | Status::NeverSent => false,
    })
}

/// Checks that a registration names only `names`, has room for `needed` state bytes and lists
/// what `target` trades.
pub(crate) fn check_registration(
    registration: &RegistrationSettings,
    names: &[&str],
    parse: impl FnOnce() -> Result<(Target, usize), ParameterError>,
) -> Result<(), ParameterError> {
    if let Some(name) = registration
        .parameters
        .keys()
        .find(|name| !names.contains(&name.as_str()))
    {
        return Err(ParameterError::Unknown(name.clone()));
    }
    let (target, needed) = parse()?;
    if (registration.capacity.state_bytes as usize) < needed {
        return Err(ParameterError::State { needed });
    }
    let listed = registration
        .accounts
        .iter()
        .any(|given| Scope::new(&given.venue, &given.account).is_ok_and(|scope| scope == target.account));
    let traded = registration
        .instruments
        .iter()
        .any(|given| given == target.instrument.as_str());
    if listed && traded {
        Ok(())
    } else {
        Err(ParameterError::Scope)
    }
}

pub(crate) fn field<const N: usize>(state: &[u8], at: usize) -> Result<[u8; N], StrategyFault> {
    state
        .get(at..)
        .and_then(|rest| rest.first_chunk::<N>())
        .copied()
        .ok_or(StrategyFault)
}

pub(crate) fn put(state: &mut [u8], at: usize, bytes: &[u8]) -> Result<(), StrategyFault> {
    at.checked_add(bytes.len())
        .and_then(|end| state.get_mut(at..end))
        .ok_or(StrategyFault)?
        .copy_from_slice(bytes);
    Ok(())
}

/// The last `len` values pushed, kept in the state from `at`: the number held, where the next
/// one goes, four spare bytes and then the values.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Window {
    pub(crate) at: usize,
    pub(crate) len: u16,
}

const NEXT: usize = 2;
const VALUES: usize = 8;
const VALUE: usize = 16;

impl Window {
    /// The state bytes up to the end of the window.
    pub(crate) fn end(self) -> usize {
        usize::from(self.len)
            .saturating_mul(VALUE)
            .saturating_add(VALUES)
            .saturating_add(self.at)
    }

    pub(crate) fn held(self, state: &[u8]) -> Result<u16, StrategyFault> {
        Ok(u16::from_le_bytes(field(state, self.at)?))
    }

    fn slot(self, index: usize) -> Result<usize, StrategyFault> {
        index
            .checked_mul(VALUE)
            .and_then(|at| at.checked_add(VALUES))
            .and_then(|at| at.checked_add(self.at))
            .ok_or(StrategyFault)
    }

    fn next(self, state: &[u8]) -> Result<usize, StrategyFault> {
        let at = self.at.checked_add(NEXT).ok_or(StrategyFault)?;
        Ok(usize::from(u16::from_le_bytes(field(state, at)?)))
    }

    /// Adds `value`, dropping the oldest of a full window, and says whether it is now full.
    pub(crate) fn push(self, state: &mut [u8], value: Decimal) -> Result<bool, StrategyFault> {
        let next = self.next(state)?;
        put(state, self.slot(next)?, &value.serialize())?;
        let held = self.held(state)?.saturating_add(1).min(self.len);
        put(state, self.at, &held.to_le_bytes())?;
        let after = next
            .saturating_add(1)
            .checked_rem(usize::from(self.len))
            .ok_or(StrategyFault)?;
        put(
            state,
            self.at.checked_add(NEXT).ok_or(StrategyFault)?,
            &u16::try_from(after).map_err(|_| StrategyFault)?.to_le_bytes(),
        )?;
        Ok(held == self.len)
    }

    /// The sum of the newest `count` values of a full window.
    pub(crate) fn sum(self, state: &[u8], count: u16) -> Result<Decimal, StrategyFault> {
        let len = usize::from(self.len);
        let next = self.next(state)?;
        let mut sum = Decimal::ZERO;
        // From the newest value back.
        for age in 1..=usize::from(count) {
            let index = next
                .saturating_add(len)
                .saturating_sub(age)
                .checked_rem(len)
                .ok_or(StrategyFault)?;
            let value = Decimal::deserialize(field(state, self.slot(index)?)?);
            sum = exact_add(sum, value).map_err(|_| StrategyFault)?;
        }
        Ok(sum)
    }
}

/// `<prefix>-<tag>-<number>`, written without allocating.
fn order_id(prefix: &str, tag: u16, number: u64) -> Result<ClientOrderId, StrategyFault> {
    let mut buffer = [0_u8; 32];
    let mut rest = buffer.as_mut_slice();
    write!(rest, "{prefix}-{tag}-{number}").map_err(|_| StrategyFault)?;
    let left = rest.len();
    let written = buffer
        .len()
        .checked_sub(left)
        .and_then(|len| buffer.get(..len))
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .ok_or(StrategyFault)?;
    ClientOrderId::new(written).map_err(|_| StrategyFault)
}

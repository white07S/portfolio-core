//! The built-in comparison of the bars of two sources.
//!
//! Its state is a cursor over the expected closes and a fixed table of pairs that have a bar and
//! are not yet behind the cursor, encoded in the detector's bytes of the partition.

use std::time::Duration;

use clock::Timestamp;
use data_engine::{Admitted, BarInterval, Defects, StreamKey, StreamKind, Value};
use ids::InstrumentId;
use market_data::{Bar, SourceTag};
use money::Price;
use risk_engine::RiskScope;
use rust_decimal::Decimal;
use timers::BarSchedule;

use crate::detector::{Context, Detector, DetectorFault, Fact, Finding, Findings, Outcome, Severity};
use crate::hold::Restriction;

/// The implementation name the built-in comparison is registered by.
pub const CROSS_SOURCE: &str = "cross_source_price";
/// Its implementation and state schema version.
const VERSION: u32 = 1;
/// The finding reason: two usable values further apart than the threshold.
pub const SOURCE_DIVERGENCE: u16 = 1;
/// The finding reason: a value that was not usable by the deadline.
pub const SOURCE_MISSING: u16 = 2;

/// Which price of a bar is compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarField {
    Open,
    High,
    Low,
    Close,
}

impl BarField {
    fn of(self, bar: &Bar) -> Price {
        match self {
            Self::Open => bar.open,
            Self::High => bar.high,
            Self::Low => bar.low,
            Self::Close => bar.close,
        }
    }
}

/// The parameters of one comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PriceComparison {
    /// Two distinct sources of bars of the instrument and interval.
    pub sources: [SourceTag; 2],
    pub instrument: InstrumentId,
    pub bar_interval: BarInterval,
    pub field: BarField,
    /// A distance above this is a divergence; one equal to it passes. Not negative.
    pub threshold: Price,
    /// How long after the expected close a bar may still arrive.
    pub grace: Duration,
    /// The most pairs that can wait at once; positive. One more fails the turn.
    pub pending: usize,
}

/// What a finding of the comparison was about. The instrument is the finding's scope, the values
/// are its observed ones, in the order of `sources`, and the threshold is its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comparison {
    pub sources: [SourceTag; 2],
    pub bar_interval: BarInterval,
    pub field: BarField,
    /// The expected close both bars are compared at.
    pub close_time: Timestamp,
    /// The defects each bar was admitted with; none for a bar that did not arrive.
    pub quality: [Defects; 2],
    pub deadline: Timestamp,
}

/// Whether it has started, the next close to settle and the latest close that failed.
const HEADER: usize = 1 + 8 + 8;
/// Flags, close, then each side's defects and value.
const PAIR: usize = 1 + 8 + 2 * (1 + 16);
const USED: u8 = 1;
const JUDGED: u8 = 2;
const PRESENT: [u8; 2] = [4, 8];
/// No expected close is left.
const NO_CLOSE: Timestamp = Timestamp::from_unix_nanos(i64::MAX);

impl PriceComparison {
    pub(crate) fn is_valid(&self) -> bool {
        let [first, second] = self.sources;
        first != second
            && !self.threshold.to_decimal().is_sign_negative()
            && self.pending > 0
            && i64::try_from(self.grace.as_nanos()).is_ok()
    }

    /// The bytes of state the pending pairs need.
    pub(crate) fn state_bytes(&self) -> Option<usize> {
        self.pending.checked_mul(PAIR)?.checked_add(HEADER)
    }
}

#[derive(Debug, Clone, Copy)]
struct Pair {
    close: Timestamp,
    judged: bool,
    /// Each side's value and the defects it was admitted with.
    sides: [Option<(Price, Defects)>; 2],
}

impl Pair {
    fn empty(close: Timestamp) -> Self {
        Self {
            close,
            judged: false,
            sides: [None, None],
        }
    }

    /// Both values, if each arrived without a defect.
    fn usable(&self) -> Option<[Price; 2]> {
        match self.sides {
            [Some((first, a)), Some((second, b))] if a.is_empty() && b.is_empty() => Some([first, second]),
            _ => None,
        }
    }

    /// `Ok(None)` for a free slot.
    fn decode(bytes: &[u8]) -> Result<Option<Self>, DetectorFault> {
        let (&flags, rest) = bytes.split_first().ok_or(DetectorFault)?;
        if flags & USED == 0 {
            return Ok(None);
        }
        let (close, mut rest) = rest.split_first_chunk::<8>().ok_or(DetectorFault)?;
        let mut sides = [None, None];
        for (side, present) in sides.iter_mut().zip(PRESENT) {
            let (&bits, tail) = rest.split_first().ok_or(DetectorFault)?;
            let (value, tail) = tail.split_first_chunk::<16>().ok_or(DetectorFault)?;
            rest = tail;
            if flags & present != 0 {
                let value = Price::from_decimal(Decimal::deserialize(*value)).map_err(|_| DetectorFault)?;
                *side = Some((value, Defects::from_bits(bits).ok_or(DetectorFault)?));
            }
        }
        Ok(Some(Self {
            close: Timestamp::from_unix_nanos(i64::from_le_bytes(*close)),
            judged: flags & JUDGED != 0,
            sides,
        }))
    }

    fn encode(&self, bytes: &mut [u8]) -> Result<(), DetectorFault> {
        let (flags, rest) = bytes.split_first_mut().ok_or(DetectorFault)?;
        *flags = if self.judged { USED | JUDGED } else { USED };
        let (close, mut rest) = rest.split_first_chunk_mut::<8>().ok_or(DetectorFault)?;
        *close = self.close.unix_nanos().to_le_bytes();
        for (side, present) in self.sides.iter().zip(PRESENT) {
            let (bits, tail) = rest.split_first_mut().ok_or(DetectorFault)?;
            let (value, tail) = tail.split_first_chunk_mut::<16>().ok_or(DetectorFault)?;
            rest = tail;
            if let Some((price, defects)) = side {
                *flags |= present;
                *bits = defects.bits();
                *value = price.to_decimal().serialize();
            }
        }
        Ok(())
    }
}

/// The detector's bytes: the cursor and the pair slots.
struct Table<'a> {
    header: &'a mut [u8; HEADER],
    slots: &'a mut [u8],
}

impl<'a> Table<'a> {
    fn new(state: &'a mut [u8]) -> Result<Self, DetectorFault> {
        let (header, slots) = state.split_first_chunk_mut::<HEADER>().ok_or(DetectorFault)?;
        Ok(Self { header, slots })
    }

    fn time(&self, at: usize) -> Result<Timestamp, DetectorFault> {
        let bytes = self.header.get(at..).and_then(|rest| rest.first_chunk::<8>());
        Ok(Timestamp::from_unix_nanos(i64::from_le_bytes(
            *bytes.ok_or(DetectorFault)?,
        )))
    }

    fn set_time(&mut self, at: usize, time: Timestamp) -> Result<(), DetectorFault> {
        let bytes = self
            .header
            .get_mut(at..)
            .and_then(|rest| rest.first_chunk_mut::<8>());
        *bytes.ok_or(DetectorFault)? = time.unix_nanos().to_le_bytes();
        Ok(())
    }

    fn cursor(&self) -> Result<Timestamp, DetectorFault> {
        self.time(1)
    }

    fn set_cursor(&mut self, close: Timestamp) -> Result<(), DetectorFault> {
        self.set_time(1, close)
    }

    fn failed(&self) -> Result<Timestamp, DetectorFault> {
        self.time(9)
    }

    fn set_failed(&mut self, close: Timestamp) -> Result<(), DetectorFault> {
        self.set_time(9, close)
    }

    /// At the first run: start at the first close whose deadline has not passed.
    fn start(&mut self, bars: &BarSchedule, grace: Duration, now: Timestamp) -> Result<(), DetectorFault> {
        let started = self.header.first_mut().ok_or(DetectorFault)?;
        if *started != 0 {
            return Ok(());
        }
        *started = 1;
        let intervals = bars.intervals();
        let first = intervals.partition_point(|bar| bar.end.plus(grace) < now);
        self.set_cursor(intervals.get(first).map_or(NO_CLOSE, |bar| bar.end))?;
        self.set_failed(Timestamp::from_unix_nanos(i64::MIN))
    }

    /// The pair of `close` and its slot.
    fn find(&self, close: Timestamp) -> Result<Option<(usize, Pair)>, DetectorFault> {
        for (at, bytes) in self.slots.chunks_exact(PAIR).enumerate() {
            if let Some(pair) = Pair::decode(bytes)?
                && pair.close == close
            {
                return Ok(Some((at, pair)));
            }
        }
        Ok(None)
    }

    /// A slot for a pair that has none. A full table fails the turn: no comparison is dropped.
    fn free(&self) -> Result<usize, DetectorFault> {
        self.slots
            .chunks_exact(PAIR)
            .position(|bytes| bytes.first().is_some_and(|flags| flags & USED == 0))
            .ok_or(DetectorFault)
    }

    fn slot(&mut self, at: usize) -> Result<&mut [u8], DetectorFault> {
        self.slots.chunks_exact_mut(PAIR).nth(at).ok_or(DetectorFault)
    }

    fn clear(&mut self, at: usize) -> Result<(), DetectorFault> {
        self.slot(at)?.fill(0);
        Ok(())
    }
}

/// The detector for one [`PriceComparison`].
#[derive(Debug)]
pub(crate) struct CrossSource {
    comparison: PriceComparison,
    restriction: Restriction,
}

impl CrossSource {
    pub(crate) fn new(comparison: PriceComparison, restriction: Restriction) -> Self {
        Self {
            comparison,
            restriction,
        }
    }

    /// Both streams must share a schedule and a price grid. An explicit step identifies
    /// a computed series even if it happens to equal the instrument's current tick.
    fn bars<'a>(&self, context: &Context<'a>) -> Result<&'a BarSchedule, DetectorFault> {
        let [first, second] = self.comparison.sources.map(|source| {
            let key = StreamKey {
                source,
                instrument: self.comparison.instrument,
                kind: StreamKind::Bar(self.comparison.bar_interval),
            };
            let stream = context.data.stream(&key)?;
            Some((context.data.expected_bars(&key)?, stream.bar_price_step))
        });
        let ((bars, step), (other, other_step)) = first.zip(second).ok_or(DetectorFault)?;
        (bars.id() == other.id() && step == other_step)
            .then_some(bars)
            .ok_or(DetectorFault)
    }

    /// The side `admitted` is of, with its close and value, if it is one of the compared bars.
    fn side(&self, admitted: &Admitted) -> Option<(usize, Timestamp, Price)> {
        let Value::Bar(bar, interval) = admitted.observation.value else {
            return None;
        };
        if interval != self.comparison.bar_interval || bar.header.instrument != self.comparison.instrument {
            return None;
        }
        let side = self
            .comparison
            .sources
            .iter()
            .position(|source| *source == bar.header.source)?;
        Some((side, bar.header.event_time, self.comparison.field.of(&bar)))
    }

    /// Judges and passes every close whose deadline is before `now`, or also at `now`, as far as
    /// the findings have room beyond `reserve`; the timer comes back at once for the rest.
    fn settle(
        &self,
        table: &mut Table<'_>,
        bars: &BarSchedule,
        now: Timestamp,
        include_now: bool,
        reserve: usize,
        out: &mut Findings<'_>,
    ) -> Result<(), DetectorFault> {
        loop {
            let close = table.cursor()?;
            if close == NO_CLOSE {
                return Ok(());
            }
            let found = table.find(close)?;
            if !found.is_some_and(|(_, pair)| pair.judged) {
                let deadline = close.plus(self.comparison.grace);
                let due = deadline < now || (include_now && deadline == now);
                // A pair still unjudged here lacks a usable value, which is one finding.
                if !due || out.remaining() <= reserve {
                    return Ok(());
                }
                let pair = found.map_or_else(|| Pair::empty(close), |(_, pair)| pair);
                self.judge(table, &pair, out)?;
            }
            if let Some((at, _)) = found {
                table.clear(at)?;
            }
            let intervals = bars.intervals();
            let next = intervals.partition_point(|bar| bar.end <= close);
            table.set_cursor(intervals.get(next).map_or(NO_CLOSE, |bar| bar.end))?;
        }
    }

    fn judge(&self, table: &mut Table<'_>, pair: &Pair, out: &mut Findings<'_>) -> Result<(), DetectorFault> {
        let comparison = &self.comparison;
        let scope = RiskScope::Instrument(comparison.instrument);
        let limit = comparison.threshold.to_decimal();
        let reason = match pair.usable() {
            // The difference of two prices is exact in a decimal.
            Some([first, second]) => first
                .to_decimal()
                .checked_sub(second.to_decimal())
                .map(|difference| (difference.abs() > limit).then_some(SOURCE_DIVERGENCE))
                .ok_or(DetectorFault)?,
            None => Some(SOURCE_MISSING),
        };
        let Some(reason) = reason else {
            // A pass says nothing about a later close that failed.
            if pair.close >= table.failed()? {
                for reason in [SOURCE_DIVERGENCE, SOURCE_MISSING] {
                    out.push(Outcome::ConditionCleared { scope, reason })?;
                }
            }
            return Ok(());
        };
        table.set_failed(table.failed()?.max(pair.close))?;
        out.push(Outcome::Found(Finding {
            scope,
            severity: Severity::Critical,
            reason,
            restriction: self.restriction,
            observed: pair.sides.map(|side| side.map(|(price, _)| price.to_decimal())),
            limit: Some(limit),
            comparison: Some(Comparison {
                sources: comparison.sources,
                bar_interval: comparison.bar_interval,
                field: comparison.field,
                close_time: pair.close,
                quality: pair
                    .sides
                    .map(|side| side.map_or(Defects::NONE, |(_, defects)| defects)),
                deadline: pair.close.plus(comparison.grace),
            }),
        }))
    }
}

impl Detector for CrossSource {
    fn name(&self) -> &str {
        CROSS_SOURCE
    }

    fn version(&self) -> u32 {
        VERSION
    }

    fn evaluate(
        &self,
        context: &Context<'_>,
        fact: Fact<'_>,
        state: &mut [u8],
        out: &mut Findings<'_>,
    ) -> Result<(), DetectorFault> {
        let bars = self.bars(context)?;
        let mut table = Table::new(state)?;
        table.start(bars, self.comparison.grace, context.now)?;
        let admitted = match fact {
            Fact::Timer { .. } => return self.settle(&mut table, bars, context.now, true, 0, out),
            Fact::Data(admitted) => admitted,
            Fact::Quality(_) | Fact::Accounting(_) | Fact::Order(_) | Fact::Control(_) => return Ok(()),
        };
        let Some((side, close, price)) = self.side(admitted) else {
            return Ok(());
        };
        // A bar after its deadline is not usable, even while its close still waits to be settled.
        // At the deadline itself the order of the inputs decides, and this bar came first.
        if close.plus(self.comparison.grace) < context.now {
            return self.settle(&mut table, bars, context.now, false, 0, out);
        }
        let found = table.find(close)?;
        let mut pair = found.map_or_else(|| Pair::empty(close), |(_, pair)| pair);
        if let Some(slot) = pair.sides.get_mut(side) {
            *slot = Some((price, admitted.defects));
        }
        // A completed pair is judged now, so older closes leave it room for the two outcomes of
        // a pass.
        let completes = !pair.judged && pair.usable().is_some();
        let reserve = if completes { 2 } else { 0 };
        self.settle(&mut table, bars, context.now, false, reserve, out)?;
        let cursor = table.cursor()?;
        if cursor == NO_CLOSE || close < cursor || pair.judged {
            return Ok(());
        }
        let at = match found {
            Some((at, _)) => at,
            None => table.free()?,
        };
        if completes {
            self.judge(&mut table, &pair, out)?;
            pair.judged = true;
        }
        pair.encode(table.slot(at)?)?;
        // A judged pair at the cursor is done with.
        self.settle(&mut table, bars, context.now, false, 0, out)
    }

    fn deadline(&self, context: &Context<'_>, state: &mut [u8]) -> Result<Option<Timestamp>, DetectorFault> {
        let bars = self.bars(context)?;
        let mut table = Table::new(state)?;
        table.start(bars, self.comparison.grace, context.now)?;
        let close = table.cursor()?;
        Ok((close != NO_CLOSE).then(|| close.plus(self.comparison.grace).max(context.now)))
    }
}

//! The data partition: each configured stream's cursor, quality and latest observation, and the
//! selected revision of each instrument.

use std::sync::Arc;

use clock::Timestamp;
use ids::InstrumentId;
use money::Price;
use rust_decimal::Decimal;
use timers::BarSchedule;

use crate::admit::{represented, skew};
use crate::fresh::{evaluate, expected, next_change, overtaken_due};
use crate::settings::{FreshnessRule, StreamRule, Tables};
use crate::{
    BarPriceStep, Continuity, DataConfig, Defects, Freshness, MissingRange, Observation, SettingsError,
    StreamKey, Value,
};

/// The defects that stay with a stream until a recovery.
pub(crate) const UNRESOLVED: Defects = Defects::GAP
    .with(Defects::CONFLICT)
    .with(Defects::OUT_OF_ORDER)
    .with(Defects::MISSING_BAR);

/// What the cache holds of one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub generation: u32,
    /// The last accepted sequence number; the configured baseline before any.
    pub sequence: u64,
    /// The latest accepted observation.
    pub latest: Option<Observation>,
    /// The latest observation's defects and the stream's unresolved ones.
    pub defects: Defects,
    pub missing: Option<MissingRange>,
    /// The close of the first expected bar that a later one overtook before its grace deadline.
    /// At that deadline it becomes `MISSING_BAR`.
    pub overtaken: Option<Timestamp>,
    /// How current the latest observation was when last judged: on admission, recovery or a
    /// check.
    pub freshness: Freshness,
    /// When `defects`, `missing` or `freshness` last changed.
    pub changed_at: Option<Timestamp>,
}

impl Entry {
    pub(crate) fn set_quality(
        &mut self,
        defects: Defects,
        missing: Option<MissingRange>,
        freshness: Freshness,
        now: Timestamp,
    ) {
        if (self.defects, self.missing, self.freshness) != (defects, missing, freshness) {
            self.defects = defects;
            self.missing = missing;
            self.freshness = freshness;
            self.changed_at = Some(now);
        }
    }
}

/// A configured stream and what the cache holds of it.
#[derive(Debug, Clone, Copy)]
pub struct Stream<'a> {
    pub key: StreamKey,
    pub continuity: Continuity,
    /// The bar stream's own step, or `None` for the instrument grid.
    pub bar_price_step: Option<BarPriceStep>,
    pub entry: &'a Entry,
}

/// Why an instrument has no eligible reference price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unusable {
    #[error("no reference is configured")]
    NotConfigured,
    #[error("no observation was accepted")]
    NoObservation,
    #[error("the observation is of another instrument revision")]
    OldRevision,
    #[error("the stream or its observation has a defect")]
    Defective(Defects),
    #[error("the quote has a side missing")]
    OneSided,
    #[error("the observation is not known to be current")]
    NotFresh(Freshness),
    #[error("the midpoint cannot be held exactly in a price")]
    Midpoint,
}

/// Saved state that breaks a rule of the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the saved data state does not fit the configuration")]
pub struct StateRefused;

/// The data partition. Only [`crate::admit`], [`crate::select_revision`] and
/// [`DataState::restore`] change it.
///
/// A read view gives no way to change it:
///
/// ```compile_fail
/// fn reader(state: cache::Read<'_, data_engine::DataState>) {
///     let _: &mut data_engine::DataState = state.get();
/// }
/// ```
///
/// The cache entries cannot be written from outside:
///
/// ```compile_fail
/// fn writer(state: &mut data_engine::DataState) {
///     state.entries.clear();
/// }
/// ```
#[derive(Debug)]
pub struct DataState {
    pub(crate) tables: Arc<Tables>,
    /// One per configured stream, in the tables' order.
    pub(crate) entries: Box<[Entry]>,
    /// The selected revision of each configured instrument, in the tables' order.
    pub(crate) selected: Box<[u32]>,
    /// The deadline of the data timer the engine last asked for, if any.
    pub(crate) armed: Option<Timestamp>,
    /// Whether that timer was armed again after a failed check, and no check has run since.
    pub(crate) rearmed: bool,
}

fn initial(rule: &StreamRule) -> Entry {
    Entry {
        generation: rule.generation,
        sequence: rule.baseline,
        latest: None,
        defects: Defects::NONE,
        missing: None,
        overtaken: None,
        freshness: Freshness::NoData,
        changed_at: None,
    }
}

fn reserved<T>(len: usize, values: impl Iterator<Item = T>) -> Result<Box<[T]>, SettingsError> {
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| SettingsError::Memory)?;
    out.extend(values);
    Ok(out.into_boxed_slice())
}

impl cache::State for DataState {
    type Config = DataConfig;
    type Error = SettingsError;

    fn try_new(config: &DataConfig) -> Result<Self, SettingsError> {
        let tables = Arc::new(Tables::build(config)?);
        let entries = reserved(tables.streams.len(), tables.streams.iter().map(initial))?;
        let selected = reserved(
            tables.instruments.len(),
            tables.instruments.iter().map(|(_, revision)| *revision),
        )?;
        Ok(Self {
            tables,
            entries,
            selected,
            armed: None,
            rearmed: false,
        })
    }

    fn copy_from(&mut self, source: &Self) {
        // Both banks come from one configuration, so the lengths agree.
        for (into, from) in self.entries.iter_mut().zip(&source.entries) {
            *into = *from;
        }
        for (into, from) in self.selected.iter_mut().zip(&source.selected) {
            *into = *from;
        }
        self.armed = source.armed;
        self.rearmed = source.rearmed;
    }
}

impl DataState {
    /// Every configured stream, in key order.
    pub fn streams(&self) -> impl ExactSizeIterator<Item = Stream<'_>> {
        self.tables
            .streams
            .iter()
            .zip(&self.entries)
            .map(|(rule, entry)| Stream {
                key: rule.key,
                continuity: rule.continuity,
                bar_price_step: rule.bar_price_step,
                entry,
            })
    }

    #[must_use]
    pub fn stream(&self, key: &StreamKey) -> Option<Stream<'_>> {
        let index = self.tables.stream(key)?;
        let rule = self.tables.streams.get(index)?;
        Some(Stream {
            key: rule.key,
            continuity: rule.continuity,
            bar_price_step: rule.bar_price_step,
            entry: self.entries.get(index)?,
        })
    }

    /// The bars the calendar expects of a bar stream; `None` for another or unknown stream.
    #[must_use]
    pub fn expected_bars(&self, key: &StreamKey) -> Option<&BarSchedule> {
        match self.tables.streams.get(self.tables.stream(key)?)?.freshness {
            FreshnessRule::Bars { schedule, .. } => self.tables.calendar.bar_schedule(schedule),
            FreshnessRule::Age { .. } => None,
        }
    }

    /// Every configured instrument with its selected revision, in id order.
    pub fn revisions(&self) -> impl ExactSizeIterator<Item = (InstrumentId, u32)> {
        self.tables
            .instruments
            .iter()
            .zip(&self.selected)
            .map(|((id, _), revision)| (*id, *revision))
    }

    #[must_use]
    pub fn revision(&self, instrument: &InstrumentId) -> Option<u32> {
        self.tables
            .instrument(instrument)
            .and_then(|index| self.selected.get(index))
            .copied()
    }

    /// The stream configured to supply the instrument's reference price. There is no fallback.
    #[must_use]
    pub fn reference_stream(&self, instrument: &InstrumentId) -> Option<Stream<'_>> {
        let rule = self
            .tables
            .references
            .iter()
            .find(|rule| rule.instrument == *instrument)?;
        self.stream(&self.tables.streams.get(rule.stream)?.key)
    }

    /// The deadline of the data timer the engine last asked for through [`crate::Output::timer`].
    #[must_use]
    pub fn armed(&self) -> Option<Timestamp> {
        self.armed
    }

    /// Whether [`crate::timer_rearmed`] armed that timer and no [`crate::check`] has run since.
    #[must_use]
    pub fn rearmed(&self) -> bool {
        self.rearmed
    }

    /// The first time after `now` at which any stream's freshness, or a bar it expects, can
    /// change. Derived from the entries and the calendar, so a late timer cannot hide it.
    #[must_use]
    pub fn next_deadline(&self, now: Timestamp) -> Option<Timestamp> {
        let tables = &self.tables;
        tables
            .streams
            .iter()
            .zip(&self.entries)
            .filter_map(|(rule, entry)| next_change(rule, &tables.calendar, entry, now))
            .min()
    }

    /// How current the stream's latest observation is at `now`, computed afresh from the
    /// calendar. `entry.freshness` is only what was last judged.
    #[must_use]
    pub fn freshness(&self, key: &StreamKey, now: Timestamp) -> Option<Freshness> {
        let index = self.tables.stream(key)?;
        let (rule, entry) = self.tables.streams.get(index).zip(self.entries.get(index))?;
        Some(evaluate(rule, &self.tables.calendar, entry, now))
    }

    /// Whether no quote or trade stream of `instrument` is still stale at `now`, so what a hold
    /// for [`Cause::Stale`](crate::Cause::Stale) was asked for is gone. No other cause ends by
    /// itself.
    ///
    /// Each of those streams must have a current observation without a defect, or a closed
    /// session, where its age is not judged, or no observation.
    #[must_use]
    pub fn stale_cleared(&self, instrument: &InstrumentId, now: Timestamp) -> bool {
        let tables = &self.tables;
        tables
            .streams
            .iter()
            .zip(&self.entries)
            .filter(|(rule, _)| {
                rule.key.instrument == *instrument && !matches!(rule.freshness, FreshnessRule::Bars { .. })
            })
            .all(
                |(rule, entry)| match evaluate(rule, &tables.calendar, entry, now) {
                    Freshness::Closed | Freshness::NoData => true,
                    Freshness::Current => entry.defects.is_empty(),
                    Freshness::Stale | Freshness::Unknown => false,
                },
            )
    }

    /// The instrument's reference price, if its observation is eligible and current at `now`
    /// under its calendar rule.
    ///
    /// Eligibility does not depend on the stream's [`Continuity`]. A midpoint need not be on the
    /// tick grid, but must be exact in a [`Price`]. A closed quote or trade stream gives no price;
    /// a bar stream keeps the close of its latest expected bar through a closed session.
    pub fn reference(&self, instrument: &InstrumentId, now: Timestamp) -> Result<Price, Unusable> {
        let stream = self.reference_stream(instrument).ok_or(Unusable::NotConfigured)?;
        let latest = stream.entry.latest.ok_or(Unusable::NoObservation)?;
        if self.revision(instrument) != Some(latest.revision) {
            return Err(Unusable::OldRevision);
        }
        let mut defects = stream.entry.defects;
        // A late timer must not let an overtaken bar's deadline pass unseen.
        if self
            .tables
            .stream(&stream.key)
            .and_then(|index| self.tables.streams.get(index))
            .is_some_and(|rule| overtaken_due(rule, stream.entry, now))
        {
            defects = defects.with(Defects::MISSING_BAR);
        }
        reference_price(&latest.value, defects, self.freshness(&stream.key, now))
    }

    /// Replace the state with saved revisions and entries, in the order of [`Self::revisions`] and
    /// [`Self::streams`], without allocating. `armed` and `rearmed` are what [`Self::armed`] and
    /// [`Self::rearmed`] gave. Discard the state after a refusal.
    pub fn restore(
        &mut self,
        revisions: impl ExactSizeIterator<Item = (InstrumentId, u32)>,
        entries: impl ExactSizeIterator<Item = (StreamKey, Entry)>,
        armed: Option<Timestamp>,
        rearmed: bool,
    ) -> Result<(), StateRefused> {
        if revisions.len() != self.selected.len()
            || entries.len() != self.entries.len()
            || (rearmed && armed.is_none())
        {
            return Err(StateRefused);
        }
        let tables = &self.tables;
        for ((into, (id, _)), (saved_id, revision)) in
            self.selected.iter_mut().zip(&tables.instruments).zip(revisions)
        {
            if saved_id != *id || tables.definition(revision, id).is_none() {
                return Err(StateRefused);
            }
            *into = revision;
        }
        for ((into, rule), (key, entry)) in self.entries.iter_mut().zip(&tables.streams).zip(entries) {
            if key != rule.key || !fits(tables, rule, &entry) {
                return Err(StateRefused);
            }
            *into = entry;
        }
        self.armed = armed;
        self.rearmed = rearmed;
        Ok(())
    }
}

/// Whether admission could have left `entry` for the stream of `rule`.
fn fits(tables: &Tables, rule: &StreamRule, entry: &Entry) -> bool {
    let gap = entry.defects.contains(Defects::GAP);
    // A recovery starts a later generation.
    if entry.generation < rule.generation
        || gap != entry.missing.is_some()
        || entry.missing.is_some_and(|range| range.first > range.last)
    {
        return false;
    }
    let own = entry.defects.without(UNRESOLVED);
    let bars = matches!(rule.freshness, FreshnessRule::Bars { .. });
    if (!bars && entry.defects.contains(Defects::MISSING_BAR))
        || (bars && entry.freshness == Freshness::Closed)
    {
        return false;
    }
    // Only a bar stream, before it records the miss, remembers an overtaken bar.
    if entry.overtaken.is_some_and(|close| {
        !bars
            || entry.defects.contains(Defects::MISSING_BAR)
            || entry
                .latest
                .is_none_or(|latest| close >= latest.value.header().event_time)
    }) {
        return false;
    }
    let Some(latest) = entry.latest else {
        return entry.generation == rule.generation
            && entry.sequence == rule.baseline
            && own.is_empty()
            && !gap
            && matches!(entry.freshness, Freshness::NoData | Freshness::Unknown);
    };
    let header = latest.value.header();
    let own_expected = skew(rule, header.event_time, header.receive_time).map(|skewed| {
        let one_sided =
            matches!(latest.value, Value::Quote(quote) if quote.bid.is_none() || quote.ask.is_none());
        let defects = if one_sided {
            Defects::ONE_SIDED
        } else {
            Defects::NONE
        };
        defects.with(skewed)
    });
    latest.stream() == rule.key
        && latest.generation == entry.generation
        && latest.sequence == entry.sequence
        && (entry.generation > rule.generation || latest.sequence > rule.baseline)
        && tables
            .definition(latest.revision, &rule.key.instrument)
            .is_some_and(|definition| represented(definition, rule, &latest.value).is_ok())
        && expected(rule, &tables.calendar, &latest.value)
        && own_expected == Some(own)
}

/// The reference price `value` gives under the stream's `defects` and `freshness`, if it is
/// eligible: no defect but a missing quote side, both sides for a midpoint, and current.
/// [`DataState::reference`] is this over what the stream holds; a reader of recorded quality uses
/// it over what was recorded. `freshness` is `None` for a stream with no freshness rule, which is
/// the last thing refused.
///
/// # Errors
/// The first of: a defect, a missing quote side, a midpoint a [`Price`] cannot hold, no freshness
/// rule, or an observation not known to be current.
pub fn reference_price(
    value: &Value,
    defects: Defects,
    freshness: Option<Freshness>,
) -> Result<Price, Unusable> {
    let defects = defects.without(Defects::ONE_SIDED);
    if !defects.is_empty() {
        return Err(Unusable::Defective(defects));
    }
    let price = match *value {
        Value::Trade(trade) => trade.price,
        Value::Bar(bar, _) => bar.close,
        Value::Quote(quote) => {
            let (Some((bid, _)), Some((ask, _))) = (quote.bid, quote.ask) else {
                return Err(Unusable::OneSided);
            };
            midpoint(bid, ask)?
        }
    };
    match freshness.ok_or(Unusable::NotConfigured)? {
        Freshness::Current => Ok(price),
        other @ (Freshness::Stale | Freshness::Closed | Freshness::Unknown | Freshness::NoData) => {
            Err(Unusable::NotFresh(other))
        }
    }
}

/// Half the sum, exactly, or refused.
fn midpoint(bid: Price, ask: Price) -> Result<Price, Unusable> {
    // Both have at most nine places within the price range, so neither step rounds.
    bid.to_decimal()
        .checked_add(ask.to_decimal())
        .and_then(|sum| sum.checked_mul(Decimal::new(5, 1)))
        .and_then(|half| Price::from_decimal(half).ok())
        .ok_or(Unusable::Midpoint)
}

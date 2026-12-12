//! The accounting inputs of a recording: the adoptions of the positions the account held at the
//! start and the cash movements dated after it, read through the accounting-file readers.

use std::collections::VecDeque;

use accounting_file::{
    AdoptionsSettings, AdoptionsStartError, MovementsSettings, ReadError, read_adoptions, read_movements,
};
use clock::Timestamp;
use data_engine::Settings as DataSettings;
use ids::InstrumentId;
use instruments::{Instrument, InstrumentSet};
use portfolio::{Adoption, CashMovement};

use crate::setup::{NodeSetup, Setting, SetupError};
use crate::{Recording, RunSettings};

/// Why the accounting files of a recording are not taken.
#[derive(Debug, thiserror::Error)]
pub enum AccountingRefused {
    #[error("the recording has accounting files and backtest.accounting is not set")]
    NoSettings,
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error("adoptions.csv: {0}")]
    Adoptions(#[from] AdoptionsStartError),
    #[error("movements.csv: {0}")]
    Movements(#[from] ReadError),
    #[error("movements.csv: movement {id} is dated before backtest.start")]
    BeforeStart { id: String },
}

/// What a run delivers besides the recorded events.
#[derive(Default)]
pub(crate) struct Inputs {
    /// In the file's order.
    pub(crate) adoptions: Vec<Adoption>,
    /// Ordered by effective time; movements of one time stay in file order.
    pub(crate) movements: VecDeque<CashMovement>,
}

/// The instruments the run trades, as their definitions give them: the lot grid an adoption is
/// checked against is the instrument's.
fn traded(
    node: &NodeSetup,
    data: &DataSettings,
    settings: &RunSettings,
) -> Result<InstrumentSet, SetupError> {
    let definitions = settings
        .instruments
        .iter()
        .map(|name| {
            let id = InstrumentId::new(name).setting("backtest.instruments")?;
            let revision = data
                .streams
                .iter()
                .find(|stream| stream.instrument == id)
                .map(|stream| stream.revision);
            let definition = node
                .definitions
                .iter()
                .filter(|definitions| Some(definitions.revision) == revision)
                .map(crate::RevisionSettings::revision)
                .next()
                .transpose()?;
            definition
                .as_ref()
                .and_then(|definition| definition.instruments.get(&id))
                .cloned()
                .ok_or("no stream and definition of this instrument")
                .setting("backtest.instruments")
        })
        .collect::<Result<Vec<Instrument>, _>>()?;
    InstrumentSet::new(definitions).setting("backtest.instruments")
}

/// Reads the files the recording has. A recording without them gives nothing, and the run is
/// the run it was before.
pub(crate) fn read(
    recording: &Recording,
    node: &NodeSetup,
    settings: &RunSettings,
    start: Timestamp,
) -> Result<Inputs, AccountingRefused> {
    let files = &recording.accounting;
    if files.movements.is_none() && files.adoptions.is_none() {
        return Ok(Inputs::default());
    }
    let accounting = settings.accounting.ok_or(AccountingRefused::NoSettings)?;
    let portfolio = node.portfolio()?;
    let (_, book) = node.book()?;
    let path = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let mut inputs = Inputs::default();
    if let Some(file) = &files.adoptions {
        let adoptions = AdoptionsSettings {
            path: path(file),
            source_tag: accounting.source,
            venue: book.venue,
            account: book.account,
            max_rows: accounting.max_rows,
        };
        let instruments = traded(node, &node.data()?, settings)?;
        inputs.adoptions = read_adoptions(&adoptions, &portfolio, &instruments)?;
    }
    if let Some(file) = &files.movements {
        let movements = MovementsSettings {
            path: path(file),
            source_tag: accounting.source,
            venue: book.venue,
            account: book.account,
            // The file is read once, not polled.
            poll_interval: 1,
            max_rows: accounting.max_rows,
        };
        let mut read = read_movements(&movements, &portfolio)?;
        if let Some(early) = read.iter().find(|movement| movement.effective_at() < start) {
            return Err(AccountingRefused::BeforeStart {
                id: early.id().as_str().to_owned(),
            });
        }
        read.sort_by_key(CashMovement::effective_at);
        inputs.movements = read.into();
    }
    Ok(inputs)
}

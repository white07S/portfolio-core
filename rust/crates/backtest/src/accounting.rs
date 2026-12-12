//! The accounting inputs of a recording: the adoptions of the positions the account held at the
//! start and the cash movements and conversions dated after it, read through the accounting-file readers.

use std::collections::VecDeque;

use accounting_file::{
    AdoptionsSettings, AdoptionsStartError, MovementRow, MovementsSettings, ReadError, StartError,
    read_adoptions, read_movements,
};
use clock::Timestamp;
use data_engine::Settings as DataSettings;
use ids::InstrumentId;
use instruments::{Instrument, InstrumentSet};
use market_data::SourceTag;
use node::AccountingInput;
use portfolio::Adoption;

use crate::setup::{NodeSetup, Setting, SetupError};
use crate::{Recording, RunSettings};

/// Why the accounting files of a recording are not taken.
#[derive(Debug, thiserror::Error)]
pub enum AccountingFilesError {
    #[error("the recording has accounting files and backtest.accounting is not set")]
    NoSettings,
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error("adoptions.csv: {}", adoptions_message(.0))]
    Adoptions(#[from] AdoptionsStartError),
    #[error("movements.csv: {}", movements_message(.0))]
    Movements(#[from] ReadError),
    #[error("movements.csv: movement {id} is dated before backtest.start")]
    BeforeStart { id: String },
    #[error("movements.csv: movement {id} is dated after the recording's last event")]
    AfterEnd { id: String },
    /// The book did not take a movement the run delivered. `reason` is the node's code of the
    /// refusal, or `turn_failed` for a turn that was not applied, as with a full book.
    #[error("movements.csv: the book did not take movement {id}: {reason}")]
    MovementNotTaken { id: String, reason: &'static str },
    /// As [`Self::MovementNotTaken`], for an adoption; `evidence` is that of the file with the
    /// part of the holding, as `holding-1#1`.
    #[error("adoptions.csv: the book did not take the adoption of {evidence}: {reason}")]
    AdoptionNotTaken { evidence: String, reason: &'static str },
    #[error(
        "adoptions.csv: {count} adoptions were not delivered: the start-up hold could not be \
         released at any point of the recording"
    )]
    AdoptionsUndelivered { count: usize },
}

/// The reader's error, naming the settings of a run where it names those of a live node's source.
fn adoptions_message(error: &AdoptionsStartError) -> String {
    match error {
        AdoptionsStartError::ZeroRows => "backtest.accounting.max_rows must be above zero".to_owned(),
        AdoptionsStartError::NotBound => {
            "portfolio.books must bind backtest.accounting.source for adoption".to_owned()
        }
        AdoptionsStartError::NoBook | AdoptionsStartError::Refused { .. } => error.to_string(),
    }
}

/// As [`adoptions_message`].
fn movements_message(error: &ReadError) -> String {
    match error {
        ReadError::Start(StartError::ZeroRows) => {
            "backtest.accounting.max_rows must be above zero".to_owned()
        }
        ReadError::Start(StartError::NotBound) => {
            "portfolio.books must bind backtest.accounting.source for a cash movement or a conversion"
                .to_owned()
        }
        ReadError::Start(_) | ReadError::Refused { .. } => error.to_string(),
    }
}

/// What a run delivers besides the recorded events, each with the source it is delivered under.
#[derive(Default)]
pub(crate) struct Inputs {
    /// In the file's order.
    pub(crate) adoptions: Vec<(SourceTag, Adoption)>,
    /// Ordered by effective time; movements of one time stay in file order.
    pub(crate) movements: VecDeque<(SourceTag, MovementRow)>,
}

/// The error of `input`, if it is of a recording's files, when the book did not take it.
pub(crate) fn not_taken(input: &AccountingInput, reason: &'static str) -> Option<AccountingFilesError> {
    match input {
        AccountingInput::Movement(movement) => Some(AccountingFilesError::MovementNotTaken {
            id: movement.id().as_str().to_owned(),
            reason,
        }),
        AccountingInput::Conversion(conversion) => Some(AccountingFilesError::MovementNotTaken {
            id: conversion.id().as_str().to_owned(),
            reason,
        }),
        AccountingInput::Adoption(adoption) => Some(AccountingFilesError::AdoptionNotTaken {
            evidence: adoption.evidence().to_string(),
            reason,
        }),
        // Fees are the venue's, and the run makes no other.
        AccountingInput::Fee(_) | AccountingInput::Confirmation(_) | AccountingInput::Classification(_) => {
            None
        }
    }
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
/// the run it was before. A movement lies between `start` and `end`, the recording's last event.
pub(crate) fn read(
    recording: &Recording,
    node: &NodeSetup,
    settings: &RunSettings,
    start: Timestamp,
    end: Option<Timestamp>,
) -> Result<Inputs, AccountingFilesError> {
    let files = &recording.accounting;
    if files.movements.is_none() && files.adoptions.is_none() {
        return Ok(Inputs::default());
    }
    let accounting = settings.accounting.ok_or(AccountingFilesError::NoSettings)?;
    let portfolio = node.portfolio()?;
    let (_, book) = node.book()?;
    let path = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let source = SourceTag::new(accounting.source);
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
        let read = read_adoptions(&adoptions, &portfolio, &instruments)?;
        inputs.adoptions = read.into_iter().map(|adoption| (source, adoption)).collect();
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
        let id = |movement: &MovementRow| movement.id().as_str().to_owned();
        if let Some(early) = read.iter().find(|movement| movement.effective_at() < start) {
            return Err(AccountingFilesError::BeforeStart { id: id(early) });
        }
        let late = |movement: &&MovementRow| end.is_none_or(|end| movement.effective_at() > end);
        if let Some(late) = read.iter().find(late) {
            return Err(AccountingFilesError::AfterEnd { id: id(late) });
        }
        read.sort_by_key(MovementRow::effective_at);
        inputs.movements = read.into_iter().map(|movement| (source, movement)).collect();
    }
    Ok(inputs)
}

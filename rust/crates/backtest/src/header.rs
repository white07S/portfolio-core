use std::collections::BTreeMap;
use std::path::PathBuf;

use data_engine::{BarPriceStep, ContinuitySetting};
use ids::InstrumentId;
use market_data::SourceTag;
use serde::Deserialize;

use crate::Recorded;

/// The recording header, `recording.json`: which instruments and sources the files may name.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingHeader {
    /// The format version; only `1` exists.
    pub version: u32,
    pub instruments: Vec<InstrumentId>,
    pub sources: Vec<SourceDeclaration>,
}

/// A source and whether its events carry sequence numbers of their own.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceDeclaration {
    pub tag: u16,
    pub name: String,
    /// `native`: every event has a sequence number. `ingress_counter`: none has.
    pub continuity: ContinuitySetting,
    /// If given, every recorded bar of this source must have this step in the node manifest.
    pub bar_price_step: Option<BarPriceStep>,
}

impl SourceDeclaration {
    #[must_use]
    pub fn source(&self) -> SourceTag {
        SourceTag::new(self.tag)
    }
}

/// The accounting files a recording holds, in the formats of the `accounting-file` crate. They
/// are read when a run starts, against the book of the node it runs on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountingFiles {
    /// `movements.csv`: the cash movements, each taken at its effective time.
    pub movements: Option<PathBuf>,
    /// `adoptions.csv`: the positions the account held at the start.
    pub adoptions: Option<PathBuf>,
}

/// A recording: its header and every event, in the order the run feeds them, and where its
/// accounting files are. Those are only named here: [`run`](crate::run) reads them when it
/// starts, so a file changed in between changes the run.
///
/// Events are ordered by event time; events with the same time stay in file order, files in the
/// order quotes, trades, bars.
#[derive(Debug, Clone)]
pub struct Recording {
    pub header: RecordingHeader,
    pub events: Vec<Recorded>,
    pub accounting: AccountingFiles,
}

impl RecordingHeader {
    pub(crate) fn source(&self, tag: u16) -> Option<&SourceDeclaration> {
        self.sources.iter().find(|source| source.tag == tag)
    }

    /// The first repeated source tag or instrument, which the file would make ambiguous.
    pub(crate) fn duplicate(&self) -> Option<String> {
        let mut tags = BTreeMap::new();
        for source in &self.sources {
            if tags.insert(source.tag, ()).is_some() {
                return Some(format!("source tag {}", source.tag));
            }
        }
        let mut names = BTreeMap::new();
        for instrument in &self.instruments {
            if names.insert(instrument.as_str(), ()).is_some() {
                return Some(format!("instrument {}", instrument.as_str()));
            }
        }
        None
    }
}

//! Each book authorizes only the input kinds its bound sources can produce. The files that
//! tell a node of its books are validated, read for the opening and followed here.
use std::sync::Arc;

use crate::Status;
use crate::config::{ConfigError, ConfigError::Invalid, Result, Sources};
use crate::runner::Source;
use accounting_file::{
    AdoptionsSettings, ClassificationsFaultKind, ClassificationsSettings, ClassificationsSource, Fault,
    MovementsFaultKind, MovementsSettings, MovementsSource,
};
use cache::State;
use clock::Clock;
use instruments::InstrumentSet;
use node::{AccountingInput, Input, InputData};
use portfolio::Adoption;
use portfolio_engine::{AccountingKind as Kind, BookSettings};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

/// The files a node follows while it runs, out of a validated full profile.
pub(crate) struct Followed<'a> {
    pub(crate) movements: Option<&'a MovementsSettings>,
    pub(crate) classifications: Option<&'a ClassificationsSettings>,
    pub(crate) portfolio: &'a portfolio_engine::Settings,
}

impl Followed<'_> {
    /// Start a reader for each file on the node's clock, as local sources. `drains` takes the
    /// tasks that show each reader's faults in `status`, also while the node waits.
    pub(crate) fn start(
        self,
        clock: &Arc<dyn Clock + Send + Sync>,
        status: &watch::Sender<Status>,
        drains: &mut JoinSet<()>,
    ) -> std::result::Result<Vec<Source>, crate::start::Error> {
        let mut sources: Vec<Source> = Vec::new();
        if let Some(settings) = self.movements {
            let (source, faults) = MovementsSource::start(settings, self.portfolio, clock.clone())?;
            drains.spawn(show(faults, status.clone(), Status::movements_fault));
            sources.push(Box::new(source));
        }
        if let Some(settings) = self.classifications {
            let (source, faults) = ClassificationsSource::start(settings, self.portfolio, clock.clone())?;
            drains.spawn(show(faults, status.clone(), Status::classifications_fault));
            sources.push(Box::new(source));
        }
        Ok(sources)
    }
}

/// Keep the latest fault of one reader in the status. Ends with the reader.
async fn show<K>(
    mut faults: mpsc::Receiver<Fault<K>>,
    status: watch::Sender<Status>,
    keep: fn(&mut Status, Fault<K>),
) {
    while let Some(fault) = faults.recv().await {
        status.send_modify(|status| keep(status, fault));
    }
}

impl Status {
    fn movements_fault(&mut self, fault: Fault<MovementsFaultKind>) {
        self.source_ended |= fault.kind == MovementsFaultKind::TaskEnded;
        self.last_movements_fault = Some(fault);
    }

    fn classifications_fault(&mut self, fault: Fault<ClassificationsFaultKind>) {
        self.source_ended |= fault.kind == ClassificationsFaultKind::TaskEnded;
        self.last_classifications_fault = Some(fault);
    }
}

/// The positions the books adopt as they open, in the file's order, and the SHA-256 digest of
/// them as the journal writes such inputs. The file is read once: these rows are the digested ones.
pub(crate) fn opening_positions(
    settings: &AdoptionsSettings,
    portfolio: &portfolio_engine::Settings,
    strategy: &strategy_engine::Settings,
    instruments: &InstrumentSet,
) -> Result<(Vec<Adoption>, [u8; 32])> {
    let rows =
        accounting_file::read_adoptions(settings, portfolio, instruments).map_err(ConfigError::Adoptions)?;
    let strategies = strategy_engine::StrategyState::try_new(strategy)
        .map_err(|e| ConfigError::Document(e.to_string()))?;
    if rows.iter().any(|row| {
        row.owner()
            .is_some_and(|owner| !strategies.registered(owner, row.scope(), &row.instrument()))
    }) {
        return Err(Invalid("adoptions.owner/strategy.registrations"));
    }
    let canonical: Vec<_> = rows
        .iter()
        .map(|&row| InputData(Input::Accounting(AccountingInput::Adoption(row))))
        .collect();
    let bytes = serde_json::to_vec(&canonical).map_err(|_| Invalid("adoptions"))?;
    Ok((rows, Sha256::digest(bytes).into()))
}

pub(crate) fn validate(
    books: &[BookSettings],
    connector: u16,
    movements: Option<&MovementsSettings>,
    adoptions: Option<&AdoptionsSettings>,
    classifications: Option<&ClassificationsSettings>,
    sources: &mut Sources,
) -> Result<()> {
    let mut bound = Vec::new();
    if let Some(m) = movements {
        sources.bind(m.source_tag, "movements.source_tag")?;
        if m.path.trim().is_empty() || m.max_rows == 0 || m.poll_interval == 0 {
            return Err(Invalid("movements.path/max_rows/poll_interval"));
        }
        bound.push((m.source_tag, m.venue, m.account, "movements"));
    }
    if let Some(a) = adoptions {
        sources.bind(a.source_tag, "adoptions.source_tag")?;
        if a.path.trim().is_empty() || a.max_rows == 0 {
            return Err(Invalid("adoptions.path/max_rows"));
        }
        bound.push((a.source_tag, a.venue, a.account, "adoptions"));
    }
    if let Some(c) = classifications {
        sources.bind(c.source_tag, "classifications.source_tag")?;
        if c.path.trim().is_empty() || c.max_rows == 0 || c.poll_interval == 0 {
            return Err(Invalid("classifications.path/max_rows/poll_interval"));
        }
        bound.push((c.source_tag, c.venue, c.account, "classifications"));
    }
    for (tag, venue, account, key) in bound {
        if !books.iter().any(|b| {
            b.venue == venue && b.account == account && b.accounting_sources.iter().any(|s| s.source == tag)
        }) {
            return Err(Invalid(key));
        }
    }
    for book in books {
        if !book
            .accounting_sources
            .iter()
            .any(|s| s.source == connector && s.kinds.contains(&Kind::Fee))
        {
            return Err(Invalid("portfolio.books.accounting_sources"));
        }
        for source in &book.accounting_sources {
            for kind in &source.kinds {
                let allowed = match kind {
                    Kind::Fee => source.source == connector,
                    Kind::Confirmation => false,
                    Kind::Adoption => {
                        adoptions.is_some_and(|s| s.source_tag == source.source && s.account == book.account)
                    }
                    Kind::ForeignEvidence => classifications
                        .is_some_and(|s| s.source_tag == source.source && s.account == book.account),
                    Kind::Deposit
                    | Kind::Withdrawal
                    | Kind::Interest
                    | Kind::Dividend
                    | Kind::Charge
                    | Kind::Conversion => movements.is_some_and(|s| {
                        s.source_tag == source.source
                            && s.account == book.account
                            && !book.opening_cash.is_empty()
                    }),
                };
                if !allowed {
                    return Err(Invalid("portfolio.books.accounting_sources.kinds"));
                }
            }
        }
    }
    Ok(())
}

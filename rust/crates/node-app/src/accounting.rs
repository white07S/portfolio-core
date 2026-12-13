//! Each book authorizes only the input kinds its bound sources can produce.
use crate::config::{ConfigError, ConfigError::Invalid, Result, Sources};
use accounting_file::{AdoptionsSettings, ClassificationsSettings, MovementsSettings};
use cache::State;
use instruments::InstrumentSet;
use node::{AccountingInput, Input, InputData};
use portfolio::Adoption;
use portfolio_engine::{AccountingKind as Kind, BookSettings};
use sha2::{Digest, Sha256};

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

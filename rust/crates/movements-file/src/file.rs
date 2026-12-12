//! Reading the whole file, then validating it: a read yields every row's verdict or none.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{ErrorKind, Read as _, Take};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use clock::Timestamp;
use csv::{ReaderBuilder, StringRecord, Trim};
use ids::{EvidenceId, MovementId};
use money::Currency;
use orders::Scope;
use portfolio::{Balance, CashMovement, MovementKind};
use rust_decimal::Decimal;

use crate::MovementsFaultKind as Kind;

/// More bytes than a row of a sensible export needs; with `max_rows` it bounds the read.
const ROW_BYTES: u64 = 512;

/// A refusal, of one row or of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused {
    pub(crate) kind: Kind,
    pub(crate) row: Option<u64>,
}

fn whole(kind: Kind) -> Refused {
    Refused { kind, row: None }
}

/// A movement the file holds and the line it is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) movement: CashMovement,
    pub(crate) line: u64,
}

/// The accepted movements, in the file's order, and the refused rows.
#[derive(Debug, Default)]
pub(crate) struct Table {
    pub(crate) movements: Vec<Row>,
    pub(crate) refused: Vec<Refused>,
}

/// What the file's rows are checked against: the book they are for and the cash it holds.
#[derive(Debug, Clone)]
pub(crate) struct Book {
    pub(crate) scope: Scope,
    pub(crate) currencies: Vec<Currency>,
    pub(crate) max_rows: u32,
}

/// The file's bytes, or `None` if it was written while it was read.
pub(crate) fn read(path: &Path, max_rows: u32) -> Result<Option<Vec<u8>>, Refused> {
    read_with(path, max_rows, |file, bytes| file.read_to_end(bytes).map(drop))
}

/// [`read`] with the copy of the open file's bytes supplied, so that a test can change the file
/// part of the way through it.
fn read_with(
    path: &Path,
    max_rows: u32,
    copy: impl FnOnce(&mut Take<&File>, &mut Vec<u8>) -> std::io::Result<()>,
) -> Result<Option<Vec<u8>>, Refused> {
    let failed = |error: std::io::Error| {
        whole(if error.kind() == ErrorKind::NotFound {
            Kind::Missing
        } else {
            Kind::Unreadable
        })
    };
    // Looked at before it is opened: opening a pipe would wait for its writer.
    if !std::fs::metadata(path).map_err(failed)?.is_file() {
        return Err(whole(Kind::Unreadable));
    }
    let file = File::open(path).map_err(failed)?;
    let stamp = |file: &File| -> std::io::Result<(u64, SystemTime)> {
        let metadata = file.metadata()?;
        Ok((metadata.len(), metadata.modified()?))
    };
    let before = stamp(&file).map_err(failed)?;
    // The header is one more row.
    let limit = (u64::from(max_rows).saturating_add(1)).saturating_mul(ROW_BYTES);
    let mut bytes = Vec::new();
    copy(&mut (&file).take(limit.saturating_add(1)), &mut bytes).map_err(failed)?;
    if stamp(&file).map_err(failed)? != before {
        return Ok(None);
    }
    if u64::try_from(bytes.len()).map_or(true, |len| len > limit) {
        return Err(whole(Kind::TooLarge));
    }
    Ok(Some(bytes))
}

/// What one look at the file found.
pub(crate) enum Fetched {
    /// The same bytes as the look before.
    Unchanged,
    /// Written during the read: wait for the writer.
    Dropped,
    Failed(Refused),
    /// New bytes and what is made of them.
    Changed(Arc<[u8]>, Result<Table, Refused>),
}

/// Read the file and, if its bytes are not `previous`, validate them. Runs on a blocking thread.
pub(crate) fn fetch(path: &Path, book: &Book, previous: Option<&Arc<[u8]>>) -> Fetched {
    match read(path, book.max_rows) {
        Err(refused) => Fetched::Failed(refused),
        Ok(None) => Fetched::Dropped,
        Ok(Some(bytes)) if previous.is_some_and(|previous| **previous == *bytes) => Fetched::Unchanged,
        Ok(Some(bytes)) => {
            let table = parse(&bytes, book);
            Fetched::Changed(bytes.into(), table)
        }
    }
}

/// Where each column the reader takes is.
struct Columns {
    id: usize,
    kind: usize,
    currency: usize,
    amount: usize,
    effective_at: usize,
    evidence: usize,
}

impl Columns {
    /// Each column once; a repeated one is ambiguous.
    fn find(header: &StringRecord) -> Option<Self> {
        let find = |name: &str| {
            let mut found = header.iter().enumerate().filter(|(_, column)| *column == name);
            match (found.next(), found.next()) {
                (Some((index, _)), None) => Some(index),
                _ => None,
            }
        };
        Some(Self {
            id: find("id")?,
            kind: find("kind")?,
            currency: find("currency")?,
            amount: find("amount")?,
            effective_at: find("effective_at")?,
            evidence: find("evidence")?,
        })
    }
}

fn csv_refused(error: &csv::Error) -> Refused {
    Refused {
        kind: Kind::Malformed,
        row: error.position().map(csv::Position::line),
    }
}

/// What a row of one id came to.
enum Entry {
    /// The index in `rows` of the movement the id has.
    Accepted(usize),
    /// Two rows of the id differ, or one of them is refused: none is used.
    Left,
}

/// Validate every row. Two rows of one id that are the same are one movement; two that differ,
/// or one of which is refused, are both left out.
pub(crate) fn parse(bytes: &[u8], book: &Book) -> Result<Table, Refused> {
    // A writer that has not finished may have cut the last number short.
    if bytes.last() != Some(&b'\n') {
        return Err(whole(Kind::Incomplete));
    }
    let mut reader = ReaderBuilder::new().trim(Trim::All).from_reader(bytes);
    let header = reader.headers().map_err(|error| csv_refused(&error))?;
    let columns = Columns::find(header).ok_or(whole(Kind::Malformed))?;
    let mut refused = Vec::new();
    let mut rows: Vec<Option<Row>> = Vec::new();
    let mut ids: BTreeMap<MovementId, Entry> = BTreeMap::new();
    let conflict = |line| Refused {
        kind: Kind::Conflict,
        row: Some(line),
    };
    for (index, record) in reader.records().enumerate() {
        let record = record.map_err(|error| csv_refused(&error))?;
        if u64::try_from(index).map_or(true, |index| index >= u64::from(book.max_rows)) {
            return Err(whole(Kind::TooManyRows));
        }
        let line = record.position().map_or(0, csv::Position::line);
        let refuse = |kind| Refused {
            kind,
            row: Some(line),
        };
        let Ok(id) = MovementId::new(record.get(columns.id).unwrap_or_default()) else {
            refused.push(refuse(Kind::BadId));
            continue;
        };
        let accepted = match movement(&record, &columns, book, id) {
            Ok(accepted) => accepted,
            Err(kind) => {
                refused.push(refuse(kind));
                // A row refused for its own fault also leaves out the other rows of its id.
                if let Some(Entry::Accepted(at)) = ids.insert(id, Entry::Left)
                    && let Some(earlier) = rows.get_mut(at).and_then(Option::take)
                {
                    refused.push(conflict(earlier.line));
                }
                continue;
            }
        };
        match ids.get(&id) {
            None => {
                ids.insert(id, Entry::Accepted(rows.len()));
                rows.push(Some(Row {
                    movement: accepted,
                    line,
                }));
            }
            Some(Entry::Left) => refused.push(conflict(line)),
            Some(Entry::Accepted(at)) => {
                let at = *at;
                if rows
                    .get(at)
                    .and_then(Option::as_ref)
                    .is_some_and(|row| row.movement != accepted)
                    && let Some(earlier) = rows.get_mut(at).and_then(Option::take)
                {
                    ids.insert(id, Entry::Left);
                    refused.push(conflict(earlier.line));
                    refused.push(conflict(line));
                }
            }
        }
    }
    Ok(Table {
        movements: rows.into_iter().flatten().collect(),
        refused,
    })
}

fn movement(
    record: &StringRecord,
    columns: &Columns,
    book: &Book,
    id: MovementId,
) -> Result<CashMovement, Kind> {
    let cell = |index: usize| record.get(index).unwrap_or_default();
    let evidence = EvidenceId::new(cell(columns.evidence)).map_err(|_| Kind::BadEvidence)?;
    let kind = match cell(columns.kind) {
        "deposit" => MovementKind::Deposit,
        "withdrawal" => MovementKind::Withdrawal,
        "interest" => MovementKind::Interest,
        "dividend" => MovementKind::Dividend,
        "charge" => MovementKind::Charge,
        _ => return Err(Kind::UnknownKind),
    };
    let currency = book
        .currencies
        .iter()
        .find(|currency| currency.code() == cell(columns.currency))
        .ok_or(Kind::BadCurrency)?;
    // The book keeps an amount as it is, even finer than the currency's unit. Normalized, so
    // that the journal, which writes decimals normalized, replays the amount the turn applied.
    let amount = Decimal::from_str_exact(cell(columns.amount))
        .map_err(|_| Kind::BadAmount)?
        .normalize();
    let effective_at = effective_at(cell(columns.effective_at)).ok_or(Kind::BadTime)?;
    CashMovement::new(
        book.scope,
        id,
        kind,
        Balance::new(amount, *currency),
        effective_at,
        evidence,
    )
    .map_err(|_| Kind::BadAmount)
}

/// A time of day in UTC, written with its `Z`: `2026-01-05T10:30:00Z`.
fn effective_at(text: &str) -> Option<Timestamp> {
    if !text.ends_with('Z') {
        return None;
    }
    let at: jiff::Timestamp = text.parse().ok()?;
    i64::try_from(at.as_nanosecond())
        .ok()
        .map(Timestamp::from_unix_nanos)
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::path::Path;

    use super::read_with;

    const OLD: &[u8] = b"id,kind\nm-1,deposit\n";
    const NEW: &[u8] = b"id,kind\nm-1,dividend\nm-2,deposit\n";

    /// A read of the file during which `replace` runs, after the header and part of the row.
    fn read_while(path: &Path, replace: impl FnOnce()) -> Option<Vec<u8>> {
        read_with(path, 8, |file, bytes| {
            file.by_ref().take(12).read_to_end(bytes)?;
            replace();
            file.read_to_end(bytes).map(drop)
        })
        .unwrap()
    }

    #[test]
    fn a_file_replaced_during_a_read_is_not_half_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("movements.csv");

        // Written over in place: the bytes read are part old and part new, so none is used.
        std::fs::write(&path, OLD).unwrap();
        assert_eq!(read_while(&path, || std::fs::write(&path, NEW).unwrap()), None);

        // Renamed over: the open file is still the old one, and all of it is read.
        std::fs::write(&path, OLD).unwrap();
        let beside = directory.path().join("movements.new");
        std::fs::write(&beside, NEW).unwrap();
        let replace = || std::fs::rename(&beside, &path).unwrap();
        assert_eq!(read_while(&path, replace).as_deref(), Some(OLD));
        assert_eq!(read_while(&path, || ()).as_deref(), Some(NEW));
    }
}

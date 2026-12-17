//! Reading a whole file, then validating it: a read yields every row's verdict or none. What a
//! row is, and what is made of it, is a [`Feed`]'s.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs::File;
use std::io::{ErrorKind, Read as _, Take};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use clock::Timestamp;
use csv::{Reader, ReaderBuilder, StringRecord, Trim};
use node::AccountingInput;

/// More bytes than a row of a sensible export needs; with `max_rows` it bounds the read.
const ROW_BYTES: u64 = 512;

/// What is wrong with a file or a row whatever the file is for; each source words it in its own
/// fault kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Common {
    Missing,
    Unreadable,
    TooLarge,
    Incomplete,
    Malformed,
    TooManyRows,
    BadId,
    Conflict,
    TaskEnded,
}

/// A refusal, of one row or of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused<K> {
    pub(crate) kind: K,
    pub(crate) row: Option<u64>,
}

fn whole<K>(kind: K) -> Refused<K> {
    Refused { kind, row: None }
}

/// What a source makes of the rows of its file.
pub(crate) trait Feed: Send + Sync + 'static {
    type Id: Ord + Copy + Send + Sync;
    /// What a row comes to; a repeat of an id must be equal to be the same.
    type Item: Copy + PartialEq + Send + Sync;
    /// The source's own fault kind.
    type Kind: Copy + PartialEq + Debug + Send + Sync + 'static;
    /// Where the columns it takes are.
    type Columns;

    /// The kind that says `common` for this source.
    fn kind(common: Common) -> Self::Kind;
    fn max_rows(&self) -> u32;
    /// `None` if a column is missing or repeated.
    fn columns(header: &StringRecord) -> Option<Self::Columns>;
    /// `None` if the row's id is missing or not valid.
    fn id(record: &StringRecord, columns: &Self::Columns) -> Option<Self::Id>;
    fn item(
        &self,
        record: &StringRecord,
        columns: &Self::Columns,
        id: Self::Id,
    ) -> Result<Self::Item, Self::Kind>;
    fn id_of(item: &Self::Item) -> Self::Id;
    fn input(item: &Self::Item) -> AccountingInput;
    /// Whether the node may be given the item at `now`; a book refuses a movement dated ahead of
    /// its time and does not ask for it again.
    fn due(_item: &Self::Item, _now: Timestamp) -> bool {
        true
    }
}

/// An item the file holds and the line it is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Row<I> {
    pub(crate) item: I,
    pub(crate) line: u64,
}

/// The accepted items, in the file's order, and the refused rows.
#[derive(Debug)]
pub(crate) struct Table<F: Feed> {
    pub(crate) items: Vec<Row<F::Item>>,
    pub(crate) refused: Vec<Refused<F::Kind>>,
}

impl<F: Feed> Default for Table<F> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            refused: Vec::new(),
        }
    }
}

/// The file's bytes, or `None` if it was written while it was read.
pub(crate) fn read(path: &Path, max_rows: u32) -> Result<Option<Vec<u8>>, Common> {
    read_with(path, max_rows, |file, bytes| file.read_to_end(bytes).map(drop))
}

/// [`read`] with the copy of the open file's bytes supplied, so that a test can change the file
/// part of the way through it.
fn read_with(
    path: &Path,
    max_rows: u32,
    copy: impl FnOnce(&mut Take<&File>, &mut Vec<u8>) -> std::io::Result<()>,
) -> Result<Option<Vec<u8>>, Common> {
    let failed = |error: std::io::Error| {
        if error.kind() == ErrorKind::NotFound {
            Common::Missing
        } else {
            Common::Unreadable
        }
    };
    // Looked at before it is opened: opening a pipe would wait for its writer.
    if !std::fs::metadata(path).map_err(failed)?.is_file() {
        return Err(Common::Unreadable);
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
        return Err(Common::TooLarge);
    }
    Ok(Some(bytes))
}

/// What one look at the file found.
pub(crate) enum Fetched<F: Feed> {
    /// The same bytes as the look before.
    Unchanged,
    /// Written during the read: wait for the writer.
    Dropped,
    Failed(Refused<F::Kind>),
    /// New bytes and what is made of them.
    Changed(Arc<[u8]>, Result<Table<F>, Refused<F::Kind>>),
}

/// Read the file and, if its bytes are not `previous`, validate them. Runs on a blocking thread.
pub(crate) fn fetch<F: Feed>(path: &Path, feed: &F, previous: Option<&Arc<[u8]>>) -> Fetched<F> {
    match read(path, feed.max_rows()) {
        Err(common) => Fetched::Failed(whole(F::kind(common))),
        Ok(None) => Fetched::Dropped,
        Ok(Some(bytes)) if previous.is_some_and(|previous| **previous == *bytes) => Fetched::Unchanged,
        Ok(Some(bytes)) => {
            let table = parse(&bytes, feed);
            Fetched::Changed(bytes.into(), table)
        }
    }
}

/// The index of the column called `name`, if there is exactly one: a repeated one is ambiguous.
pub(crate) fn column(header: &StringRecord, name: &str) -> Option<usize> {
    let mut found = header.iter().enumerate().filter(|(_, column)| *column == name);
    match (found.next(), found.next()) {
        (Some((index, _)), None) => Some(index),
        _ => None,
    }
}

/// As [`column`], for a column a file may leave out: `None` only if it is repeated.
pub(crate) fn optional_column(header: &StringRecord, name: &str) -> Option<Option<usize>> {
    if header.iter().any(|column| column == name) {
        column(header, name).map(Some)
    } else {
        Some(None)
    }
}

/// Only instants the journal can represent exactly.
pub(crate) fn timestamp(at: jiff::Timestamp) -> Option<Timestamp> {
    i64::try_from(at.as_nanosecond())
        .ok()
        .map(Timestamp::from_unix_nanos)
}

/// The line a CSV error is on.
pub(crate) fn line_of(error: &csv::Error) -> Option<u64> {
    error.position().map(csv::Position::line)
}

/// A CSV reader over `bytes`, which must end with a line break.
pub(crate) fn csv_reader(bytes: &[u8]) -> Result<Reader<&[u8]>, Common> {
    // A writer that has not finished may have cut the last number short.
    if bytes.last() != Some(&b'\n') {
        return Err(Common::Incomplete);
    }
    Ok(ReaderBuilder::new().trim(Trim::All).from_reader(bytes))
}

/// What a row of one id came to.
enum Entry {
    /// The index in `rows` of the item the id has.
    Accepted(usize),
    /// Two rows of the id differ, or one of them is refused: none is used.
    Left,
}

/// Validate every row. Two rows of one id that are the same are one item; two that differ,
/// or one of which is refused, are both left out.
pub(crate) fn parse<F: Feed>(bytes: &[u8], feed: &F) -> Result<Table<F>, Refused<F::Kind>> {
    let malformed = |row| Refused {
        kind: F::kind(Common::Malformed),
        row,
    };
    let mut reader = csv_reader(bytes).map_err(|common| whole(F::kind(common)))?;
    let header = reader.headers().map_err(|error| malformed(line_of(&error)))?;
    let columns = F::columns(header).ok_or_else(|| malformed(None))?;
    let mut refused = Vec::new();
    let mut rows: Vec<Option<Row<F::Item>>> = Vec::new();
    let mut ids: BTreeMap<F::Id, Entry> = BTreeMap::new();
    let conflict = |line| Refused {
        kind: F::kind(Common::Conflict),
        row: Some(line),
    };
    for (index, record) in reader.records().enumerate() {
        let record = record.map_err(|error| malformed(line_of(&error)))?;
        if u64::try_from(index).map_or(true, |index| index >= u64::from(feed.max_rows())) {
            return Err(whole(F::kind(Common::TooManyRows)));
        }
        let line = record.position().map_or(0, csv::Position::line);
        let refuse = |kind| Refused {
            kind,
            row: Some(line),
        };
        let Some(id) = F::id(&record, &columns) else {
            refused.push(refuse(F::kind(Common::BadId)));
            continue;
        };
        let accepted = match feed.item(&record, &columns, id) {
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
                rows.push(Some(Row { item: accepted, line }));
            }
            Some(Entry::Left) => refused.push(conflict(line)),
            Some(Entry::Accepted(at)) => {
                let at = *at;
                if rows
                    .get(at)
                    .and_then(Option::as_ref)
                    .is_some_and(|row| row.item != accepted)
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
        items: rows.into_iter().flatten().collect(),
        refused,
    })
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

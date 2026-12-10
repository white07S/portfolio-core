//! Reading the whole file, then validating it: a read yields every row's verdict or none.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{ErrorKind, Read as _, Take};
use std::path::Path;
use std::time::SystemTime;

use csv::{ReaderBuilder, StringRecord, Trim};
use ids::InstrumentId;
use jiff::civil::Date;
use money::{Price, Size};
use rust_decimal::Decimal;

use crate::{ClosesFaultKind, ClosesSettings};

/// More bytes than a row of a sensible export needs; with `max_rows` it bounds the read.
const ROW_BYTES: u64 = 512;

/// What a file says of one instrument on one date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Close {
    pub(crate) price: Price,
    /// Zero if the file has no volume.
    pub(crate) volume: Size,
    /// The line of the file.
    pub(crate) row: u64,
}

impl Close {
    pub(crate) fn same_values(&self, other: &Self) -> bool {
        (self.price, self.volume) == (other.price, other.volume)
    }
}

/// A refusal, of one row or of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refused {
    pub(crate) kind: ClosesFaultKind,
    pub(crate) row: Option<u64>,
}

fn whole(kind: ClosesFaultKind) -> Refused {
    Refused { kind, row: None }
}

/// The accepted closes and the refused rows.
#[derive(Debug, Default)]
pub(crate) struct Table {
    pub(crate) closes: BTreeMap<(InstrumentId, Date), Close>,
    pub(crate) refused: Vec<Refused>,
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
            ClosesFaultKind::Missing
        } else {
            ClosesFaultKind::Unreadable
        })
    };
    // Looked at before it is opened: opening a pipe would wait for its writer.
    if !std::fs::metadata(path).map_err(failed)?.is_file() {
        return Err(whole(ClosesFaultKind::Unreadable));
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
        return Err(whole(ClosesFaultKind::TooLarge));
    }
    Ok(Some(bytes))
}

/// Where each column the reader takes is.
struct Columns {
    instrument: usize,
    date: usize,
    close: usize,
    volume: Option<usize>,
}

impl Columns {
    fn find(header: &StringRecord, field: &str) -> Option<Self> {
        let find = |name: &str| {
            let mut found = header.iter().enumerate().filter(|(_, column)| *column == name);
            match (found.next(), found.next()) {
                (found, None) => Some(found.map(|(index, _)| index)),
                (_, Some(_)) => None,
            }
        };
        Some(Self {
            instrument: find("instrument")??,
            date: find("date")??,
            close: find(field)??,
            volume: find("volume")?,
        })
    }
}

fn csv_refused(error: &csv::Error) -> Refused {
    Refused {
        kind: ClosesFaultKind::Malformed,
        row: error.position().map(csv::Position::line),
    }
}

/// Validate every row. Two rows of one instrument and date with the same values are one close;
/// with different values neither is taken.
pub(crate) fn parse(bytes: &[u8], settings: &ClosesSettings) -> Result<Table, Refused> {
    // A writer that has not finished may have cut the last number short.
    if bytes.last() != Some(&b'\n') {
        return Err(whole(ClosesFaultKind::Incomplete));
    }
    let mut reader = ReaderBuilder::new().trim(Trim::All).from_reader(bytes);
    let header = reader.headers().map_err(|error| csv_refused(&error))?;
    let columns = Columns::find(header, &settings.field).ok_or(whole(ClosesFaultKind::Malformed))?;
    let mut table = Table::default();
    let mut conflicted = Vec::new();
    for (index, record) in reader.records().enumerate() {
        let record = record.map_err(|error| csv_refused(&error))?;
        if u64::try_from(index).map_or(true, |index| index >= u64::from(settings.max_rows)) {
            return Err(whole(ClosesFaultKind::TooManyRows));
        }
        let row = record.position().map_or(0, csv::Position::line);
        match close(&record, &columns, settings, row) {
            Ok((key, close)) => {
                if conflicted.contains(&key) {
                    table.refused.push(Refused {
                        kind: ClosesFaultKind::Conflict,
                        row: Some(row),
                    });
                } else if let Some(earlier) = table.closes.get(&key) {
                    if !earlier.same_values(&close) {
                        table.closes.remove(&key);
                        conflicted.push(key);
                        table.refused.push(Refused {
                            kind: ClosesFaultKind::Conflict,
                            row: Some(row),
                        });
                    }
                } else {
                    table.closes.insert(key, close);
                }
            }
            Err(kind) => table.refused.push(Refused { kind, row: Some(row) }),
        }
    }
    Ok(table)
}

fn close(
    record: &StringRecord,
    columns: &Columns,
    settings: &ClosesSettings,
    row: u64,
) -> Result<((InstrumentId, Date), Close), ClosesFaultKind> {
    let cell = |index: usize| record.get(index).unwrap_or_default();
    let instrument = *settings
        .instruments
        .get(cell(columns.instrument))
        .ok_or(ClosesFaultKind::UnknownSymbol)?;
    let date = Date::strptime("%Y-%m-%d", cell(columns.date)).map_err(|_| ClosesFaultKind::BadDate)?;
    let price = Decimal::from_str_exact(cell(columns.close))
        .ok()
        .and_then(|value| Price::from_decimal(value).ok())
        .ok_or(ClosesFaultKind::BadClose)?;
    let volume = match columns.volume.map(cell) {
        None | Some("") => Decimal::ZERO,
        Some(text) => Decimal::from_str_exact(text).map_err(|_| ClosesFaultKind::BadVolume)?,
    };
    let volume = Size::from_decimal(volume).map_err(|_| ClosesFaultKind::BadVolume)?;
    Ok(((instrument, date), Close { price, volume, row }))
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::path::Path;

    use super::read_with;

    const OLD: &[u8] = b"instrument,date,close\nACME,2026-01-05,101\n";
    const NEW: &[u8] = b"instrument,date,close\nACME,2026-01-05,2025\nACME,2026-01-06,2026\n";

    /// A read of the file during which `replace` runs, after the header and part of the row.
    fn read_while(path: &Path, replace: impl FnOnce()) -> Option<Vec<u8>> {
        read_with(path, 8, |file, bytes| {
            file.by_ref().take(30).read_to_end(bytes)?;
            replace();
            file.read_to_end(bytes).map(drop)
        })
        .unwrap()
    }

    #[test]
    fn a_file_replaced_during_a_read_is_not_half_read() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("closes.csv");

        // Written over in place: the bytes read are part old and part new, so none is used.
        std::fs::write(&path, OLD).unwrap();
        assert_eq!(read_while(&path, || std::fs::write(&path, NEW).unwrap()), None);

        // Renamed over: the open file is still the old one, and all of it is read.
        std::fs::write(&path, OLD).unwrap();
        let beside = directory.path().join("closes.new");
        std::fs::write(&beside, NEW).unwrap();
        let replace = || std::fs::rename(&beside, &path).unwrap();
        assert_eq!(read_while(&path, replace).as_deref(), Some(OLD));
        assert_eq!(read_while(&path, || ()).as_deref(), Some(NEW));
    }
}

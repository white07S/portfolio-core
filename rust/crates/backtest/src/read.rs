use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use clock::Timestamp;
use csv::{ReaderBuilder, StringRecord, Trim};
use data_engine::ContinuitySetting;
use ids::InstrumentId;
use market_data::{Aggressor, Bar, Header, Quote, SourceTag, Trade};
use money::{Price, Quantity, Size};
use rust_decimal::Decimal;

use crate::{AccountingFiles, Event, Recorded, Recording, RecordingHeader};

const HEADER_FILE: &str = "recording.json";
const MOVEMENTS_FILE: &str = "movements.csv";
const ADOPTIONS_FILE: &str = "adoptions.csv";

/// Why a recording was refused, where, and in which file. `row` is the line of the file, so the
/// column names are row 1 and the first event is row 2; it is absent when the file as a whole
/// is at fault.
#[derive(Debug, thiserror::Error)]
#[error("{}{}: {reason}", file.display(), row.map(|row| format!(" row {row}")).unwrap_or_default())]
pub struct Refusal {
    pub file: PathBuf,
    pub row: Option<u64>,
    pub reason: RefusalReason,
}

#[derive(Debug, thiserror::Error)]
pub enum RefusalReason {
    #[error("cannot read: {0}")]
    Unreadable(String),
    #[error("unsupported header: {0}")]
    BadHeader(String),
    #[error("columns must be exactly {expected}")]
    Columns { expected: String },
    #[error("wrong number of fields")]
    FieldCount,
    #[error("{column} {value:?} is not {wanted}")]
    BadValue {
        column: &'static str,
        value: String,
        wanted: &'static str,
    },
    #[error("{column} must be empty for a source with {continuity}")]
    UnexpectedValue {
        column: &'static str,
        continuity: &'static str,
    },
    #[error("{column} is missing")]
    Missing { column: &'static str },
    #[error("source {0} is not in the recording header")]
    UnknownSource(u16),
    #[error("instrument {0} is not in the recording header")]
    UnknownInstrument(String),
    #[error("a quote side needs both its price and its size, or neither")]
    HalfSide,
    #[error("event time {now} is before {before} in the same stream")]
    TimeRegression { now: i64, before: i64 },
    #[error("sequence {now} does not follow {before} in the same stream")]
    SequenceNotIncreasing { now: u64, before: u64 },
    #[error("bar open time {open} is not before its close time {close}")]
    BarTimes { open: i64, close: i64 },
}

/// Reads `recording.json` and the optional `quotes.csv`, `trades.csv` and `bars.csv` of `dir`,
/// and notes whether `movements.csv` and `adoptions.csv` are there.
///
/// Stops at the first refusal. Nothing is sorted, repaired or rounded: a recording that is not
/// already in order within each stream is refused. The streams are one per source, instrument
/// and kind.
pub fn read_recording(dir: &Path) -> Result<Recording, Refusal> {
    let header = read_header(&dir.join(HEADER_FILE))?;
    let mut events = Vec::new();
    for kind in &KINDS {
        let path = dir.join(kind.file);
        match path.try_exists() {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => return Err(refuse(&path, None, RefusalReason::Unreadable(e.to_string()))),
        }
        events.extend(read_events(&path, kind, &header)?);
    }
    // Stable: equal times keep their file order.
    events.sort_by_key(|recorded| recorded.event.event_time());
    let accounting = AccountingFiles {
        movements: present(dir, MOVEMENTS_FILE)?,
        adoptions: present(dir, ADOPTIONS_FILE)?,
    };
    Ok(Recording {
        header,
        events,
        accounting,
    })
}

/// The path of `name` in `dir`, if the recording has that file. Its rows are read, and refused,
/// by the accounting-file readers when a run starts.
fn present(dir: &Path, name: &str) -> Result<Option<PathBuf>, Refusal> {
    let path = dir.join(name);
    match path.try_exists() {
        Ok(true) => Ok(Some(path)),
        Ok(false) => Ok(None),
        Err(e) => Err(refuse(&path, None, RefusalReason::Unreadable(e.to_string()))),
    }
}

fn refuse(file: &Path, row: Option<u64>, reason: RefusalReason) -> Refusal {
    Refusal {
        file: file.to_owned(),
        row,
        reason,
    }
}

fn read_header(path: &Path) -> Result<RecordingHeader, Refusal> {
    let bytes =
        std::fs::read(path).map_err(|e| refuse(path, None, RefusalReason::Unreadable(e.to_string())))?;
    let header: RecordingHeader = serde_json::from_slice(&bytes)
        .map_err(|e| refuse(path, None, RefusalReason::BadHeader(e.to_string())))?;
    if header.version != 1 {
        let reason = format!("version {} (only 1 exists)", header.version);
        return Err(refuse(path, None, RefusalReason::BadHeader(reason)));
    }
    if let Some(repeated) = header.duplicate() {
        let reason = format!("{repeated} is declared twice");
        return Err(refuse(path, None, RefusalReason::BadHeader(reason)));
    }
    Ok(header)
}

#[derive(Clone, Copy)]
enum Kind {
    Quote,
    Trade,
    Bar,
}

struct KindSpec {
    kind: Kind,
    file: &'static str,
    /// Column names in file order.
    columns: &'static [&'static str],
}

const COMMON: [&str; 4] = ["source", "instrument", "event_time", "sequence"];

static KINDS: [KindSpec; 3] = [
    KindSpec {
        kind: Kind::Quote,
        file: "quotes.csv",
        columns: &[
            COMMON[0],
            COMMON[1],
            COMMON[2],
            COMMON[3],
            "bid_price",
            "bid_size",
            "ask_price",
            "ask_size",
        ],
    },
    KindSpec {
        kind: Kind::Trade,
        file: "trades.csv",
        columns: &[
            COMMON[0],
            COMMON[1],
            COMMON[2],
            COMMON[3],
            "price",
            "quantity",
            "aggressor",
        ],
    },
    KindSpec {
        kind: Kind::Bar,
        file: "bars.csv",
        columns: &[
            COMMON[0],
            COMMON[1],
            COMMON[2],
            COMMON[3],
            "open_time",
            "open",
            "high",
            "low",
            "close",
            "volume",
        ],
    },
];

/// The last accepted time and sequence of one stream.
#[derive(Default)]
struct Cursor {
    time: Option<i64>,
    sequence: Option<u64>,
}

/// One row, with its fields reachable by column name.
struct Row<'a> {
    record: &'a StringRecord,
    spec: &'static KindSpec,
}

impl Row<'_> {
    fn text(&self, column: &'static str) -> &str {
        self.spec
            .columns
            .iter()
            .position(|name| *name == column)
            .and_then(|at| self.record.get(at))
            .unwrap_or_default()
    }

    fn required(&self, column: &'static str) -> Result<&str, RefusalReason> {
        match self.text(column) {
            "" => Err(RefusalReason::Missing { column }),
            value => Ok(value),
        }
    }

    fn parse<T: FromStr>(&self, column: &'static str, wanted: &'static str) -> Result<T, RefusalReason> {
        let value = self.required(column)?;
        value.parse().map_err(|_| RefusalReason::BadValue {
            column,
            value: value.to_owned(),
            wanted,
        })
    }

    fn time(&self, column: &'static str) -> Result<i64, RefusalReason> {
        self.parse(column, "an integer count of nanoseconds since the Unix epoch")
    }

    fn decimal(&self, column: &'static str) -> Result<Decimal, RefusalReason> {
        // Exact: a value beyond the decimal's precision is refused, never rounded.
        let value = self.required(column)?;
        Decimal::from_str_exact(value).map_err(|_| bad(column, value, "a decimal number held exactly"))
    }

    fn price(&self, column: &'static str) -> Result<Price, RefusalReason> {
        let value = self.decimal(column)?;
        Price::from_decimal(value).map_err(|_| bad(column, self.text(column), "a price in range"))
    }

    fn quantity(&self, column: &'static str) -> Result<Quantity, RefusalReason> {
        let value = self.decimal(column)?;
        Quantity::from_decimal(value)
            .map_err(|_| bad(column, self.text(column), "a positive quantity in range"))
    }

    fn size(&self, column: &'static str) -> Result<Size, RefusalReason> {
        let value = self.decimal(column)?;
        Size::from_decimal(value).map_err(|_| bad(column, self.text(column), "a size of zero or more"))
    }

    /// A quote side: both fields or neither.
    fn side(
        &self,
        price: &'static str,
        size: &'static str,
    ) -> Result<Option<(Price, Quantity)>, RefusalReason> {
        match (self.text(price), self.text(size)) {
            ("", "") => Ok(None),
            ("", _) | (_, "") => Err(RefusalReason::HalfSide),
            _ => Ok(Some((self.price(price)?, self.quantity(size)?))),
        }
    }
}

fn bad(column: &'static str, value: &str, wanted: &'static str) -> RefusalReason {
    RefusalReason::BadValue {
        column,
        value: value.to_owned(),
        wanted,
    }
}

fn read_events(
    path: &Path,
    spec: &'static KindSpec,
    header: &RecordingHeader,
) -> Result<Vec<Recorded>, Refusal> {
    let file = File::open(path).map_err(|e| refuse(path, None, RefusalReason::Unreadable(e.to_string())))?;
    let mut reader = ReaderBuilder::new()
        .trim(Trim::All)
        .has_headers(true)
        .from_reader(file);
    let names = reader
        .headers()
        .map_err(|e| refuse(path, Some(1), RefusalReason::Unreadable(e.to_string())))?;
    if !names.iter().eq(spec.columns.iter().copied()) {
        let expected = spec.columns.join(",");
        return Err(refuse(path, Some(1), RefusalReason::Columns { expected }));
    }
    let mut cursors: BTreeMap<(u16, InstrumentId), Cursor> = BTreeMap::new();
    let mut events = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|e| {
            let row = e.position().map(csv::Position::line);
            let reason = if matches!(e.kind(), csv::ErrorKind::UnequalLengths { .. }) {
                RefusalReason::FieldCount
            } else {
                RefusalReason::Unreadable(e.to_string())
            };
            refuse(path, row, reason)
        })?;
        let row = record.position().map(csv::Position::line);
        let recorded = read_row(
            &Row {
                record: &record,
                spec,
            },
            header,
            &mut cursors,
        )
        .map_err(|reason| refuse(path, row, reason))?;
        events.push(recorded);
    }
    Ok(events)
}

fn read_row(
    row: &Row<'_>,
    header: &RecordingHeader,
    cursors: &mut BTreeMap<(u16, InstrumentId), Cursor>,
) -> Result<Recorded, RefusalReason> {
    let tag: u16 = row.parse("source", "a source tag from 0 to 65535")?;
    let source = header.source(tag).ok_or(RefusalReason::UnknownSource(tag))?;
    let name = row.required("instrument")?;
    let instrument = InstrumentId::new(name).map_err(|_| bad("instrument", name, "a valid instrument id"))?;
    if !header.instruments.contains(&instrument) {
        return Err(RefusalReason::UnknownInstrument(name.to_owned()));
    }
    let time = row.time("event_time")?;
    let sequence = match (source.continuity, row.text("sequence")) {
        (ContinuitySetting::Native, "") => return Err(RefusalReason::Missing { column: "sequence" }),
        (ContinuitySetting::Native, _) => Some(row.parse::<u64>("sequence", "a whole number")?),
        (ContinuitySetting::IngressCounter, "") => None,
        (ContinuitySetting::IngressCounter, _) => {
            return Err(RefusalReason::UnexpectedValue {
                column: "sequence",
                continuity: "ingress_counter continuity",
            });
        }
    };

    let stream = cursors.entry((tag, instrument)).or_default();
    if let Some(before) = stream.time.filter(|before| time < *before) {
        return Err(RefusalReason::TimeRegression { now: time, before });
    }
    if let (Some(now), Some(before)) = (sequence, stream.sequence)
        && now <= before
    {
        return Err(RefusalReason::SequenceNotIncreasing { now, before });
    }

    // A recording has no receive time; the run stamps it, and the event time stands in until then.
    let at = Timestamp::from_unix_nanos(time);
    let head = Header::new(instrument, SourceTag::new(tag), at, at);
    let event = match row.spec.kind {
        Kind::Quote => Event::Quote(Quote::new(
            head,
            row.side("bid_price", "bid_size")?,
            row.side("ask_price", "ask_size")?,
        )),
        Kind::Trade => Event::Trade(Trade::new(
            head,
            row.price("price")?,
            row.quantity("quantity")?,
            aggressor(row.required("aggressor")?)?,
        )),
        Kind::Bar => {
            let open_time = row.time("open_time")?;
            if open_time >= time {
                return Err(RefusalReason::BarTimes {
                    open: open_time,
                    close: time,
                });
            }
            Event::Bar(Bar::new(
                head,
                Timestamp::from_unix_nanos(open_time),
                row.price("open")?,
                row.price("high")?,
                row.price("low")?,
                row.price("close")?,
                row.size("volume")?,
            ))
        }
    };
    stream.time = Some(time);
    stream.sequence = sequence.or(stream.sequence);
    Ok(Recorded { event, sequence })
}

fn aggressor(value: &str) -> Result<Aggressor, RefusalReason> {
    match value {
        "buy" => Ok(Aggressor::Buy),
        "sell" => Ok(Aggressor::Sell),
        "unknown" => Ok(Aggressor::Unknown),
        other => Err(bad("aggressor", other, "buy, sell or unknown")),
    }
}

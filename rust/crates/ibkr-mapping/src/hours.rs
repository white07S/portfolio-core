//! The broker's session text as typed sessions. The broker lists about six days in the contract's
//! time zone: `20260105:0900-20260105:1700;20260104:CLOSED;...`; an empty item is skipped. Dates and
//! times are read by jiff's `strptime`; only the item shape is split here.

use connector_wire::data::Session;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;

/// More items than the broker ever sends (about six days).
const MAX_ITEMS: usize = 60;

/// Why a time zone or a session text is not read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HoursError(String);

/// The broker still names some zones by legacy ids that current tz data keeps only as links (or
/// not at all): each maps to the zone tz data itself links it to.
fn canonical(time_zone: &str) -> Option<&'static str> {
    match time_zone {
        "MET" | "CET" => Some("Europe/Brussels"),
        "US/Eastern" | "EST5EDT" => Some("America/New_York"),
        "GB" => Some("Europe/London"),
        _ => None,
    }
}

/// The zone the broker names, from the zone data bundled with jiff.
pub fn zone(time_zone: &str) -> Result<TimeZone, HoursError> {
    TimeZone::get(time_zone)
        .or_else(|e| match canonical(time_zone) {
            Some(c) => TimeZone::get(c),
            None => Err(e),
        })
        .map_err(|e| HoursError(format!("time zone {time_zone}: {e}")))
}

fn stamp(text: &str, tz: &TimeZone) -> Result<jiff::Timestamp, HoursError> {
    // strptime accepts short fields (`2026111` as 2026-01-11); the broker's are fixed width.
    if text.len() != "YYYYMMDD:HHMM".len() {
        return Err(HoursError(format!("bad time {text:?}")));
    }
    let civil =
        DateTime::strptime("%Y%m%d:%H%M", text).map_err(|e| HoursError(format!("bad time {text:?}: {e}")))?;
    civil
        .to_zoned(tz.clone())
        .map(|z| z.timestamp())
        .map_err(|e| HoursError(format!("bad time {text:?}: {e}")))
}

/// The sessions in the broker's hours text, given the contract's time-zone id.
pub fn sessions(text: &str, time_zone: &str) -> Result<Vec<Session>, HoursError> {
    let tz = zone(time_zone)?;
    let mut out = Vec::new();
    for item in text.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if out.len() >= MAX_ITEMS {
            return Err(HoursError("too many sessions".into()));
        }
        if let Some(d) = item.strip_suffix(":CLOSED") {
            if d.len() != "YYYYMMDD".len() {
                return Err(HoursError(format!("bad date in {item:?}")));
            }
            let date =
                Date::strptime("%Y%m%d", d).map_err(|e| HoursError(format!("bad date in {item:?}: {e}")))?;
            out.push(Session::Closed { date });
            continue;
        }
        let (a, b) = item
            .split_once('-')
            .ok_or_else(|| HoursError(format!("bad session {item:?}")))?;
        let from = stamp(a, &tz)?;
        let to = stamp(b, &tz)?;
        if to <= from {
            return Err(HoursError(format!("session {item:?} ends before it starts")));
        }
        let date = from.to_zoned(tz.clone()).date();
        out.push(Session::Open { date, from, to });
    }
    Ok(out)
}

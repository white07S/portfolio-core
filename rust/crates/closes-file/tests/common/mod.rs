//! A made-up venue with four daily bars of `ACME`, a broker source (tag 2) that supplies the
//! reference and the closes source (tag 3).

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    reason = "shared by test files, each using some; tests fail by panicking"
)]

use std::future::poll_fn;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use cache::State;
use clock::{Clock, Timestamp};
use closes_file::{ClosesFault, ClosesSettings, ClosesSource};
use data_engine::{DataConfig, DataState};
use ids::{InstrumentId, VenueId};
use node_runtime::{Arrivals, External};
use timers::{BarIntervals, BarScheduleId, Calendar, Interval, Listing, SessionId, SessionIntervals};
use tokio::sync::mpsc;

#[allow(dead_code, reason = "shared with the data tests; these files use some of it")]
#[path = "../../../data-engine/tests/common/mod.rs"]
pub mod data;

pub const HOUR: i64 = 3_600 * 1_000_000_000;
pub const CLOSE: i64 = 21 * HOUR;
pub const MAX_ROWS: u32 = 8;

/// `offset` after the start of the day `day` days after 2026-01-05 (UTC).
pub fn at(day: i64, offset: i64) -> i64 {
    (20_458 + day) * 24 * HOUR + offset
}

pub fn acme() -> InstrumentId {
    InstrumentId::new("ACME").unwrap()
}

pub fn data_settings() -> String {
    let stream = |source: u16, grace: i64| {
        format!(
            r#"{{"source": {source}, "instrument": "ACME", "revision": 1, "kind": "bar",
                "bar_interval": 1, "continuity": "ingress_counter", "generation": 1,
                "baseline_sequence": 0, "bar_schedule": 1, "bar_grace": {grace},
                "bounds": {{"min_price": "1", "max_price": "1000", "max_quantity": "100000"}}}}"#
        )
    };
    format!(
        r#"{{"capacity": {{"instruments": 1, "revisions": 2, "streams": 2}},
            "streams": [{}, {}],
            "references": [{{"instrument": "ACME", "source": 2, "field": "bar_close", "bar_interval": 1}}]}}"#,
        stream(2, HOUR),
        stream(3, 2 * HOUR),
    )
}

pub fn data_config(settings: &str) -> DataConfig {
    let session = SessionId::new(1);
    let days: Vec<Interval> = (0..4)
        .map(|day| Interval {
            start: Timestamp::from_unix_nanos(at(day, 14 * HOUR)),
            end: Timestamp::from_unix_nanos(at(day, CLOSE)),
        })
        .collect();
    let calendar = Calendar::new(
        1,
        Interval {
            start: Timestamp::from_unix_nanos(at(0, 0)),
            end: Timestamp::from_unix_nanos(at(5, 0)),
        },
        vec![SessionIntervals {
            id: session,
            intervals: days.clone(),
        }],
        vec![Listing {
            venue: VenueId::new("XTST").unwrap(),
            instrument: acme(),
            session,
        }],
    )
    .unwrap()
    .with_bars(vec![BarIntervals {
        id: BarScheduleId::new(1),
        session,
        intervals: days,
    }])
    .unwrap();
    let mut config = data::config_of(serde_json::from_str(settings).unwrap());
    config.calendar = Arc::new(calendar);
    config
}

pub fn state(settings: &str) -> DataState {
    DataState::try_new(&data_config(settings)).unwrap()
}

pub fn settings(path: &str) -> ClosesSettings {
    serde_json::from_value(serde_json::json!({
        "path": path, "source_tag": 3, "instruments": {"ACME": "ACME"}, "field": "close",
        "poll_interval": 1, "max_rows": MAX_ROWS,
    }))
    .unwrap()
}

pub struct Wound(AtomicI64);

impl Wound {
    pub fn new(at: i64) -> Self {
        Self(AtomicI64::new(at))
    }
    pub fn set(&self, at: i64) {
        self.0.store(at, Ordering::SeqCst);
    }
    /// Every later reading panics.
    pub fn fail(&self) {
        self.set(i64::MIN);
    }
}

impl Clock for Wound {
    fn now(&self) -> Timestamp {
        let at = self.0.load(Ordering::SeqCst);
        assert_ne!(at, i64::MIN, "made up");
        Timestamp::from_unix_nanos(at)
    }
}

/// A started source over a file in its own directory.
pub struct Run {
    pub source: ClosesSource,
    pub faults: mpsc::Receiver<ClosesFault>,
    pub clock: Arc<Wound>,
    pub path: PathBuf,
    directory: tempfile::TempDir,
}

impl Run {
    pub fn new(content: &str, now: i64) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("closes.csv");
        std::fs::write(&path, content).unwrap();
        let clock = Arc::new(Wound::new(now));
        let (source, faults) = ClosesSource::start(
            &settings(path.to_str().unwrap()),
            &state(&data_settings()),
            clock.clone(),
        )
        .unwrap();
        Self {
            source,
            faults,
            clock,
            path,
            directory,
        }
    }

    /// Replace the file as a writer should: write beside it, then rename over it.
    pub fn write(&self, content: &str) {
        let beside = self.directory.path().join("closes.new");
        std::fs::write(&beside, content).unwrap();
        std::fs::rename(beside, &self.path).unwrap();
    }

    pub async fn next(&mut self) -> External {
        let next = poll_fn(|context| self.source.poll_input(context));
        tokio::time::timeout(Duration::from_secs(10), next).await.unwrap()
    }

    pub async fn fault(&mut self) -> ClosesFault {
        let next = self.faults.recv();
        tokio::time::timeout(Duration::from_secs(10), next)
            .await
            .unwrap()
            .unwrap()
    }

    /// Nothing more arrives over many polls of the file.
    pub async fn assert_quiet(&mut self) {
        let next = poll_fn(|context| self.source.poll_input(context));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), next)
                .await
                .is_err()
        );
        assert!(self.faults.try_recv().is_err());
    }
}

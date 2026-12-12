//! A made-up book (`V1`, `A1`, with dollars and yen), the settings of its source (tag 1) and a
//! started source over a file in its own directory.

#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::panic,
    reason = "shared by test files, each using some; tests fail by panicking"
)]

use std::future::poll_fn;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use clock::{Clock, Timestamp};

use accounting_file::{
    AdoptionsSettings, ClassificationsSettings, MovementsFault, MovementsSettings, MovementsSource,
};
use node::{AccountingInput, Input};
use node_runtime::{Arrivals, External};
use portfolio::CashMovement;
use tokio::sync::mpsc;

pub const MAX_ROWS: u32 = 8;
/// Room for the fifteen lots of a holding and more.
pub const ADOPTION_ROWS: u32 = 32;
/// 2026-06-01T00:00:00Z: after every time the test files write, unless one is set ahead.
pub const NOW: i64 = 1_780_272_000_000_000_000;

/// A clock the test sets.
#[derive(Debug, Default)]
pub struct TestClock(AtomicI64);

impl TestClock {
    pub fn set(&self, nanos: i64) {
        self.0.store(nanos, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_unix_nanos(self.0.load(Ordering::SeqCst))
    }
}

pub const HEADER: &str = "id,kind,currency,amount,effective_at,evidence\n";

/// The `portfolio` settings with one book whose source 1 is bound for `kinds`.
pub fn portfolio(kinds: &[&str]) -> portfolio_engine::Settings {
    with_lots(kinds, 4)
}

/// [`portfolio`] whose positions hold up to `lots` lots.
pub fn with_lots(kinds: &[&str], lots: usize) -> portfolio_engine::Settings {
    with_limits(kinds, 2, lots)
}

/// [`portfolio`] whose book holds up to `positions` instruments of up to `lots` lots each.
pub fn with_limits(kinds: &[&str], positions: usize, lots: usize) -> portfolio_engine::Settings {
    serde_json::from_value(serde_json::json!({
        "books": [{
            "venue": "V1", "account": "A1",
            "opening_cash": [
                {"currency": "USD", "scale": 2, "amount": "1000"},
                {"currency": "JPY", "scale": 0, "amount": "0"}
            ],
            "limits": {"positions": positions, "lots_per_position": lots, "currencies": 2},
            "accounting_sources": [{"source": 1, "kinds": kinds}]
        }],
        "accounting_capacity": 16,
        "waiting_fee_capacity": 2,
        "fee_execution_grace": 100_000_000,
        "report_max_age": 100_000_000_000_u64,
        "capacity": {"report_rows": 8, "comparison_step": 8, "foreign_evidence": 4}
    }))
    .unwrap()
}

pub fn every_cash_kind() -> portfolio_engine::Settings {
    portfolio(&[
        "deposit",
        "withdrawal",
        "interest",
        "dividend",
        "charge",
        "conversion",
    ])
}

pub fn settings(path: &str) -> MovementsSettings {
    serde_json::from_value(serde_json::json!({
        "path": path, "source_tag": 1, "venue": "V1", "account": "A1",
        "poll_interval": 1, "max_rows": MAX_ROWS,
    }))
    .unwrap()
}

/// The movement an input carries.
pub fn movement_of(external: &External) -> CashMovement {
    let Input::Accounting(AccountingInput::Movement(movement)) = external.input() else {
        panic!("not a cash movement")
    };
    *movement
}

/// A started source over a file in its own directory.
pub struct Run {
    pub source: MovementsSource,
    pub faults: mpsc::Receiver<MovementsFault>,
    pub path: PathBuf,
    pub clock: Arc<TestClock>,
    directory: tempfile::TempDir,
}

impl Run {
    pub fn new(content: &str) -> Self {
        Self::with(content, &every_cash_kind())
    }

    pub fn with(content: &str, portfolio: &portfolio_engine::Settings) -> Self {
        Self::configured(content, portfolio, |_| ())
    }

    /// A run whose settings `change` has changed.
    pub fn configured(
        content: &str,
        portfolio: &portfolio_engine::Settings,
        change: impl FnOnce(&mut MovementsSettings),
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("movements.csv");
        std::fs::write(&path, content).unwrap();
        let clock = Arc::new(TestClock(AtomicI64::new(NOW)));
        let mut settings = settings(path.to_str().unwrap());
        change(&mut settings);
        let (source, faults) = MovementsSource::start(&settings, portfolio, clock.clone()).unwrap();
        Self {
            source,
            faults,
            path,
            clock,
            directory,
        }
    }

    /// Replace the file as a writer should: write beside it, then rename over it.
    pub fn write(&self, content: &str) {
        let beside = self.directory.path().join("movements.new");
        std::fs::write(&beside, content).unwrap();
        std::fs::rename(beside, &self.path).unwrap();
    }

    pub async fn next(&mut self) -> External {
        let next = poll_fn(|context| self.source.poll_input(context));
        tokio::time::timeout(Duration::from_secs(10), next).await.unwrap()
    }

    pub async fn fault(&mut self) -> MovementsFault {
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

/// The settings of the adoptions source for the file at `path`.
pub fn adoptions_settings(path: &str) -> AdoptionsSettings {
    serde_json::from_value(serde_json::json!({
        "path": path, "source_tag": 1, "venue": "V1", "account": "A1", "max_rows": ADOPTION_ROWS,
    }))
    .unwrap()
}

/// The settings of the classifications source for the file at `path`.
pub fn classifications_settings(path: &str) -> ClassificationsSettings {
    serde_json::from_value(serde_json::json!({
        "path": path, "source_tag": 1, "venue": "V1", "account": "A1",
        "poll_interval": 1, "max_rows": MAX_ROWS,
    }))
    .unwrap()
}

/// The instruments `ACME` and `OTHER`, in whole units, settled in dollars.
pub fn instruments() -> instruments::InstrumentSet {
    use instruments::{Instrument, InstrumentSpec, PriceSign, TickTable};
    let usd = money::Currency::new("USD", 2).unwrap();
    let entries = ["ACME", "OTHER"]
        .map(|name| Instrument {
            id: ids::InstrumentId::new(name).unwrap(),
            spec: InstrumentSpec::new(
                rust_decimal::Decimal::ONE,
                rust_decimal::Decimal::ONE,
                rust_decimal::Decimal::ZERO,
                usd,
                PriceSign::Positive,
            )
            .unwrap(),
            tick_table: TickTable::flat(rust_decimal::Decimal::ONE).unwrap(),
        })
        .to_vec();
    instruments::InstrumentSet::new(entries).unwrap()
}

/// A file in a directory of its own, which lasts as long as the value.
pub struct Written {
    pub path: PathBuf,
    _directory: tempfile::TempDir,
}

impl Written {
    pub fn new(content: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("file.csv");
        std::fs::write(&path, content).unwrap();
        Self {
            path,
            _directory: directory,
        }
    }

    pub fn path(&self) -> &str {
        self.path.to_str().unwrap()
    }
}

/// What no fault or error text of a source may carry: an account, a venue, a path, an amount.
pub fn assert_plain(text: &str) {
    for private in ["A1", "V1", "123456", "nonsense", ".csv", "/tmp", "file.csv"] {
        assert!(!text.contains(private), "{private} in {text}");
    }
}

/// Everything a source has ready now.
pub fn ready(source: &mut impl Arrivals) -> Vec<External> {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let mut found = Vec::new();
    while let std::task::Poll::Ready(external) = source.poll_input(&mut context) {
        found.push(external);
    }
    found
}

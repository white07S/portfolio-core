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
use std::time::Duration;

use movements_file::{MovementsFault, MovementsSettings, MovementsSource};
use node::{AccountingInput, Input};
use node_runtime::{Arrivals, External};
use portfolio::CashMovement;
use tokio::sync::mpsc;

pub const MAX_ROWS: u32 = 8;
pub const HEADER: &str = "id,kind,currency,amount,effective_at,evidence\n";

/// The `portfolio` settings with one book whose source 1 is bound for `kinds`.
pub fn portfolio(kinds: &[&str]) -> portfolio_engine::Settings {
    serde_json::from_value(serde_json::json!({
        "books": [{
            "venue": "V1", "account": "A1",
            "opening_cash": [
                {"currency": "USD", "scale": 2, "amount": "1000"},
                {"currency": "JPY", "scale": 0, "amount": "0"}
            ],
            "limits": {"positions": 2, "lots_per_position": 4, "currencies": 2},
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
    portfolio(&["deposit", "withdrawal", "interest", "dividend", "charge"])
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
    directory: tempfile::TempDir,
}

impl Run {
    pub fn new(content: &str) -> Self {
        Self::with(content, &every_cash_kind())
    }

    pub fn with(content: &str, portfolio: &portfolio_engine::Settings) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("movements.csv");
        std::fs::write(&path, content).unwrap();
        let (source, faults) = MovementsSource::start(&settings(path.to_str().unwrap()), portfolio).unwrap();
        Self {
            source,
            faults,
            path,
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

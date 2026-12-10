//! The command line of a backtest. A run's strategies are code, so the program is the caller's:
//! it supplies what the run is made of, and this reads the arguments and does what they ask.

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use controls_engine::Detector;
use ids::StrategyTag;
use journal::{BuildId, Deliveries, Journal};
use sim_venue::Script;
use strategy_engine::Strategy;

use crate::{
    Backtest, DriverError, Finished, NodeSetup, Refusal, RunSettings, Verify, VerifyError, read_recording,
    run,
};

/// The arguments of a backtest program.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(about = "Run a recorded history through a node and a simulated venue")]
pub struct Arguments {
    /// The directory of the recording
    pub recording: PathBuf,
    /// After the run, replay its journal from genesis and from a snapshot
    #[arg(long)]
    pub verify: bool,
}

/// What a run is made of besides its recording; the fields of [`Backtest`].
pub struct Composition<'a, F, J> {
    pub node: &'a NodeSetup,
    pub settings: &'a RunSettings,
    pub script: Script,
    /// Makes the run's strategies anew; the run and each replay start with their own.
    pub strategies: F,
    pub detectors: &'a [Arc<dyn Detector>],
    pub journal: J,
    pub runtime: node_runtime::Config,
    pub strategy_id: BuildId,
    pub build_id: BuildId,
}

/// Why the arguments' work was not done.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error(transparent)]
    Recording(#[from] Refusal),
    #[error(transparent)]
    Run(#[from] DriverError),
    #[error("the run's journal did not verify")]
    Verify(#[from] VerifyError),
}

impl Arguments {
    /// Reads the recording, runs it and, with `--verify`, checks the journal the run wrote as
    /// [`Finished::verify`] does.
    ///
    /// # Errors
    /// [`CommandError`] for a recording that is refused, a run that did not finish or a journal
    /// that did not verify.
    pub async fn run<S, F, J>(
        &self,
        mut composition: Composition<'_, F, J>,
    ) -> Result<Finished<J>, CommandError>
    where
        S: Strategy,
        F: FnMut() -> Vec<(StrategyTag, S)>,
        J: Journal + Deliveries + Send,
    {
        let recording = read_recording(&self.recording)?;
        let mut finished = run(Backtest {
            recording: &recording,
            node: composition.node,
            settings: composition.settings,
            script: composition.script,
            strategies: (composition.strategies)(),
            detectors: composition.detectors,
            journal: composition.journal,
            runtime: composition.runtime,
            strategy_id: composition.strategy_id,
            build_id: composition.build_id,
        })
        .await?;
        if self.verify {
            finished
                .verify(Verify {
                    node: composition.node,
                    strategies: composition.strategies,
                    detectors: composition.detectors,
                    runtime: &composition.runtime,
                    strategy_id: composition.strategy_id,
                    build_id: composition.build_id,
                })
                .await?;
        }
        Ok(finished)
    }
}

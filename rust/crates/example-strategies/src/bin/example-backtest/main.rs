//! Backtests the example strategies: `run` writes a journal, `report` reads one.

mod journal_file;
mod settings;

use std::error::Error;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use backtest::{Backtest, Verify, read_recording, report, run};
use clap::{Parser, Subcommand};
use example_strategies::MovingAverageCrossover;
use ids::StrategyTag;
use journal::{BuildId, Codec, Limits, ManifestId, MemoryStore, StreamId};
use market_data::SourceTag;
use sim_venue::Script;

use journal_file::{JournalFile, write_journal};
use settings::File;

/// The ids of every journal the tool writes, so that the same run writes the same bytes.
const STREAM: StreamId = StreamId::new([1; 16]);
const MANIFEST: ManifestId = ManifestId::new([1; 16]);
const BUILD: &str = concat!("example-strategies-", env!("CARGO_PKG_VERSION"));

#[derive(Parser)]
#[command(about = "Backtest the example strategies over a recording")]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a recording and write the journal of the run.
    Run {
        /// The directory of the recording.
        recording: PathBuf,
        /// The settings file.
        settings: PathBuf,
        /// The journal file to write; an existing one is replaced.
        journal: PathBuf,
        /// Replay the journal from genesis and from a snapshot, and fail on any difference.
        #[arg(long)]
        verify: bool,
    },
    /// Write the report of a journal, reading nothing else.
    Report {
        journal: PathBuf,
        /// Where `orders.csv`, `fills.csv`, `book.csv` and `summary.json` go.
        directory: PathBuf,
    },
}

/// The journal's limits. They are fixed, so that `report` needs the journal alone.
fn limits() -> Result<Limits, Box<dyn Error>> {
    Ok(Limits::new(1024, 256 * 1024, 4 * 1024 * 1024)?)
}

async fn backtest_run(
    recording: &Path,
    settings: &Path,
    journal: &Path,
    verify: bool,
) -> Result<(), Box<dyn Error>> {
    let file = File::read(settings)?;
    let recording = read_recording(recording)?;
    let (setup, strategies) = (file.setup(), file.strategies()?);
    let runtime = node_runtime::Config {
        stream: STREAM,
        manifest: MANIFEST,
        source: SourceTag::new(0),
        limits: limits()?,
        ingress: NonZeroUsize::MIN,
    };
    let build = BuildId::new(BUILD)?;
    let manifest = setup.manifest(STREAM, MANIFEST, build, build);
    let store = MemoryStore::new(Codec::new(limits()?), &manifest, file.capacity())?;
    let composed = |tags: &[StrategyTag]| -> Vec<(StrategyTag, MovingAverageCrossover)> {
        tags.iter().map(|tag| (*tag, MovingAverageCrossover)).collect()
    };
    let mut finished = run(Backtest {
        recording: &recording,
        node: &setup,
        settings: file.run_settings(),
        script: Script::new(),
        strategies: composed(&strategies),
        detectors: &[],
        journal: store,
        runtime,
        strategy_id: build,
        build_id: build,
    })
    .await?;
    write_journal(&mut finished.journal, limits()?, journal).await?;
    if finished.not_applied > 0 {
        return Err(format!("{} turns failed and were not applied", finished.not_applied).into());
    }
    println!("{} turns written to {}", finished.turns, journal.display());
    if verify {
        finished
            .verify(Verify {
                node: &setup,
                strategies: || composed(&strategies),
                detectors: &[],
                runtime: &runtime,
                strategy_id: build,
                build_id: build,
            })
            .await?;
        println!("verified: replayed from genesis and from a snapshot");
    }
    Ok(())
}

async fn execute(command: Command) -> Result<(), Box<dyn Error>> {
    match command {
        Command::Run {
            recording,
            settings,
            journal,
            verify,
        } => backtest_run(&recording, &settings, &journal, verify).await,
        Command::Report { journal, directory } => {
            let mut journal = JournalFile::open(&journal, limits()?)?;
            report(&mut journal, limits()?).await?.write(&directory)?;
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let result = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(Box::<dyn Error>::from)
        .and_then(|runtime| runtime.block_on(execute(arguments.command)));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            let mut source = error.source();
            while let Some(cause) = source {
                eprintln!("  caused by: {cause}");
                source = cause.source();
            }
            ExitCode::FAILURE
        }
    }
}

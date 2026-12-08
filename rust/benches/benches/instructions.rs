use gungraun::{
    Callgrind, EventKind, LibraryBenchmarkConfig, library_benchmark, library_benchmark_group, main,
};

#[path = "../baseline.rs"]
mod baseline;
#[path = "../collisions.rs"]
mod collisions;
#[path = "../turn.rs"]
mod turn;
#[path = "../valgrind.rs"]
mod valgrind;

use collisions::FullLedger;
use turn::Turns;

fn gate_counts() -> Result<bool, String> {
    let output = std::process::Command::new("valgrind")
        .arg("--version")
        .output()
        .map_err(|error| format!("cannot run valgrind --version: {error}"))?;
    if !output.status.success() {
        return Err(format!("valgrind --version failed: {}", output.status));
    }
    let version = String::from_utf8(output.stdout).map_err(|error| error.to_string())?;
    eprintln!(
        "{}; baseline Valgrind {} on {}",
        version.trim(),
        baseline::VALGRIND_VERSION,
        baseline::RUNNER_IMAGE
    );
    let gate = valgrind::gate_counts(
        &version,
        baseline::VALGRIND_VERSION,
        std::env::var_os("CI").is_some(),
    )?;
    if !gate {
        eprintln!("Valgrind major/minor differs: reporting instruction counts without gating.");
    }
    Ok(gate)
}

fn limit(instructions: u64) -> LibraryBenchmarkConfig {
    let mut config = LibraryBenchmarkConfig::default();
    match gate_counts() {
        Ok(true) => {
            config.tool(Callgrind::default().hard_limits([(EventKind::Ir, instructions)]));
        }
        Ok(false) => {}
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
    config
}

#[library_benchmark(config = limit(baseline::FIXED_ARITHMETIC))]
fn fixed_arithmetic() -> Result<(), money::MoneyError> {
    decision_checks::fixed_arithmetic()
}

#[library_benchmark(config = limit(baseline::ID_CONSTRUCTION))]
fn id_construction() {
    decision_checks::id_construction();
}

#[library_benchmark(config = limit(baseline::ID_COMPARISON))]
fn id_comparison() -> Result<(), ids::InvalidId> {
    decision_checks::id_comparison()
}

// The arguments are built, and the returned values dropped, outside the counted function.
#[library_benchmark]
#[bench::full(args = (Turns::new()), config = limit(baseline::TURN_APPLIED))]
fn turn_applied(mut turns: Turns) -> Turns {
    turns.applied();
    turns
}

#[library_benchmark]
#[bench::full(args = (Turns::new()), config = limit(baseline::TURN_FAILED))]
fn turn_failed(mut turns: Turns) -> Turns {
    turns.failed();
    turns
}

#[library_benchmark]
#[bench::full(args = (Turns::new()), config = limit(baseline::STATE_COPY))]
fn state_copy(mut turns: Turns) -> Turns {
    turns.copy_state();
    turns
}

#[library_benchmark]
#[bench::colliding(args = (), setup = FullLedger::colliding, config = limit(baseline::COLLIDING_LEDGER))]
#[bench::ordinary(args = (), setup = FullLedger::ordinary)]
fn full_ledger(mut full: FullLedger) -> FullLedger {
    full.lookups_and_recording();
    full
}

library_benchmark_group!(
    name = operations;
    benchmarks = fixed_arithmetic, id_construction, id_comparison, turn_applied, turn_failed, state_copy,
        full_ledger
);
main!(library_benchmark_groups = operations);

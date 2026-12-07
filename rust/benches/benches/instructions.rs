use gungraun::{
    Callgrind, EventKind, LibraryBenchmarkConfig, library_benchmark, library_benchmark_group, main,
};

#[path = "../baseline.rs"]
mod baseline;

fn limit(instructions: u64) -> LibraryBenchmarkConfig {
    let mut config = LibraryBenchmarkConfig::default();
    config.tool(Callgrind::default().hard_limits([(EventKind::Ir, instructions)]));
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

library_benchmark_group!(name = operations; benchmarks = fixed_arithmetic, id_construction, id_comparison);
main!(library_benchmark_groups = operations);

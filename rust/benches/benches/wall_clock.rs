use std::{hint::black_box, time::Instant};

#[expect(
    clippy::disallowed_methods,
    reason = "this benchmark measures elapsed time outside the decision turn"
)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let iterations = 100_000;
    let start = Instant::now();
    for _ in 0..iterations {
        black_box(decision_checks::fixed_arithmetic())?;
        decision_checks::id_construction();
        black_box(decision_checks::id_comparison())?;
    }
    println!(
        "{iterations} workload iterations: {} ns (informational, never gated)",
        start.elapsed().as_nanos()
    );
    Ok(())
}

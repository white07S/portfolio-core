// Maximum Callgrind Ir counts. See CONTRIBUTING.md before changing these limits.
// Rust 1.97.1, Gungraun 0.20.1, x86_64-unknown-linux-gnu.
// Measured on the GitHub-hosted runner, image version 20261129.29.1:
// https://github.com/white07S/portfolio-core/actions/runs/47932825841
// Default release profile, generic CPU. Measured counts plus 5%, rounded up.
pub(crate) const VALGRIND_VERSION: &str = "3.22.0";
pub(crate) const RUNNER_IMAGE: &str = "ubuntu-24.04 (20261129.29.1)";
pub(crate) const FIXED_ARITHMETIC: u64 = 436; // measured: 415
pub(crate) const ID_CONSTRUCTION: u64 = 4093; // measured: 3898
pub(crate) const ID_COMPARISON: u64 = 9936; // measured: 9462
// With the turn workloads in the same benchmark binary, the three counts above are unchanged:
// https://github.com/white07S/portfolio-core/actions/runs/48099951601 (id_comparison: 9462,
// the same as without them: https://github.com/white07S/portfolio-core/actions/runs/48095730451).
// Whole turns, measured on the same runner image and Valgrind, equal in three runs:
// https://github.com/white07S/portfolio-core/actions/runs/48110480406
// Re-measured on the same runner image and Valgrind after other changes grew the turn workloads
// (27_223 for the applied turn on main, 27_257 with adoption); the connector order events at
// version 2 add 36 to it. The three counts above are unchanged:
// https://github.com/white07S/portfolio-core/actions/runs/48913230097
pub(crate) const TURN_APPLIED: u64 = 28_658; // measured: 27_293
pub(crate) const TURN_FAILED: u64 = 45_225; // measured: 43_071
pub(crate) const STATE_COPY: u64 = 17_353; // measured: 16_526
// A full ledger of 32 colliding ids: two lookups and a recording. The same on a ledger of 32
// ordinary ids counts 12_055, so the worst case costs about ten times as much. Both were measured
// in https://github.com/white07S/portfolio-core/actions/runs/48124836214; the colliding count
// below is from the binary without the ordinary case:
// https://github.com/white07S/portfolio-core/actions/runs/48125879926
pub(crate) const COLLIDING_LEDGER: u64 = 133_625; // measured: 127_261

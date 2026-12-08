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
// Whole turns, measured on the same runner image and Valgrind:
// https://github.com/white07S/portfolio-core/actions/runs/48097076169
// The ledger's randomly seeded hash map moves these counts between runs: plus 25%, rounded up.
pub(crate) const TURN_APPLIED: u64 = 249_390; // measured: 199_512
pub(crate) const TURN_FAILED: u64 = 490_298; // measured: 392_238
pub(crate) const STATE_COPY: u64 = 240_782; // measured: 192_625

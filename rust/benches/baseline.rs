// Maximum Callgrind Ir counts. See CONTRIBUTING.md before changing these limits.
// Rust 1.97.1, Gungraun 0.20.1, Valgrind 3.24.0, x86_64-unknown-linux-gnu.
// Default release profile, generic CPU. Measured counts plus 5%, rounded up.
pub(crate) const FIXED_ARITHMETIC: u64 = 436; // measured: 415
pub(crate) const ID_CONSTRUCTION: u64 = 4079; // measured: 3884
pub(crate) const ID_COMPARISON: u64 = 9869; // measured: 9399

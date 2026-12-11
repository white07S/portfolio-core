# Deployment

These are libraries: there is nothing to deploy. A program depends on them at a pinned release,
by release tag or by `rev` as in the quick start, and commits its `Cargo.lock`. The minimum supported
Rust version is 1.97 (edition 2024); `rust/rust-toolchain.toml` pins the toolchain this
repository is built and tested with. `session-uds` needs a Unix platform and Tokio.

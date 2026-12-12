# node-app

Validate a node configuration before opening a journal or starting an adapter. This crate
currently provides configuration only. It cannot run a node, publish facts or send orders.

```rust,no_run
let config = node_app::Config::load("node.json")?;
for registration in config.registrations() {
    println!("{} {}", registration.tag, registration.implementation);
}
# Ok::<(), node_app::ConfigError>(())
```

For a document assembled in memory, call `Config::from_document(&bytes)`. Both entry points
decode the original JSON bytes, reject unknown and duplicate keys and return registrations in
ascending tag order. Resolve relative paths from the process working directory, including
when the document lives elsewhere. Errors identify the setting without printing its value.

## Configuration

Start with [minimal.json](examples/minimal.json) or [full.json](examples/full.json).
The [node settings](config-schema.json) cover `node` and optional `publication`. The
[configuration reference](../../../README.md#configuration) links the engine and adapter
schemas. Use the individual connector sections. The standalone connector schema groups
them with a required orders client.

- **Data only** uses an empty registration list and shadow delivery. Keep all six engines,
  at least one book, the mandatory controls, the session, current projections and the full
  audit log enabled. Each instrument has a daily bar stream with positive history and a
  pricing reference. The last calendar version supplies the active schedules. An optional
  `closes` stream has its own source and cannot supply prices for orders.
- **Full** adds registrations, `node.query_source`, `orders_client`, `facts`, `approval`
  and `operator` together. Bind one venue, up to 16 books and three publishers, one per
  signed endpoint and one for the connector. Authorize the connector for fees on each
  book. Add movements, adoptions and classifications independently with matching book
  authorizations. Shadow requires read-only access. Only the combination of `send` and
  `read_write` describes a sending configuration. Validation grants no trading permission.
- Either profile can omit `publication` to keep data local. Use `notify` for the HTTP
  destination. Omission reserves the destination for a caller-supplied poster at startup.

## Preparing the examples

Set `JOURNAL_URL` to the writer connection string. Put the current projector and audit
connection strings and the connector token in `secrets/current`, `secrets/audit` and
`secrets/connector`. Database and publication credentials accept either an environment
reference such as `{"env":"JOURNAL_URL"}` or a file reference such as
`{"file":"secrets/current"}`. Adapter fields ending in `_file` always take paths.
Use nonempty files with owner-only permissions, for example mode 0600.

The full example also needs `RELAY_URL`, the broker secrets in `secrets/facts`,
`secrets/approval`, `secrets/operator` and `secrets/relay`, and distinct base64 Ed25519
public keys in `secrets/approval.pub` and `secrets/operator.pub`. Only the owner may
write the public keys. Validation reads the references without retaining resolved secrets.
It does not check remote credentials, read accounting rows or contact a service.

Run `cargo test -p node-app --locked` from the Rust workspace to check both examples with
temporary files and environment variables. Run `just config-reference` at the repository root
to check the all-options manifest and the reference.

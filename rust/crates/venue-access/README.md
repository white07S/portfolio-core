# venue-access

A connection's validated access mode, independent of its broker, protocol and transport.
`Access::ReadOnly` is the default; `Access::ReadWrite` permits constructing write operations.
There is no write-only mode because reconciliation and halt rules require reads.

## Configuration and startup

| Setting | Type | Default | Accepted values |
|---|---|---|---|
| connection access | `Access` | `ReadOnly` | exactly `read_only` or `read_write` |

Parse a string from your configuration with `str::parse::<Access>()`. An invalid value returns
`InvalidAccess`; case changes, surrounding whitespace and empty strings are invalid too.
Use the default only for an absent setting, never for a malformed value:

```rust
use venue_access::{Access, InvalidAccess};

fn configured_access(raw: Option<&str>) -> Result<Access, InvalidAccess> {
    raw.map(str::parse).transpose().map(Option::unwrap_or_default)
}

assert_eq!(configured_access(None)?, Access::ReadOnly);
assert_eq!(configured_access(Some("read_write"))?, Access::ReadWrite);
assert_eq!(configured_access(Some("write_only")), Err(InvalidAccess));
# Ok::<(), InvalidAccess>(())
```

Before exposing the connection, obtain its actual mode through the venue adapter and call
`configured.check_reported(reported)?`. Either mismatch returns `AccessMismatch` with typed
`configured` and `reported` fields and a message naming both values. Propagate that error to
stop startup. If the venue cannot report a known mode, refuse startup; do not guess or use
`Access::default()` for its report. The helper compares modes; it does not query the venue or
authenticate its report.

## Construct only the operations the connection permits

In read-only mode, do not construct place, modify or cancel routes, clients or handles. A
write endpoint that checks the mode when called still exists and is not this pattern. In
read-write mode, construct those operations only after the startup check succeeds.

This minimal route registry illustrates the composition step. In an application, construct
and register the corresponding handlers in the same branches; keep write-capable clients out
of read-only handlers.

```rust
use venue_access::{Access, AccessMismatch};

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Positions,
    Place,
    Modify,
    Cancel,
}

fn routes(configured: Access, reported: Access) -> Result<Vec<Route>, AccessMismatch> {
    configured.check_reported(reported)?;
    let mut routes = vec![Route::Positions];
    match configured {
        Access::ReadOnly => {}
        Access::ReadWrite => routes.extend([Route::Place, Route::Modify, Route::Cancel]),
    }
    Ok(routes)
}

assert_eq!(routes(Access::ReadOnly, Access::ReadOnly)?, [Route::Positions]);
assert_eq!(
    routes(Access::ReadWrite, Access::ReadWrite)?,
    [Route::Positions, Route::Place, Route::Modify, Route::Cancel],
);
assert!(routes(Access::ReadOnly, Access::ReadWrite).is_err());
assert!(routes(Access::ReadWrite, Access::ReadOnly).is_err());
# Ok::<(), AccessMismatch>(())
```

Access is a construction-time policy, not a runtime safety switch. Kill switches, halts and
reconciliation remain mandatory code rules. On a read-write connection, cancel operations
remain available while a safety gate is closed; read-only connections have no cancel
operation in the first place. Changing access requires reconstructing the connection's
operations after a fresh venue check.

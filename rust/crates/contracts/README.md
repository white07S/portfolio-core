# contracts

`Envelope::decode` reads one JSON event from bytes. `Envelope::encode` writes one
line of JSON. The crate does no I/O. See the [version rules](src/lib.rs) and
[wire fixtures](tests/events.rs) for all event types.

## `node.data` version 1

Match `Event::NodeData(fact)` and then the four variants of `NodeData` below.
The envelope's `source` names the publisher. Its `occurred_at_ms` is the record's
processing time in Unix milliseconds. Inside `data`, a numeric `source` identifies
the market feed. Observation times are integer Unix nanoseconds. Read them with
an integer type that preserves all 64 bits.

Admissions, quality changes and recoveries share one `DataStream` key. It names
the source, instrument and kind. The kind is `"quote"`, `"trade"` or a bar with
its configured interval ID. Compare the keys with `==` to match a quality change
or recovery to the observations it affects.

### Admitted

This daily bar closes at `event_time_ns`. The node received it one nanosecond
later. The interval appears only in the stream key.

```json
{
  "id": "evt-1",
  "type": "node.data",
  "version": 1,
  "occurred_at_ms": 1700000000123,
  "source": "gateway-a",
  "subject": "events.test",
  "data": {
    "kind": "admitted",
    "stream": {"source": 7, "instrument": "EXAMPLE", "kind": {"bar": {"interval": 3}}},
    "observation": {
      "bar": {
        "open_time_ns": 1699976600000000000,
        "open": "25.01", "high": "26", "low": "24",
        "close": "25.123456789", "volume": "100.50"
      }
    },
    "revision": 1,
    "generation": 2,
    "sequence": 7,
    "event_time_ns": 1700000000000000000,
    "receive_time_ns": 1700000000000000001,
    "continuity": "native",
    "freshness": "current",
    "defects": ["gap"],
    "missing": {"first": 5, "last": 6}
  }
}
```

In `NodeData::Admitted { sample, .. }`, read the key with `sample.stream()` and
the value with `sample.observation()`. Both `StreamObservation::new` and the
decoder check that the observation matches the stream kind. A trade on a quote
stream fails construction with `MismatchedObservation` and decoding with
`DecodeError::InvalidData`.

Prices and sizes are exact decimal strings. The decoder preserves the text and
rejects JSON numbers. For quotes and trades, `observation` takes these forms.

- `{"quote":{"bid":{"price":"25.0100","quantity":"1.5"},"ask":null}}` carries
  each side as a price and quantity pair. Either side can be absent.
- `{"trade":{"price":"10.5","quantity":"1","aggressor":"sell"}}` gives the
  initiating side as `buy`, `sell` or `unknown`.

The source assigns `native` sequence numbers. With `ingress_counter`, the adapter
assigns them. A `missing` range includes both endpoints and is `null` when absent.

### Refused

The feed that delivered the input is recorded even if it was the wrong feed.
If the input has a position, `position` holds both `generation` and `sequence`,
for example `{"generation":2,"sequence":9}`. Here the instrument is unknown
and the input has no position.

```json
{
  "id": "evt-2",
  "type": "node.data",
  "version": 1,
  "occurred_at_ms": 1700000000124,
  "source": "gateway-a",
  "subject": "events.test",
  "data": {
    "kind": "refused",
    "source": 7,
    "instrument": "EXAMPLE",
    "known_instrument": false,
    "position": null,
    "reason": "unknown_instrument"
  }
}
```

### Quality

Quality can change without a new observation. This example reports the remaining
defects after a bar missed its deadline.

```json
{
  "id": "evt-3",
  "type": "node.data",
  "version": 1,
  "occurred_at_ms": 1700000000125,
  "source": "gateway-a",
  "subject": "events.test",
  "data": {
    "kind": "quality",
    "stream": {"source": 7, "instrument": "EXAMPLE", "kind": {"bar": {"interval": 3}}},
    "freshness": "stale",
    "defects": ["gap", "missing_bar"],
    "missing": {"first": 5, "last": 6}
  }
}
```

### Recovered

The stream starts generation 3 with a baseline at sequence 10. The event lists
the defects that recovery cleared.

```json
{
  "id": "evt-4",
  "type": "node.data",
  "version": 1,
  "occurred_at_ms": 1700000000126,
  "source": "gateway-a",
  "subject": "events.test",
  "data": {
    "kind": "recovered",
    "stream": {"source": 7, "instrument": "EXAMPLE", "kind": {"bar": {"interval": 3}}},
    "generation": 3,
    "sequence": 10,
    "cleared": ["gap", "missing_bar"]
  }
}
```

An unsupported version returns `DecodeError::UnsupportedVersion`. An unknown
kind, unknown code or missing required field returns `DecodeError::InvalidData`.
See the [wire types](src/node_data.rs) for the full sets of codes.

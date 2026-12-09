# backtest

Reads a recorded market-data history from files and refuses, before any run starts, what it
cannot place unambiguously. Only the reader exists so far; the driver and the report come in
later slices.

```rust,no_run
let recording = backtest::read_recording(std::path::Path::new("history"))?;
println!("{} events", recording.events.len());
# Ok::<(), backtest::Refusal>(())
```

## Format

A recording is a directory with a header and up to three CSV files, one per event kind. The
CSV files are read with the `csv` crate; the column names must match exactly, in this order.
Prices, sizes and quantities are exact decimal text; times are whole nanoseconds since the Unix
epoch. A file that is absent has no events of that kind.

`recording.json` names what the files may use:

```json
{
  "version": 1,
  "instruments": ["AAA", "BBB"],
  "sources": [
    {"tag": 1, "name": "feed-one", "continuity": "native"},
    {"tag": 2, "name": "feed-two", "continuity": "ingress_counter"}
  ]
}
```

| Setting | Meaning |
|---|---|
| `version` | The format version. Only `1` exists. |
| `instruments` | Every instrument id the files may name; none twice. |
| `sources[].tag` | A source tag from 0 to 65535; none twice. |
| `sources[].name` | The feed's name, for people. |
| `sources[].continuity` | `native`: each event of the source has a `sequence`. `ingress_counter`: none has, the run numbers them. The same words as the data engine's stream setting. |

| File | Columns |
|---|---|
| `quotes.csv` | `source,instrument,event_time,sequence,bid_price,bid_size,ask_price,ask_size` |
| `trades.csv` | `source,instrument,event_time,sequence,price,quantity,aggressor` |
| `bars.csv` | `source,instrument,event_time,sequence,open_time,open,high,low,close,volume` |

A quote side with neither price nor size is empty. `aggressor` is `buy`, `sell` or `unknown`.
For a bar, `event_time` is its close and `open_time` must be earlier. A recording carries no
receive time: the reader sets it equal to the event time.

## Refusals

The first problem stops the read and names the file and row (the line of the file; the column
names are row 1): a missing column, a number that does not parse or is out of range, a source
or instrument not in the header, a `sequence` that is missing for a `native` source or present
for an `ingress_counter` one, a quote side with only half its fields, an event time that goes
backwards or a sequence that does not increase within a stream (source, instrument and kind).
The reader never sorts or repairs. Whether a price fits an instrument's grid or a bar's high is
above its low is the data engine's admission check, not the reader's.

Events from the three files are merged by event time; equal times keep file order, quotes then
trades then bars.

The fixtures in `tests/fixtures` are made up.

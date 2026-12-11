# closes-file

A source of daily bars read from a file of closing prices, so that the closes of a second source
can be compared with the bars of the source you trade on. It needs no provider code, no
credentials and no network: any export or scheduled download that writes the file will do.

**The closes are reference-only.** Valuation, risk and order pricing read the source named by
`data.references`, and the source refuses to start if one names its tag. Its bars are for the
controls engine's `cross_source_price` detector. Strategy callbacks still receive
every admitted bar, so a strategy must pass over the ones that carry this source tag.

## The file

CSV with a header line. The columns `instrument`, `date` (`YYYY-MM-DD`) and the column named by
`closes.field` are required, `volume` is optional, others are ignored.

```csv
instrument,date,close,volume
ACME,2026-01-05,101.25,5000
```

`instrument` is a symbol of `closes.instruments`. `date` is the UTC date of the close of the
expected bar. A row's one price is the open, high, low and close of its bar, so compare `close`.

Replace the file by writing a new one beside it and renaming it over the old one. A file that
changed while it was read, or does not end with a line break, is not used.

## Setup

For each symbol, `data.streams` holds one bar stream of `closes.source_tag` with the continuity
`ingress_counter`, a daily `bar_schedule` and a `bar_grace` long enough for the file to arrive.
No other stream may use the tag.

`ClosesSource::start` takes the settings, the node's data state and the clock, and is an
`Arrivals` source for the node runtime. Join it with your other sources in your own `Arrivals`.

## What is sent

- The close of an expected bar, once the bar has closed. At start, nothing older than the latest
  bar closed by then: the source does not back-fill. Nothing the node already has is sent again.
- Closes go oldest first. After a later one is sent, an earlier one is not.
- A close that is not in the file is not made up. The data engine reports the missing bar and
  the detector reports `SOURCE_MISSING`.

## Faults

The receiver returned by `start` yields a `ClosesFault` with a code and, for a row, its line. A
fault is reported when the file changes or first fails, not at every read. If the task that reads
the file ends, by a panic or with its runtime, one `TaskEnded` fault says so; no further close is
delivered until you start the source again. Dropping the source is not reported.

| Fault | What happens |
|---|---|
| The file is missing, unreadable, too long, unfinished or not the CSV above | nothing is sent until it is mended |
| A row has an unknown symbol or a bad date, close or volume | that row is left out |
| Two rows of one instrument and date differ | neither is sent; the same values twice are one close |
| A row changes a close that was already sent | the node keeps the first |

A price off the instrument's tick grid or outside the stream's bounds is refused by the data
engine, which asks for a halt, as for any source.

## Settings

See the configuration reference in the repository's README. A revision selected after start is
taken up at the next start.

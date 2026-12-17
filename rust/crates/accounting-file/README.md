# accounting-file

Sources of accounting inputs read from files, for books whose accounts are kept by a program or a
person that can write a CSV file, with no provider code, credentials or network:

- **cash movements** (`movements`): deposits, withdrawals, interest, dividends, charges and
  conversions between two currencies, each with the evidence it rests on, so that a book's cash follows the account and the reconciliation
  keeps agreeing;
- **adoptions** (`adoptions`): the lots an account already holds when the node's stream opens;
- **classifications** (`classifications`): a decision about an execution a venue's report lists
  and the node does not know: excluded, or from before the adoption.

None of the sources decides anything about the book. The portfolio engine accepts an input only
from a source bound to the book for its kind (a cash kind, `adoption` or `foreign_evidence`; `conversion` is a cash kind),
answers the same input again as a duplicate and other contents under the same identity as a
conflict. The three share how a file is read: whole, from a regular file, bounded by `max_rows`,
and not at all if it was written while it was read or does not end with a line break.

| File | Read | Started with | Faults come through |
|---|---|---|---|
| movements | at every poll | `MovementsSource::start` | a receiver of `MovementsFault` |
| classifications | at every poll | `ClassificationsSource::start` | a receiver of `ClassificationsFault` |
| adoptions | once, at start | `AdoptionsSource::start` | the error of `start` |

A caller that delivers the rows itself, such as a run on recorded data
([`backtest`](../backtest/README.md#accounting-files)), reads a file once with `read_movements` or
`read_adoptions`: the same readers and checks, the rows returned in the file's order, and nothing
if the file or any row of it is refused.

A file read at every poll is replaced by writing a new one beside it and renaming it over the old
one. A file that changed while it was read is dropped without a fault and the rows read before stay
in use. Rows may be added; do not change a row that has been read: a book that has taken it
answers a changed row of its id as a conflict, and an account with a conflict is halted at the
next start. A row is at most 512 bytes; a file may start with a byte-order mark and end its lines
with CR LF; a field may be quoted and an empty line is skipped. Columns not named below are
ignored.

## Cash movements

CSV with a header line. The columns `id`, `kind`, `currency`, `amount`, `effective_at` and
`evidence` are required. `counter_currency` and `counter_amount` are needed only by a file that
holds a conversion. Others are ignored.

```csv
id,kind,currency,amount,effective_at,evidence,counter_currency,counter_amount
div-2026-01,dividend,USD,12.50,2026-01-05T10:30:00Z,statement-2026-01#14,,
fx-2026-01,conversion,USD,-1100.00,2026-01-06T09:00:00Z,statement-2026-01#15,EUR,1000.00
```

| Column | Holds |
|---|---|
| `id` | the movement's identity, at most 64 visible ASCII characters; the same movement carries the same id every time |
| `kind` | `deposit`, `withdrawal`, `interest`, `dividend`, `charge` or `conversion` |
| `currency` | a currency of the book's `opening_cash` |
| `amount` | exact decimal text of any number of places, the signed change of cash: positive for a deposit or a dividend, negative for a withdrawal or a charge, either sign for interest, negative for a conversion (the amount sold); never zero. An amount finer than the currency's unit is passed on as it is, and one written with trailing zeros is sent without them (`5.00` is `5`) |
| `effective_at` | a time in UTC, written with its `Z` |
| `evidence` | the id of the record that shows the movement, at most 64 visible ASCII characters |
| `counter_currency` | for a conversion, the currency bought: another currency of the book's `opening_cash`; empty for any other kind |
| `counter_amount` | for a conversion, the amount bought: positive exact decimal text, written as `amount` is; empty for any other kind |

A row in a currency that `opening_cash` does not list is left out, so to convert into a currency
the account starts without, list it there with an amount of zero.

A conversion is one row and one input: the book applies both amounts or neither. It is not a
withdrawal and a deposit, and its fee, if it has one, is a `charge` row of its own.

### Setup

`movements.venue` and `movements.account` name a book of `portfolio.books`, and that book's
`accounting_sources` must bind `movements.source_tag` for at least one cash kind. A kind the book
does not bind for the source is refused by the engine, which says so in its outputs.

`MovementsSource::start` takes the settings, the portfolio settings and the clock, and is an
`Arrivals` source for the node runtime. The clock must agree with the runner's. The start refuses
a book with no opening cash, whose currencies the rows are checked against. Join the source with
your other sources in your own `Arrivals`.

### What is sent

- Each row, once per run, in the file's order. Rows added later are sent when the file is next
  read.
- A row dated after the node's time is held back, with no fault, and sent at the first read
  after it is effective: the book refuses a movement that is still ahead and does not ask for it
  again.
- A row whose turn the node does not apply (its table is full, for example) is not sent again in
  the run. The book says so in its outputs; restart to send it again once there is room.
- The source remembers what it sent only for the ids the file holds, so its memory is bounded by
  `max_rows`. A row that leaves the file and returns is sent again, and the book answers it as a
  duplicate or a conflict.
- At a new start every row is sent again; the book's duplicate rule answers it.

### Faults

The receiver returned by `start` yields a `MovementsFault` with a code and, for a row, its line.
A fault is reported when the file changes or first fails, not at every read. If the task that
reads the file ends, by a panic or with its runtime, one `TaskEnded` fault says so; no further
movement is delivered until you start the source again. Dropping the source is not reported. No
fault carries an amount or an account.

| Fault | What happens |
|---|---|
| The file is missing, unreadable, too long, unfinished or not the CSV above | nothing is sent until it is mended |
| A row's kind is unknown, its `amount` or `counter_amount` is not exact decimal text, is zero or has the wrong sign for its kind, its currency is not the book's, its time cannot be read, or its id or evidence is missing or too long | that row is left out |
| A conversion lacks `counter_currency` or `counter_amount`, another kind has either, or a conversion names one currency twice | that row is left out |
| Two rows of one id differ, or one of them is left out for its own fault | neither is sent, and the one that was valid is reported as a conflict; the same row twice is one movement |
| A row changes a movement that was already sent | the node keeps the first |

## Classifications

CSV with a header line and the columns `execution`, `class` and `evidence`, read at every poll as
the movements file is.

```csv
execution,class,evidence
exec-9,excluded,record-2026-01#3
```

| Column | Holds |
|---|---|
| `execution` | the venue's identity of the execution, at most 64 visible ASCII characters |
| `class` | `excluded` (outside the accounting scope of the node) or `pre_adopted` (accounted for outside the retained history) |
| `evidence` | the id of the record that supports the decision, at most 64 visible ASCII characters |

`classifications.venue` and `classifications.account` name a book of `portfolio.books`, whose
`accounting_sources` must bind `classifications.source_tag` for `foreign_evidence`; the start
refuses a book that does not. Rows are sent as movements are: once per run in the file's order,
those added later when the file is next read, all again at a new start, which the book answers as
duplicates. A row whose class is unknown, whose execution or evidence is not a valid id, or that
differs from another row of its execution is left out and reported with its line, and so is the
other row of a pair that differs. A classification books nothing and hides no difference in
position or cash: it only keeps a listed execution from being a foreign one.

## Adoptions

Use one CSV row per lot, oldest first. The header must name `evidence`, `instrument`,
`quantity`, `cost` and `owner`. The optional `opened_at` column can appear anywhere.

```csv
evidence,instrument,quantity,cost,owner,opened_at
holding-1,ACME,10,101.5,,2025-01-02T10:00:00.123456789-05:00
holding-1,ACME,5,103,,
holding-2,OTHER,-3,20,7,2025-02-03T11:00:00Z
```

| Column | Holds |
|---|---|
| `evidence` | the id of the record that shows the holding: visible ASCII characters, such that the id, `#` and the number of the holding's last part together are an evidence id (at most 64 characters) |
| `instrument` | an instrument of the set given to `start` |
| `quantity` | exact decimal text, signed: negative for a short lot; never zero |
| `cost` | the lot's unit cost, a price |
| `owner` | a strategy's number, or empty when no strategy owns the position |
| `opened_at` | optional RFC 3339 instant with `Z` or a numeric offset such as `-05:00` |

Omit the column or leave a cell empty for an unknown opening time. Supply at most nine
fractional digits. The instant must fit in signed 64-bit Unix nanoseconds. A missing offset,
leap second, invalid date or unrepresentable time refuses the file with `BadOpenedAt` and
the line number. Future times are accepted as stated. Times never reorder the rows.

The rows of one `evidence` are one holding of one instrument: they must be together, of one
instrument, one sign and one owner. The source cuts a holding into adoptions of at most seven
lots, in order, and names them `<evidence>#<part>`, counting parts from 1: a holding of fifteen
lots is adopted as `holding-1#1` and `holding-1#2` of seven lots each and `holding-1#3` of one,
which the book appends to one position in that order. Parts are named from 1, so an id of 62
characters serves a holding of up to nine parts and one of 61 up to ninety-nine; a holding whose
later part name would not be an evidence id refuses the whole file.

The file is read once, when the source starts, whole or not at all: a row that cannot be read
refuses the whole file, since a holding is not adopted in part. `AdoptionsSource::start` takes the
settings, the portfolio settings and the node's `InstrumentSet`. It refuses, with the line of the
holding at fault, a file with a row that cannot be read, an instrument the set does not have, or
that the book of these settings would not take whole: it applies every adoption, in order, to a
scratch book with the book's limits and opening cash, so a lot the book refuses (off the
instrument's lot grid, finer than a quantity holds, out of range), the lots of one instrument
over all its holdings above `lots_per_position`, holdings of one instrument that differ in sign
or owner, and more instruments than `limits.positions` are each refused. It also refuses a book
that does not bind `adoptions.source_tag` for `adoption`. An owner is written in plain digits. It starts no task and needs no runtime; it is an `Arrivals`
source that sends each adoption once, in the file's order.

Adoptions are for the opening of a stream. A second start sends them again: while the stream is
still in its opening the book answers each as a duplicate, and after it refuses each as outside
the opening, which changes nothing. A wrong adoption is not corrected here; it takes a new book.

## Settings

See the configuration reference in the repository's README: the `movements`, `adoptions` and
`classifications` sections.

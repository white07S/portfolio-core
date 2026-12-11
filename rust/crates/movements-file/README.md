# movements-file

A source of cash movements read from a file: deposits, withdrawals, interest, dividends and
charges, each with the evidence it rests on. It lets a book's cash follow an account that has such
movements, so that the reconciliation keeps agreeing. It needs no provider code, no credentials
and no network: any program or person that writes the file will do.

The source decides nothing about the book. The portfolio engine accepts a movement only from a
source bound to the book for its kind, answers the same movement again as a duplicate and a
different movement under the same id as a conflict.

## The file

CSV with a header line. The columns `id`, `kind`, `currency`, `amount`, `effective_at` and
`evidence` are required, others are ignored.

```csv
id,kind,currency,amount,effective_at,evidence
div-2026-01,dividend,USD,12.50,2026-01-05T10:30:00Z,statement-2026-01#14
```

| Column | Holds |
|---|---|
| `id` | the movement's identity, at most 64 visible ASCII characters; the same movement carries the same id every time |
| `kind` | `deposit`, `withdrawal`, `interest`, `dividend` or `charge` |
| `currency` | a currency of the book's `opening_cash` |
| `amount` | exact decimal text, the signed change of cash: positive for a deposit or a dividend, negative for a withdrawal or a charge, either sign for interest; never zero, and no finer than the currency's scale |
| `effective_at` | a time in UTC, written with its `Z` |
| `evidence` | the id of the record that shows the movement, at most 64 visible ASCII characters |

Replace the file by writing a new one beside it and renaming it over the old one. A file that
changed while it was read, or does not end with a line break, is not used. Rows may be added to
the file; do not change a row that has been read.

## Setup

`movements.venue` and `movements.account` name a book of `portfolio.books`, and that book's
`accounting_sources` must bind `movements.source_tag` for at least one cash kind. A kind the book
does not bind for the source is refused by the engine, which says so in its outputs.

`MovementsSource::start` takes the settings and the portfolio settings, and is an `Arrivals`
source for the node runtime. Join it with your other sources in your own `Arrivals`.

## What is sent

- Each row, once per run, in the file's order. Rows added later are sent when the file is next
  read.
- At a new start every row is sent again; the book's duplicate rule answers it.

## Faults

The receiver returned by `start` yields a `MovementsFault` with a code and, for a row, its line.
A fault is reported when the file changes or first fails, not at every read. If the task that
reads the file ends, by a panic or with its runtime, one `TaskEnded` fault says so; no further
movement is delivered until you start the source again. Dropping the source is not reported. No
fault carries an amount or an account.

| Fault | What happens |
|---|---|
| The file is missing, unreadable, too long, unfinished or not the CSV above | nothing is sent until it is mended |
| A row's kind is unknown, its amount is not exact, is zero, has the wrong sign for its kind or is finer than the currency, its currency is not the book's, its time cannot be read, or its id or evidence is missing or too long | that row is left out |
| Two rows of one id differ | neither is sent; the same row twice is one movement |
| A row changes a movement that was already sent | the node keeps the first |

## Settings

See the configuration reference in the repository's README.

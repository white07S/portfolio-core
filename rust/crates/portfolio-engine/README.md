# portfolio-engine

The portfolio engine's partition: one bounded [`portfolio::Book`](../portfolio/README.md) for each
configured venue and account, kept in the node's state banks, and booked through the one fill
path of [`orders`](../orders/README.md). It does no I/O and has no order logic. The book stays the
only owner of lots, positions, cash and realized profit; this crate keeps no balance of its own.

## Booking a fill

`PortfolioState` is an `orders::FillBook`. It picks the book of the execution's venue and account
and passes the `Booking` on to it, so only `NewExecution::apply` can change a book. `fill` does
that and then emits a `PortfolioChange` through your `Output`: the execution and order ids, side,
filled quantity and price, and, read from the book after the booking, the signed position, the
cash in that currency, the instrument's realized profit (before fees) and the book's revision. A
refused fill changes no order, book or ledger and emits nothing; a duplicate never gets here.

In a [`node`](../node/README.md), execution does not call `fill` itself. It is given the books as
a `node::Books` in `Engines::fill`.

| `BookingError` | When |
|---|---|
| `UnknownBook` | no book is configured for the execution's venue and account |
| `RevisionExhausted` | the book's revision cannot go higher |
| `Book(ApplyError)` | the book refused the fill, for example because it is full |

## Settings

The `portfolio` settings are in the [configuration reference](../../../README.md#configuration-reference).
`Settings` is the partition's `cache::State` configuration; `PortfolioState::try_new` refuses no
books, a repeated venue and account, an invalid opening balance, and any limit the book itself
refuses. All of the books' storage is reserved there: booking and `copy_from` do not allocate.

A book starts flat with its opening cash. To adopt holdings that already exist, replay the
orders and executions that made them.

## Snapshots

`PortfolioState` is `node::Persist`, so a node with this partition can be `node::Durable`. The
saved form holds every book's cash, positions, FIFO lots and revision. Restoring goes through
`restore_book`, which uses `Book::restore`: the configured books must all be there, in order,
within their limits, or the node refuses the snapshot. Fees and cash movements are not part of
the form, because no input of the node adds them to these books.

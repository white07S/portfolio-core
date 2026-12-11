# ibkr-mapping

The pure part of an Interactive Brokers connector: the broker's records as the connector's wire
types, pacing limits, trading hours and history windows. No I/O, no SDK, no clock.

## The ledger

`ledger::ledgers` builds the account answer's `ledger` from the broker's account-summary rows. It
takes the rows tagged `CashBalance` and `ExchangeRate`, with or without the prefix `$LEDGER-`, and
leaves out the rows in `BASE`. Rows keyed by an account the totals name belong to it. Rows keyed
by the account group of the request are the ledger of the one account when the totals name
exactly one account, and of no account when they name several, because the group's values are
summed. The base currency is the one code the account's totals are stated in.

A ledger that cannot be built never fails the totals: the function returns what it built and a
reason for `ledger_unavailable`. The reason names tags, currency codes and a count of accounts,
never an account or an amount. A balance and a rate are parsed exactly and passed on as the
broker states them, so a balance finer than its currency's unit is kept. `totals` must be all
the totals of the request the rows came from.

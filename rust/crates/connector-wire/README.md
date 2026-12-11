# connector-wire

The message types of a broker connector's three HTTP interfaces (execution, data and orders), so a
connector and its clients cannot drift apart. Serde types only. Amounts are exact decimals written
as text, unknown fields are refused, and the path carries a version. Golden fixtures of made-up
messages are in `tests/fixtures`.

## The account answer

`/v1/account` answers an `AccountSummary`:

- `values`: account values by tag. A total cash value is one figure in the account's base
  currency, so it is not the balance of a currency.
- `ledger`: for each account its base currency and, for each currency, the cash balance and the
  exchange rate to the base currency. A balance is exact as the broker states it and may be
  finer than the currency's unit. The client's cash rows come from it.
- `ledger_unavailable`: a text that says why a ledger is missing or short. It names no account and
  no amount.

`ledger` and `ledger_unavailable` may be absent on reading, so an answer without them still
decodes.

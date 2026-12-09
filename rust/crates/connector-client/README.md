# connector-client

The node's clients of a broker connector. A connector is a separate process that holds the
broker session; the node speaks to it over the interfaces of
[`connector-wire`](../connector-wire/src/lib.rs). This crate holds two clients:
`OrdersClient` is the node runtime's `OrdersPort` over HTTP, and `DataClient` is an `Arrivals`
source of daily bars.

## Starting the orders client

`OrdersClient::connect` checks the `orders_client` settings, reads the token file and asks the
connector for its access (`GET /v1/access`). It fails unless the connector reports the
configured `access`. The endpoint is `https`, or `http` only to a loopback address, and holds
no credentials, query or fragment. The token file must not be readable by group or others; the
token is sent as `Authorization: Bearer <token>`. No error carries the token, a body or the
endpoint. Unix sockets and client certificates are not supported.

## Sending

Each command is written once, to `POST /v1/commands`, with its command id as the idempotency
key. The client uses no proxy, follows no redirect and never retries. What it saw becomes the
command's result:

| What the client saw | Result |
|---|---|
| no connection was made | `NotSent(venue_unreachable)` |
| status 200 naming the command | `Called(Success)`: taken for delivery, not yet accepted by the broker |
| a 4xx `refused` naming the command | `Called(Refused(code))` |
| anything else: a timeout, a reset, a 5xx, `conflict`, `unauthorised`, an answer that does not read, is too long or names another command | `Called(Unknown)` |

A place carries the venue, account and instrument of the command the node dispatches; the client
has no setting for any of them. A modify or cancel names only the client order id of its order.

A client configured `read_only` sends nothing: a command given to it is `NotSent(invalid_input)`.

## Bars

`DataClient::start` takes the `data_client` settings, the preloaded instrument revisions, the
calendar, a clock and, for each stream, where the node stands: its generation, its last
sequence number and the close of its last bar. The endpoint and token rules are those of the
orders client. Nothing is called until a bar is due.

For each stream, the client waits until the next expected bar of the calendar's schedule has
closed (plus `delay`), compares the connector's contract details with the instrument and its
trading hours with the bar's date, asks `/v1/daily-bars` for that one date and queues one observation, with the expected bar's open and
close as its times. The date asked is the UTC date of the close moved by
`date_offset_minutes`. Configure the node's stream as `ingress_counter`: the client numbers the
observations itself.

- The connector's contract must have the configured contract id and symbol, the instrument's
  currency, and a minimum tick that divides the instrument's tick. It is never applied to the
  instrument.
- The connector's liquid hours must not list the date as closed with no session on it. A date
  the list does not reach says nothing. The hours are only compared, never applied to the
  calendar.
- A failed call is tried again up to `retry.max_attempts` times with a doubling, jittered
  backoff. A `busy` answer is waited out for at least as long as it says and is no attempt.
  `deadline` bounds all of it.
- A refusal, an answer that does not read or is about something else, and a mismatch of
  contract or hours are not retried.
- A bar that cannot be delivered gives one `DataFault` on the receiver `start` returns, takes
  no sequence number and is not asked again. The node's expected-bar schedule reports it
  missing. Take the faults: a stream waits while the channel is full.
- A bar whose time to be asked, its close plus `delay`, passed before the client started is
  not asked for, nor is any bar at or before `last_close`. A bar that closed before the start
  and is still within its delay is asked for.

Pass a clock that agrees with the runner's: it stamps each bar's receive time, and the data
engine refuses a bar received after the turn's time. Only daily bars exist on the data
interface, so a schedule with two bars on one date is refused. The node judges sessions by its
own calendar.

## What a connector must do

- A place is carried out for the venue, account and instrument it names, never for ones taken
  from the connector's configuration alone; a place it does not serve is `refused`.
- A write is idempotent on the command id: the same id and body returns the first answer; the
  same id with another body is refused with `conflict` and never executed.
- A command is answered only after it is durably recorded, or answered `unknown`.
- `refused` means the command never reaches the broker.
- Started read-only, it has no write route: `/v1/commands` answers 404.

A data connector answers the data interface's requests and says `busy`, with the wait, while
it cannot ask the broker.

## Testing

With the `test-support` feature, `fake::FakeConnector` is a connector on a loopback port that
keeps commands in memory and can be told to refuse, stay silent, hang up or answer anything.
`fake::FakeDataConnector` does the same for the data interface.

Settings are in the root README's configuration reference (`orders_client.*`,
`data_client.*`). The crate is an
adapter: no node crate depends on it.

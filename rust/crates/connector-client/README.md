# connector-client

The node's clients of a broker connector. A connector is a separate process that holds the
broker session; the node speaks to it over the interfaces of
[`connector-wire`](../connector-wire/src/lib.rs). This crate holds the orders client:
`OrdersClient` is the node runtime's `OrdersPort` over HTTP.

## Starting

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

## What a connector must do

- A place is carried out for the venue, account and instrument it names, never for ones taken
  from the connector's configuration alone; a place it does not serve is `refused`.
- A write is idempotent on the command id: the same id and body returns the first answer; the
  same id with another body is refused with `conflict` and never executed.
- A command is answered only after it is durably recorded, or answered `unknown`.
- `refused` means the command never reaches the broker.
- Started read-only, it has no write route: `/v1/commands` answers 404.

## Testing

With the `test-support` feature, `fake::FakeConnector` is a connector on a loopback port that
keeps commands in memory and can be told to refuse, stay silent, hang up or answer anything.

Settings are in the root README's configuration reference (`orders_client.*`). The crate is an
adapter: no node crate depends on it.

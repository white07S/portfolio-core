# connector-client

The node's clients of a broker connector. A connector is a separate process that holds the
broker session; the node speaks to it over the interfaces of
[`connector-wire`](../connector-wire/src/lib.rs) and, for liveness, a
[`session`](../session/README.md). This crate holds four clients:
`OrdersClient` is the node runtime's `OrdersPort` over HTTP, `QueryClient` its `VenueQueries`
port, `DataClient` an `Arrivals` source of daily bars, and `LivenessClient` an `Arrivals` source
of the connector's session status.

## Starting the orders client

`OrdersClient::connect` takes the `orders_client` settings, the venue whose orders go to the
connector and the manifest's `execution.venues`
([checked first](#one-venue-one-declaration)). It checks the settings, reads the token file and asks the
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

## Order events as facts

A connector publishes what the venue says as `contracts` events, and `order_event_input` turns one
into the node's input: `order_event_input(connector, scopes, delivery, &envelope, &instruments)`, where
`connector` is the publisher tag of the connector's subject, `scopes` the venues and accounts that
connector may name and `delivery` the tag of the delivery. Give it to `facts_nats::FactsInbound`
as its translation:
`|tag, envelope| order_event_input(CONNECTOR, &SCOPES, tag, envelope, &instruments)`.

| Event (version 2) | Fact |
|---|---|
| `order.acknowledged`, `order.rejected`, `order.cancelled`, `order.modified` | `VenueFact::Order` of the event's venue and account |
| `order.filled` | `VenueFact::Execution`, with the event's instrument and side and the currency its instrument settles in |
| `order.fee` (version 1) | `Input::Accounting` with the fee: the execution it belongs to, its own id, the exact amount, the currency, the time and the evidence id |

It keeps no state and decides nothing about the order: the node judges a fact against its own
order. A delivery is parked (`PoisonReason`), never dropped, when it comes from another
publisher, names a scope that is not one of `scopes`, is any other kind of event (the session and
login events are not inputs of the node in this version), or is a fill whose instrument is not in
the set, whose `currency` is not the code the instrument settles in, or whose quantity (not above
zero) or price (not a valid price) cannot be represented, or is a fee whose currency is neither one
an instrument of the set settles in nor one of the program's cash currencies (`cash_currencies`),
or whose amount is negative, not decimal text or has more digits than a decimal holds. The amounts
of a fill and of an `order.modified` are read as the venue states them: nothing checks them against a lot and tick
grid, which is a rule for the orders the node sends. A fill's time is a number and any value
passes; nothing bounds it against the node's clock, and a time that is not a number fails the
envelope's decode. A venue or account that is not a valid id fails the envelope's decode too.
Version 1 of the other order events is refused (`order.fee` has only version 1). A reason names no venue text, account or amount.

A connector owes the node three things:

- It brings the liveness session down once the venue has been out of reach for longer than a
  grace of its own, a gateway that stays logged out included. A short interruption, such as a
  gateway's restart, does not halt the node.
- Once it reaches the venue again it publishes the executions it missed. It publishes one
  `order.fee` for every commission report, also for executions it reads again after a reconnect:
  an execution read by a question carries no fee.
- It publishes these events only for orders the node placed. An execution of the account that is
  not the node's (a trade made by hand) belongs in a report: published as an event it is refused
  by the node, and one in an instrument the node does not have is parked and halts it.

## Queries

`QueryClient::start` takes the `orders_client` settings, the preloaded instrument set, the
cash currencies of the program's book (`&[Currency]`, which may be empty) and a clock. It reads the connector's execution interface at `query_endpoint`, or at `endpoint` if
that is absent, with the same token. It only reads, so it also runs with `access: read_only`.
The node's questions come out of committed turns; ask each and give every answer's fact to the
node as an input.

| Question | Reads | Facts |
|---|---|---|
| one command | `/v1/orders/by-client-id/{id}` | the order's acknowledgement, fills and cancellation, or `CommandNotFound` |
| a report | `/v1/open-orders`, `/v1/executions?since=`, `/v1/positions`, `/v1/account` | a row for each open order, execution, position and cash balance of the account, then the end |

- **Absence.** A "no such order" answer is `CommandNotFound` only if
  `behaviour.absence_is_final` is set. Otherwise it gives no fact, only the fault `NotSeen`,
  and the command stays unknown. Set it only for a connector whose lookup sees every order it
  ever accepted.
- An order is acknowledged for the broker statuses `PreSubmitted`, `Submitted`,
  `PendingCancel` and `Filled`, and cancelled for `Cancelled` and `ApiCancelled`. Any other
  status concludes nothing. A lookup does not say what became of a modify or cancel command, so
  no command is reported confirmed or refused.
- The cutoff of an answer is the time it was asked.
- A report's end says of orders, executions, positions and cash whether it lists them all. A
  kind whose read fails is not complete and gives a fault; the others are still reported. In a
  kind that is not complete a missing row does not mean zero, and the node does not agree.
- A position is named by `orders_client.contracts`, a list of `{conid, instrument}`, empty by
  default. A holding outside both lists, or in another currency than its instrument
  settles in, leaves positions incomplete. A zero quantity gives no row.
- `orders_client.left_out` defaults to `[]`. Each entry has a positive integer `conid`, a
  `book` with the `venue` and `account` of a configured book, a `currency` code and a signed
  nonzero `quantity` as exact decimal text. See the [example manifest](../../../docs/guides/example-manifest.json).
  Use it only with the full profile. An id may occur once per book and must be absent from
  `contracts` and all data streams. The query client sends observations of these holdings before
  other rows, in configuration order. They have no instrument and leave cash reporting unchanged.
  The portfolio requires one exact match per entry (`left_out_mismatch`). An execution of one
  gives `left_out_traded` and cannot be classified away or booked. Reconcile changes outside
  the node and open a new stream with the corrected list.
- A cash row is one currency's balance from the `ledger` of the account in `/v1/account`: one
  row for each currency with a balance, the ledger's amount exactly as the broker states it
  (no rounding or rescaling, even finer than the currency's unit); the currency's scale only
  names the `Currency` the row is compared under. The `TotalCashValue` among the
  account's values is the total over every currency in the base currency, so it is not read as
  a balance. Cash is incomplete if the answer has no ledger of the account or more than one, or
  says in `ledger_unavailable` why a ledger is missing or short (the rows the ledger does hold
  are still reported); or if a balance other than zero is in a currency whose scale is not known, which
  gives the fault `UnknownCashCurrency` naming the code. A currency's scale is that of the
  instruments that settle in it, or else that of the cash currencies given to `start`. A
  balance of zero in a currency of neither gives no row.
- An execution of the account that the connector ties to no place command (it gives no
  `instrument`: a trade made by hand, a conversion of currency, another program's order) is a
  report row of its own, `unattributed_execution`, except for a left-out contract,
  with the venue's execution id and the time of the execution and nothing else. It therefore does
  not make the executions incomplete. The books take it as foreign, a difference that halts,
  unless a classification names its id; an id their ledger holds differs whatever is classified.
  It books nothing, and the positions and cash of the report must still agree. A holding in a
  `conid` that is in neither list still leaves the positions incomplete, and no
  input books a trade made by hand in one of the node's instruments.
- An order or execution that lacks what a fact needs (an order's `phase` or filled amount, a
  client order id, an `executed_at`) is left out with the fault `LeftOut`, and a report that
  leaves one out is not complete in that kind. In a report, an execution without its `instrument`
  is the row above instead, and needs only its id and time. A lookup that leaves out an execution
  does not tell the order as cancelled, so the order stays open in the node until every fill can
  be told.
- A failed read is tried again as `query_retry` says, a `busy` answer is waited out, and
  `query_timeout` bounds all of it. A question that fails gives no answer, only a fault: keep
  your own time limit.

At most `query_limit` questions, 8 unless set, are outstanding at the connector. One holds its
place until `poll_answer` has taken it, so keep polling while questions are open. Further ones
wait, in the order asked, and their `query_timeout` starts when they are asked of the connector;
all are kept, so the wait has no bound of its own. `waiting()` says how many wait, and
`load()` gives a `tokio::sync::watch` receiver of `QueryLoad`: `waiting`, `limit_reached` and
`faults_lost`. `limit_reached` is the signal of backpressure: it counts each time a question has
to wait because every place is taken and none was waiting yet. Taking the last place with nobody
waiting is not counted. The client raises no notice of the node itself: the program that composes
the node awaits the receiver and turns it into one.

Every question ends in its answer or in a fault with its query. A task that panics or is
cancelled gives the fault `Failed`. The fault channel holds 64; a fault that does not fit is not
kept and is counted in `faults_lost`. No fault says that the venue does not have the order.

## One venue, one declaration

A manifest declares the venue's behaviour twice: `orders_client.behaviour`, which this crate's
query client follows, and `execution.venues[].behaviour`, which alone decides whether the
execution engine finds a command safe to send again. The orders client does not start unless
the two agree:

```rust,ignore
// `venues`: the manifest's `execution.venues`, read as `ListedVenue`.
let orders = OrdersClient::connect(&orders_client, "V1", &venues).await?;
```

It refuses, before it reads the token or calls the connector, a manifest in which
`execution.venues` does not list the venue (`BehaviourMismatch::NotListed`), or lists it with
another behaviour (`Differs`). The venue is your argument, as the client takes each place's
venue from its command: pass the one whose orders you route to this client.

## Bars

`DataClient::start` takes the `data_client` settings, the preloaded instrument revisions, the
calendar, a clock and, for each stream, where the node stands: its generation, its last
sequence number and the close of its last bar. The endpoint and token rules are those of the
orders client. Nothing is called until a bar is due, except by a stream with a `history`, which
asks for the bars it lacks when it starts.

For each stream, the client waits until the next expected bar of the calendar's schedule has
closed (plus `delay`), compares the connector's contract details with the instrument and its
trading hours with the bar's date, asks `/v1/daily-bars` for that one date and queues one observation, with the expected bar's open and
close as its times. The date asked is the UTC date of the close moved by
`date_offset_minutes`. Configure the node's stream as `ingress_counter`: the client numbers the
observations itself.

If `bars_of` selects an adjusted series, set `bar_price_step` on the corresponding node
stream in [`data.streams`](../data-engine/README.md#adjusted-bars). The client still checks
the contract's minimum tick against the instrument's tick, independently of the series.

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
- A bar that cannot be delivered gives one `DataFault` on the receiver `start` returns and takes
  no sequence number. Without a `history` it is not asked again; with one, see below. The node's
  expected-bar schedule reports it missing. Take the faults: a stream waits while the channel is
  full.
- A stream whose task ends gives one `DataFault` of the kind `TaskEnded`, with no `close`: when
  it has asked for every expected bar of its schedule, by a panic, or with its runtime. It is not
  started again. Dropping the client is not reported.
- A bar whose time to be asked, its close plus `delay`, passed before the client started is
  not asked for on its own, nor is any bar at or before `last_close`. A bar that closed before
  the start and is still within its delay is asked for.

### History

A stream's `history` (0 by default, at most `MAX_HISTORY`, 500) is how many expected bars before
its next one the client fetches when the node's stream stands before them. A catch-up runs when
the client starts and again before the next expected bar after a bar could not be delivered, by a
live read or by an earlier catch-up. It takes the expected bars the stream lacks, as the
calendar's schedule says: those after `last_close`, the newest `history` of them. It checks the
contract and the hours once, as for one bar, then asks `/v1/daily-bars` for their dates in
disjoint ranges of at most 100 expected bars each, oldest first.

A window of 201 bars, such as one for an average over 200 closes and the close before them,
takes five requests: the contract, the hours and three ranges. These `data_client` settings
give one stream such a window:

```json
{"data_client": {
  "endpoint": "http://127.0.0.1:9001",
  "auth": {"token_file": "/srv/example/connector.token"},
  "request_timeout": 5000,
  "deadline": 300000,
  "retry": {"max_attempts": 3, "min_backoff": 1000, "max_backoff": 30000},
  "streams": [
    {"source": 1, "instrument": "ACME", "revision": 1, "bar_interval": 1, "bar_schedule": 1,
     "delay": 600000, "conid": 1001, "symbol": "ACME", "exchange": "SMART",
     "bars_of": "trades", "date_offset_minutes": -300, "history": 201}
  ]
}}
```

Here a request that times out on all three attempts takes at most 21 s, the two backoffs
included, so five such requests take 105 s. The rest of the 300 s `deadline` is for `busy`
waits.

- Every expected date must be in its answer, and every bar must be one a live bar would be:
  otherwise the whole catch-up is one `DataFault`, with the close of the newest bar owed, and
  nothing of any range is sent. An answer is refused too if its bars are out of order, hold a
  date twice or lie outside its range; a bar inside the range for a date the calendar does not
  expect is left out. The next expected bar is then not asked for on its own: the catch-up is
  tried again before it, and covers the bars before it. When that succeeds, the next bar is
  asked for on its own.
- One `deadline` bounds the whole catch-up, however many requests it takes. Each request is
  retried and waits out `busy` as a single read does, so set `deadline` to cover all of them,
  including any pacing the connector applies between them.
- A repair runs at the next bar's time to be asked, so it can delay that bar by up to one
  `deadline`.
- The bars enter oldest first. All but the newest are observations with their expected open and
  close, numbered after the stream's last sequence number in its generation. The newest is a
  recovery (`MarketData::Recovery`) of the next generation, numbered after them, because only a
  recovery clears a stream's lasting defects and it must be the last and newest record. The hold
  a missed bar placed stays for an operator to release.
- A restart in the middle of a catch-up sends nothing twice: the client starts from the position
  the node gives it, and asks only for the bars after `last_close`.
- A bar is current until a later one reaches its close plus the node's grace. A repaired bar
  arrives at the next bar's time to be asked, which is before that, so it is admitted current, and
  the live bar after it is current too; at a start inside that span the two newest bars both are.
  The bars before them are admitted as records that are not current. A strategy takes each
  admitted bar into its window and may decide on every current bar, so one that must act once for
  each bar compares the bar's close with the one it expects; see `example-strategies`.
- A stream that starts after expected bars have closed is held for them by the node's own
  schedule, with or without a `history`. The catch-up clears the defect those bars left; the hold
  is the operator's to release.
- **A date the connector never answers silences the stream.** A catch-up that fails holds the
  due bar back, and the date that failed stays among the dates owed until more than `history`
  newer expected bars exist. A bar that will never come (a day the calendar expects and the venue
  was closed, a suspended instrument, hours that disagree) therefore stops every bar of the
  stream for up to `history` expected bars, where the same miss with `history` 0 costs one bar.
  Nothing is sent around a hole: a window with a silent gap is worse than no bars. Each try
  reports one fault, with the close of the newest bar owed and none for the bar held back. An
  operator corrects the calendar, or starts the client with a `history` small enough to leave the
  date out, which repairs the stream past it.
- If the node refuses the recovery, the client is one generation ahead of the node and every
  later bar is out of order until the client starts again.

Pass a clock that agrees with the runner's: it stamps each bar's receive time, and the data
engine refuses a bar received after the turn's time. Only daily bars exist on the data
interface, so a schedule with two bars on one date is refused. The node judges sessions by its
own calendar.

## Liveness

`LivenessClient::start` takes the `session` settings. It connects to the connector's Unix socket
as the initiator of a [`session-uds`](../session-uds/README.md) session and reconnects until it
is dropped. By default the connector must run as the node's effective Unix user.

For a connector running as another user, pass its numeric uid, for example
`LivenessClient::start_with_peer_uid(&settings, 1002)?`. The reserved uid `u32::MAX` fails
at startup with `LivenessStartError::BadPeerUid`. On every connection the transport checks
the kernel's peer credentials before Logon. Missing credentials or any other uid, including
the node's own when another was selected, leave the link down. The session ids and heartbeat
checks still apply. See [socket permissions for two users](../session-uds/README.md#security-boundary)
for the connector's side.

The client gives the node `SessionStatus` facts for the configured venue:

| What happened | Fact |
|---|---|
| the session became active | `connected: true` |
| an active session ended: a heartbeat timeout, a Logout, a broken stream | `connected: false` |
| the first attempt did not connect or log on | `connected: false` |
| the client's own task ended: a panic, or its runtime shutting down | `connected: false`, for good |

A further failed attempt tells nothing new. A loss is never skipped: a session lost and restored
between two polls gives both facts. The client only reports; it resends and cancels nothing, and
what a lost link means is for the node to decide.

## What a connector must do

- A place is carried out for the venue, account and instrument it names, never for ones taken
  from the connector's configuration alone; a place it does not serve is `refused`.
- A write is idempotent on the command id: the same id and body returns the first answer; the
  same id with another body is refused with `conflict` and never executed.
- A command is answered only after it is durably recorded, or answered `unknown`.
- `refused` means the command never reaches the broker.
- Started read-only, it has no write route: `/v1/commands` answers 404.
- On the execution interface, an open order the connector placed carries the `phase` of its
  place command, and an execution its `instrument` and its time as `executed_at`. Report the
  same instant in the facts you publish: the node takes a different one as a conflict.
- Publish a fee as the broker's record states it. The same fee read again is published field for
  field as before: its time and evidence id come from the broker's record, not from the moment of
  reading, because the same fee id under another time or evidence id is a conflict that halts the
  account (every field equal is a duplicate the book ignores). Its time is not ahead of the
  node's clock when it is delivered, or the book refuses it as not effective, once and for good.
- `/v1/executions?since=` lists every execution since that time, or is `refused`.
- `/v1/account` carries the account's `ledger` (its base currency and, for each currency, the
  cash balance exactly as the broker states it and the rate to the base currency), or says in
  `ledger_unavailable` why it cannot. The total cash value among the values is not a balance.

For liveness, a connector accepts a session on the Unix socket, as the same user as the node
(see the `session-uds` security boundary), with `connector_id` as its own id, `node_id` as its
peer and a heartbeat range that holds the node's. The session carries no application messages:
one ends it.

A data connector answers the data interface's requests and says `busy`, with the wait, while
it cannot ask the broker.

## Testing

With the `test-support` feature, `fake::FakeConnector` is a connector on a loopback port that
keeps commands in memory and can be told to refuse, stay silent, hang up or answer anything.
A `broker` closure can decide the same for each new command, and `restart` drops every
connection while keeping what it holds.
Its execution interface answers from the orders and executions it is given.
`fake::FakeDataConnector` does the same for the data interface.

### Checking a connector

The same feature has the `contract` module, which checks a connector against what it
[must do](#what-a-connector-must-do). Implement `contract::ConnectorUnderTest` over your
connector and a test broker you can drive: start it read-write or read-only, give its
`orders_client` settings, kill and restart it, move the broker's time, return the facts the
connector published and, where the broker can, inject faults. Then:

```rust,ignore
use connector_client::contract::{ConnectorVenue, check_connector};

// Idempotency on the command id, the record across a restart, no write route when read-only.
assert_eq!(check_connector::<MyConnector>(&setup), Vec::<String>::new());
// The venue contract suite, through the orders and query clients.
assert_eq!(venue_contract::run_all::<ConnectorVenue<MyConnector>>(&setup), []);
let faults = venue_contract::run_faults::<ConnectorVenue<MyConnector>>(&setup);
let recovery = venue_contract::run_recovery::<ConnectorVenue<MyConnector>>(&setup);
```

The checks fail on any fault of a report. So your connector's `/v1/account` answer needs the ledger of the account, with the currencies
the instruments settle in (or the cash currencies given to `QueryClient::start`), and every holding must appear in `orders_client.contracts` or the book's `orders_client.left_out`.

The write checks see a durable record only as far as `restart` does: it has to kill the
process, not stop it cleanly. A fault your broker cannot inject skips the checks that need it,
and the suite names them in `skipped`.

[`tests/connector_contract.rs`](tests/connector_contract.rs) does this for the fake connector in
front of the simulated venue. There one recovery check is always skipped,
`unknown_cancel_is_answered`: the execution interface looks up orders and does not say what
became of a modify or cancel command, so the node learns that only from the facts the connector
publishes, or from a report.

Settings are in the root README's configuration reference (`orders_client.*`,
`data_client.*`, `session.*`). The crate is an
adapter: no node crate depends on it.

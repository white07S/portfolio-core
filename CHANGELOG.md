# Changelog

All notable changes to this project are listed here, one section per release, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Until 1.0 there is
no stable API: a minor version may change any public item, and the entry says how.

## [Unreleased]

- **Additive.** Set `facts.inbox_prefix`, `approval.broker.inbox_prefix` and
  `operator.broker.inbox_prefix` independently when each broker user can read only its own
  replies. Omit them all to keep the same behavior and manifest bytes. Like `urls` and
  `secret_file`, each explicit prefix belongs to the stream manifest. Adding, changing or
  removing one requires a new stream. Startup and the offline reader report
  `ManifestMismatch` for the existing stream.
- **Additive.** `facts_nats::InboxPrefix` validates a prefix via `TryFrom<String>` or
  `InboxPrefix::read` during deserialization. `NatsBroker::connect` uses the reader's prefix.
  Publishers can use `signed_http::BrokerSettings::connect` or pass a prefix directly to
  `facts_nats::NatsPublisher::connect_with_inbox_prefix`.
- **Breaking:** `facts_nats::Settings` and `signed_http::BrokerSettings` have a new field
  `inbox_prefix: Option<InboxPrefix>`. This also affects the `BrokerSettings` re-exports
  in `approval_http` and `operator_http`.
  **Migration** Add `inbox_prefix: None` to existing struct literals to keep the default
  inbox. Include `inbox_prefix` or `..` in exhaustive patterns.

## [0.8.0]

Strategies can record why they decided as they did, a holding can be left out of a book by
configuration, every lot carries an opening time, and the rule for spending the proceeds of a sale
is written down and tested. Replay revision 4 makes every stream of this release a new stream.
**This release sends nothing.** Sending is a later release.

**1. Every stream is a new stream.** The replay revision is 4
(`REPLAY_REVISION` in `rust/crates/node-app/src/config/chain.rs`). v0.8.0 neither resumes nor reads
a stream that v0.7.0 or an earlier release wrote, in any profile, the data-only one included: the
stored manifest names another revision, so startup returns `RunnerError::ManifestMismatch` and
`Config::open_reader` returns `ReaderError::ManifestMismatch`, before a snapshot is loaded or a turn
is replayed. To read or finish a stream, and to send what it still owes, keep the binary that
wrote it with its configuration, `adoptions` file and schema: v0.7.0 for a stream it wrote or
resumed, as its notes below say. Let it send what is owed before you run `node-migrate`, because
v0.7.0 refuses schema version 4, and because a relay of v0.8.0 sends every unsent row of the
outbox table, whatever stream wrote it ([`node-app` README, "Data publication"](rust/crates/node-app/README.md#data-publication) says how the relay sends and how a stalled row shows). Start the new
stream with fresh `node.stream` and `node.manifest` ids, as the
[new stream procedure](docs/design/node-library.md#release-plan) says, and reconcile before you
release its start-up hold. [Journal compatibility](#journal-compatibility-of-v080) has the details.

**2. The read-side tables move to schema version 4.** Stop the node, both projectors and any relay,
and back up the schema. Run the new [`node-migrate`](rust/crates/node-app/README.md#migrations)
with the same owner URL and the same role names. It applies `STRATEGY_RECORD_MIGRATION`, which
creates `projection_strategy_record`, gives the current projector `SELECT` and `INSERT` on it,
clears the current projection cursors and sets the version to 4. Start the new binaries. The
current projections replay from the start, so expect `Status::projection_lag` until they catch up.
The audit chain and its cursor stay as they were.

**3. The opening of a book has a new identity, even when its adoptions file is unchanged.** Each
adopted lot now carries its opening time, and the journal writes it for every lot, as Unix
nanoseconds or `null` when unknown. The manifest's `adoptions_sha256` hashes those inputs, so the
digest of any file with lots differs from v0.7.0's, and the stream must be a new one. A saved book
of an earlier build is refused, not read: its lots have no `opened_at`, which a saved lot requires
even when it is `null`.

**4. Two new holds, for a holding left out of a book.** A `left_out_mismatch` hold says that the
venue's report lacks the holding or differs from `orders_client.left_out`. Unlike
`position_mismatch`, it is released only after a later report agrees. A `left_out_traded` hold says
that a report lists an execution in a left-out contract. It is never released in its stream: the
release is refused with `release_account_not_reconciled`, and after a restart in that stream the
whole node stays held until you reconcile the trade outside the node and open a new stream. No
operator command acknowledges a changed quantity inside a stream.

**5. Nothing is sent.** The full profile still runs in shadow: a place that clears is committed and
then withheld, and no setting turns sending on.

### Breaking changes from v0.7.0

Match the items below to the **Breaking:** entries in [Changes in v0.8.0](#changes-in-v080). The
list is made from the difference of the crates' code between v0.7.0 and this release.

- Every stream written by v0.7.0 or earlier is refused at startup and by `Config::open_reader` with `ManifestMismatch`, in every profile; start a new stream.
- `portfolio::Position::lots` yields `(Decimal, Price, Option<Timestamp>)` instead of `(Decimal, Price)`.
- `portfolio::Adoption::lots` returns an iterator of `AdoptedLot` values instead of `&[AdoptedLot]`.
- `portfolio::AdoptedLot` has the new field `opened_at`.
- `portfolio::Book::restore`, `portfolio_engine::PortfolioState::restore_book` and `portfolio::RestoredPosition::lots` take lots as `(Decimal, Price, Option<Timestamp>)`.
- An `adoptions` file is read by v0.7.0 with any column named `opened_at` ignored. v0.8.0 refuses the file at load when that header stands twice (`AdoptionsFaultKind::Malformed`) or when a cell of it is neither empty nor an RFC 3339 instant (`BadOpenedAt`), reported as a configuration error; an empty cell means unknown. Remove or correct the column.
- A journal adoption lot and a saved lot require `opened_at`, and the manifest's `adoptions_sha256` changes for any file with lots.
- `accounting_file::AdoptionsFaultKind` has the new variant `BadOpenedAt`.
- `connector_client::OrdersClientSettings` has the new field `left_out`.
- `connector_client::QueryConnectError` has the new variant `BadLeftOut`.
- `portfolio_engine::BookSettings` has the new field `left_out`.
- `portfolio_engine::Difference` has the new variants `LeftOutMismatch` and `LeftOutTraded`.
- `portfolio_engine::ReportRow` has the new variants `LeftOut` and `LeftOutTraded`.
- `portfolio_engine::ReportFault` has the new variants `LeftOutMismatch` and `LeftOutTraded`.
- `portfolio_engine::Defect` has the new variants `LeftOutMismatch`, `LeftOutTraded`, `LeftOutMismatchAndTraded`, `DuplicateRowAndTraded`, `ForeignScopeAndTraded` and `CurrencyAndTraded`.
- `node::ReconciliationRow` has the new variants `LeftOut` and `LeftOutTraded`.
- `node::Code` has the new variants `RecordDisabled`, `LeftOutMismatch` and `LeftOutTraded`, and `Code::ALL` is `[Code; 51]` instead of `[Code; 48]`.
- `node::Output`, `node::Message` and `node::OutputData` have the new variant `StrategyRecord`.
- `strategy_engine::Output` has the new required method `record`.
- `strategy_engine::RegistrationSettings` has the new field `record`.
- `strategy_engine::Refusal` has the new variant `RecordDisabled`, and `Refusal::ALL` is `[Refusal; 6]` instead of `[Refusal; 5]`.
- `strategy_engine::testing::Recorded` has the new variant `Decision`.
- `node_app::Status` has the new field `left_out`.
- A configuration with `adoptions` lots writes a manifest whose encoded length can differ from v0.7.0's by a few bytes, so one set just within `node.manifest_bytes` is refused at startup, naming `node.manifest_bytes`; raise the limit.
- `node-app` needs projection schema version 4 and refuses version 3.

### Changes in v0.8.0

- **Breaking:** the replay revision is 4, so every stream is a new stream in every profile, the
  data-only one included: a stream written by v0.7.0 or earlier is refused at startup and by
  `Config::open_reader` with `ManifestMismatch`. **Migration** Follow item 1 above: start a new
  stream, and keep the binary that wrote the old one to read or finish it.
- **Additive:** a strategy can [record a decision](rust/crates/strategy-engine/README.md#recording-a-decision)
  with its turn, including in shadow. Set `strategy.registrations[].record` to keep these
  outputs; the default is `false`, and a registration that does not record gets
  `Refusal::RecordDisabled` in its callback and nothing is committed. The record is a journal-only
  output, `node::OutputData::StrategyRecord`, read after shutdown with `Config::open_reader`. A
  record spends one of `capacity.emissions`. `strategy_engine` exports `DecisionRecord` and
  `Emitter::record`, and `node` exports `StrategyRecord`.
- **Breaking:** `node-app` needs projection schema version 4 and refuses version 3. **Migration**
  Follow item 2 above: run `node-migrate` before you start the new binaries.
- **Additive:** read decisions while the node runs in `projection_strategy_record`.
  `projections-postgres` exports `STRATEGY_RECORD_MIGRATION`, and the projection schema is version 4
  (see the entry above for the migration). The current projector now needs `SELECT` and `INSERT` on
  the table; `node-migrate` grants them. No runtime role gets `DELETE` on it. A rebuild needs `DELETE`, which is reserved for
  maintenance, as the [`projections-postgres` README](rust/crates/projections-postgres/README.md#database-roles) says.
- **Breaking:** `strategy_engine::Output` has a new required method `record`, and
  `strategy_engine::testing::Recorded` a new variant `Decision`, `strategy_engine::Refusal` a new
  variant `RecordDisabled` (and `Refusal::ALL` has six entries), and `RegistrationSettings` a new
  field `record`. **Migration** Implement `record` in a custom `Output`, set `record` in
  `RegistrationSettings` literals and add arms for the new variants to exhaustive matches.
- **Breaking:** `node::Output`, `node::Message` and `node::OutputData` have a new variant
  `StrategyRecord`, and `node::Code` has `RecordDisabled`, `LeftOutMismatch` and `LeftOutTraded`
  (`Code::ALL` has 51 entries). **Migration** Add arms to exhaustive matches. The saved numbers of
  the existing fault codes keep their values: `Code::ALL` is append only.
- **Additive:** every lot has an opening time. A fill opens its lot at the fill's `executed_at`.
  An adopted lot has the time from the new optional `opened_at` column of the
  [adoptions file](rust/crates/accounting-file/README.md#adoptions), an RFC 3339 instant with an
  offset and at most nine fractional digits; an absent column or an empty cell means unknown. A
  close takes the oldest lots first and leaves the time of a remainder as it was. Two adoptions of
  one evidence id that differ only in an opening time conflict.
- **Breaking:** `Position::lots()` yields `(Decimal, Price, Option<Timestamp>)` in booking order.
  **Migration** Change `(quantity, price)` to `(quantity, price, opened_at)` or to
  `(quantity, price, _)`, and supply the same triples to `RestoredPosition::lots`, `Book::restore`
  and `PortfolioState::restore_book`.
- **Breaking:** `AdoptedLot` has the field `opened_at`, and `Adoption::lots()` yields `AdoptedLot`
  values instead of a slice. **Migration** Add `opened_at: Some(timestamp)` or `opened_at: None` to
  `AdoptedLot` literals and iterate `Adoption::lots()` directly. Handle
  `AdoptionsFaultKind::BadOpenedAt` in exhaustive matches.
- **Breaking:** v0.7.0 read an `adoptions` file and ignored any column named `opened_at`. v0.8.0
  refuses the file at load when that header stands twice (`AdoptionsFaultKind::Malformed`) or when
  a cell of it is neither empty nor an RFC 3339 instant (`BadOpenedAt`), reported as a
  configuration error; an empty cell means unknown.
  **Migration** Remove or correct the column.
- **Breaking:** journal adoption lots and saved lots require `opened_at`, as Unix nanoseconds or
  `null`. The digest in the manifest is written as 32 decimal bytes, so the manifest's encoded
  length can change by a few bytes, and a `node.manifest_bytes` set to the old length can refuse
  the opening, naming `node.manifest_bytes`. **Migration** Start a new stream; see item 3 above,
  and raise `node.manifest_bytes` if startup names it.
- **Additive:** in the full profile, list holdings the node must never trade in
  [`orders_client.left_out`](rust/crates/connector-client/README.md). The default is empty. Each
  entry names a `conid`, a configured `book`, a `currency` and a signed nonzero `quantity`. The
  query client reports them first, in configuration order, and the books require one exact match
  for each. A missing or changed holding raises `left_out_mismatch`, and an execution in one raises
  `left_out_traded`; a trade can be neither classified away nor booked. A non-empty list is part of
  the manifest, so it needs a new stream. An invalid entry is refused at startup, naming
  `orders_client.left_out`, `orders_client.left_out.conid`, `orders_client.left_out.currency`,
  `orders_client.left_out.quantity` or `orders_client.left_out.book`; no configuration that loads
  today is affected, because the key defaults to empty. `connector_client` exports `LeftOutSetting` and
  `LeftOutBook`, and `portfolio` exports `LeftOut`.
- **Breaking:** `OrdersClientSettings`, `BookSettings` and `node_app::Status` have a new field
  `left_out`, `portfolio_engine`'s `ReportRow`, `Defect`, `Difference` and `ReportFault`,
  `node::ReconciliationRow` and `connector_client::QueryConnectError` have new variants.
  **Migration** Add `left_out: Vec::new()` to `OrdersClientSettings` and `BookSettings` literals
  and `left_out` or `..` to `Status` patterns and literals, and handle the new variants in
  exhaustive matches.
- **Additive:** read each [left-out holding](rust/crates/node-app/README.md#holdings-outside-the-book)
  in `Status::left_out`. One line per entry says what the latest ended report of this process
  said. The readings **start fresh at every start**, restarts from a snapshot included, with
  `nothing reported yet`. `node_app` exports `LeftOutStatus` and `LeftOutReport`.
- **Additive:** a `left_out_mismatch` hold is released only after a later report agrees, unlike
  `position_mismatch`, which an operator can release while the report still differs. A
  `left_out_traded` hold is never released in its stream. After a restart in that stream the whole
  node stays held while it stands, because every book must agree before the start-up hold or a
  fault hold can be released; reconcile the trade outside the node and open a new stream. There is
  no acknowledgement of a changed quantity inside a stream.
  `controls_engine::ControlsState::refuse_release` records such a refusal.
- **Additive:** `portfolio_engine::report_end_with_trade_hold` ends a report while a trade hold
  stands; `report_end` calls it without one. `journal::SchemaVersion` is public, and a payload can
  version its own fields with it.
- **Additive:** document and test when a buy can spend the proceeds of a full or partial sell
  fill. A fill's proceeds count from the turn that books it, and those of the part still working
  never do. The node does not enforce a venue's restrictions on spending unsettled proceeds. See
  [When sale proceeds may be spent](docs/architecture.md#when-sale-proceeds-may-be-spent).

### Journal compatibility of v0.8.0

**Replay revision.** 4. v0.7.0 and v0.6.0 wrote revision 3.

**Earlier streams.** No stream written by v0.7.0 or an earlier release is read or resumed in any
profile. This includes the data-only stream that v0.7.0 resumed from v0.6.0. Startup and
`Config::open_reader` compare the stored manifest with the one the configuration makes before they
take the stream's lock, load a snapshot or replay a turn, and refuse it with `ManifestMismatch`.
The refused stream keeps its committed end, snapshot and pending deliveries, and v0.8.0 posts none
of its pending notices and does not read it. It does not choose rows by stream, though: a relay
that a new publishing stream starts sends every unsent row of the outbox table in sequence order,
including rows a refused stream left, as the [`node-app` README](rust/crates/node-app/README.md#data-publication) says. Keep the binary that wrote the stream, with its configuration
and schema, to read or finish it and to send what it owes first, and do that before `node-migrate`.
That is v0.7.0 for a stream it wrote or resumed; it refuses unstamped v0.4 and v0.5 streams and
some v0.6.0 configurations, as its own notes say, so those stay with the release that can read
them. Streams of v0.4 and v0.5 stay refused by v0.8.0. The full profile writes no sending stream: it runs in shadow.

**What v0.7.0 stored.**

| Stored by v0.7.0 | In v0.8.0 |
|---|---|
| A stream and its manifest (data-only or full) | Refused with `ManifestMismatch`. Start a new stream. |
| Its snapshots, with saved lots | Refused with the stream; never loaded. A saved lot without `opened_at` is not read either. |
| The inbox, journal, snapshot and delivery tables | Used as they are. No schema step. |
| The projection, fee and audit tables (schema version 3) | Need step 0004. Run `node-migrate`; `projection_strategy_record` is new. |
| The outbox table and its rows | Used as they are. Format unchanged. Send the rows of a refused stream with v0.7.0 before the upgrade: a v0.8.0 relay sends every unsent row, whatever its stream. |
| The audit chain | Unchanged and kept: the migration does not touch `projection_audit` or its head, and strategy records add no audit entry. |
| The migration history table | Used as it is; the step is appended. |

**Schema and roles.** One new step: projection schema version 3 to 4, `0004_strategy_record.sql`,
which creates `projection_strategy_record`, deletes all rows of `projection_cursor` so the current
projections replay from the start, and sets the version. The audit head has its own cursor and is
not cleared. The current projector needs `SELECT` and `INSERT` on the new table, which
`node-migrate` grants with the roles you already have; it grants no runtime role `DELETE`. A rebuild needs `DELETE`, which is reserved for maintenance, as
the [`projections-postgres` README](rust/crates/projections-postgres/README.md#database-roles) says. v0.8.0 refuses schema
version 3, and v0.7.0 refuses version 4.

**Snapshot compatibility.** A saved lot has the required field `opened_at` (Unix nanoseconds or
`null`). A report in progress can now hold the defects `left_out_mismatch`, `left_out_traded`,
`left_out_mismatch_and_traded`, `duplicate_row_and_traded`, `foreign_scope_and_traded` and
`currency_and_traded`. A build without these values cannot read a snapshot that holds them. The
left-out rows and the new difference kinds are not saved: a snapshot keeps the count of differences
and the reconstructed rows hold no left-out row. The fault codes `record_disabled`, `left_out_mismatch` and
`left_out_traded` extend the saved list at its end: a hold saved before keeps its number.

**Limits and sizes.** No configured limit changed and the manifest's size does not grow for a
configuration that does not use the new settings. A configuration with `adoptions` lots does
change: the digest differs and is written as 32 decimal bytes, so its encoded length can change by a
few bytes (114 became 116 for a file of one lot with no opening time). If `node.manifest_bytes` was
set to the exact old length, raise it. On a 64-bit target the sizes of `Input` grow from 360 to
408 bytes, `ReceivedInput` from 448 to 496 and `External` from 432 to 480, as the tests
`message_sizes_are_pinned` and `a_queued_input_stays_within_the_envelope_budget` pin. All stay
within the fixed `MAX_ENVELOPE_BYTES` of 512; no configured limit counts in these sizes, so no
setting needs a change for them.
A decision record spends one `capacity.emissions` of its callback. A journalled adoption is longer
by one `opened_at` for each of its (at most seven) lots. A report that opens with the left-out rows
counts them in its rows. `Code::ALL` has 51 entries and `Refusal::ALL` six.

**What a manifest binds.** Besides the revision, a manifest now binds a non-empty
`orders_client.left_out`, in the order written, and `adoptions_sha256`, which hashes each lot's
opening time or `null`. A registration's `record` is bound when the configuration states it. An
empty `left_out` list leaves the manifest as it would be without the key. Apart from the revision,
a configuration with no `adoptions` lots, no non-empty `left_out` and no `record` makes the same
manifest bytes as in v0.7.0, and the encodings of the existing journal records, the outbox rows and
the audit entries are byte for byte the same.

**Upgrade.** Stop the node, both projectors and any relay, and back up the schema. Run
`node-migrate` as item 2 says. Start v0.8.0 with a new stream: fresh `node.stream` and
`node.manifest` ids, and the same `adoptions` file or one with `opened_at` filled in. Reconcile
before you release the start-up hold, and never splice the histories of the two streams.

**Going back.** Stop the node. Restore the pre-upgrade backup, with its migration history, before
any new write, and start v0.7.0 with its own stream and configuration. v0.7.0 cannot read a stream
of revision 4 or schema version 4. After v0.8.0 has committed, keep the journal and fix forward.

### Holding left out of a book

A node whose book has a left-out holding shows one status line for it in `Status::left_out`, as
the [`node-app` README](rust/crates/node-app/README.md#holdings-outside-the-book) shows. A line
starts at `nothing reported yet` at every start and changes when a report that this process asked
for ends: `agrees`, `differs`, `row missing`, or `repeated row, last` with the last of them. A line
that agrees describes only that holding; other differences, an incomplete report or a trade can
still keep the account halted. The two holds, and what a restart leaves held, are in item 4 above.

## [0.7.0]

`node-app` now runs the full profile in shadow: your strategies run through the whole chain and
no order command is sent. It admits venue facts and signed messages, serves the two signed
endpoints, asks the venue's read-only queries and asks again after a restart, opens the books with
adopted positions and follows movements and classifications files.

**A data-only stream that v0.6.0 wrote is read and resumed.** The replay revision is still 3. Keep
the same configuration, `node.build` included. The exception is a configuration that states one
currency code with two scales. v0.7.0 refuses that configuration when it loads it. So v0.7.0
neither resumes nor reads the stream, posts none of the stream's pending notices and sends none of
its unsent outbox rows. Keep v0.6.0 with the unchanged configuration to read or finish the stream
and to send what it owes first, then correct the scales and start a new stream. A stream of the full
profile is a new stream: v0.6.0 started no such node, and a data-only stream cannot be continued
with strategies.
[Journal compatibility](#journal-compatibility-of-v070) has the details.

**A configuration you have not changed can now be refused at startup:** for one currency code
stated with two scales, for two broker accounts that share a secret or a user name, for an
adoptions file that is missing, cannot be read or that the books cannot take, or for a manifest
that its adoptions make longer than `node.manifest_bytes`. v0.6.0 never opened the adoptions
file. The shipped `examples/full.json` needs `adoptions.csv` in the working directory. Only the
currency rule reaches a data-only configuration: it has at most one broker account, that of
`publication`, and takes no adoptions.

**Shadow sends no order command.** Sending orders is a later release. See
[what shadow does](#shadow-in-v070).

### Breaking changes from v0.6.0

Match the items below to the **Breaking:** entries in [Changes in v0.7.0](#changes-in-v070).
Each entry gives the steps under **Migration**. All of them are in `node-app`: no other crate's
library code changed, and no public function of `node-app` changed its signature.

- `node-app` adds the fields `last_movements_fault`, `last_classifications_fault`, `inbox_retry`, `query_load`, `last_query_fault` and `opening_stopped` to `Status`.
- `node-app` adds the variants `Queries`, `Movements`, `Classifications` and `Listen` to `Error`.
- `node-app` adds the variant `Adoptions` to `ConfigError`.
- `node-app` adds a type parameter for the strategy to `Running`, which defaults to `NoStrategy`.
- `node-app` refuses one currency code stated with two scales, naming `node.instruments.definitions.currency/scale`, `portfolio.books.opening_cash.scale` or `risk.policies.notional.scale`.
- `node-app` refuses two broker accounts with the same secret, naming `approval.broker.secret_file`, `operator.broker.secret_file` or `publication.credential`, or with the same user name, naming `approval.broker.user` or `operator.broker.user`.
- `node-app` reads the adoptions file when it loads a configuration and refuses one that is missing, cannot be read or that the books cannot take with `ConfigError::Adoptions`, or with `adoptions.owner/strategy.registrations` for an owner not registered for its row.
- `node-app` writes a longer manifest for a configuration with `adoptions`, so one just within `node.manifest_bytes` is now refused.
- `node-app` names other settings for some configurations that v0.6.0 already refused.

### Changes in v0.7.0

- **Additive:** `node-app` [starts a node of the full profile in shadow](rust/crates/node-app/README.md#run-the-full-profile-in-shadow)
  with `start_full` and `start_full_with_poster`. It runs your strategies and sends no order
  command. A registration of several accounts is refused. `start` and `start_with_poster` keep
  their signatures and still refuse the full profile.
- **Breaking:** `node-app`'s `Running` has a second type parameter, for the strategy. It
  defaults to `NoStrategy`, so `Running<P>` still names the handle of a data-only node.
  **Migration** Where your code must also take the handle of a full node, add a parameter
  `S: Strategy` and write `Running<P, S>`.
- **Additive:** a `node-app` calendar schedule takes
  [execution `phases`](rust/crates/node-app/README.md#run-the-full-profile-in-shadow). An order
  clears only in a phase listed there. The calendars are part of the manifest, so adding
  `phases` to a configuration needs a new stream.
- **Additive:** `node-app` can [admit venue facts and signed messages](rust/crates/node-app/README.md#venue-facts-and-signed-messages)
  from the JetStream consumer of its `facts` settings.
- **Additive:** `node-app` builds, serves and supervises the full profile's
  [signed endpoints](rust/crates/node-app/README.md#signed-endpoints).
- **Additive:** `node-app` [asks the venue's read-only queries](rust/crates/node-app/README.md#venue-queries)
  of the full profile and gives each answer back to the node. It exports `QueryLoad`,
  `QueryFaultCode` and `QueryConnectError`.
- **Additive:** a restored `node-app` node of the full profile
  [asks again about the commands](rust/crates/node-app/README.md#after-a-restart) it had no answer
  for, each once, and sends none again.
- **Additive:** a `node-app` node of the full profile
  [adopts its opening positions](rust/crates/node-app/README.md#how-the-books-open) after
  `Start`, before any arrival from outside, until the first release of the start-up hold.
- **Additive:** a `node-app` node of the full profile
  [follows its movements and classifications files](rust/crates/node-app/README.md#following-movements-and-classifications)
  once its books have opened.
- **Additive:** `node-app` exports `AdoptionsStartError`, `AdoptionsFaultKind`, `MovementsFault`,
  `MovementsFaultKind`, `MovementsStartError`, `ClassificationsFault`, `ClassificationsFaultKind`
  and `ClassificationsStartError`.
- **Breaking:** `node_app::Status` has six new fields: `last_movements_fault`,
  `last_classifications_fault`, `inbox_retry`, set while a failed inbox store is retried,
  `query_load`, `last_query_fault` and `opening_stopped`, the code of what stopped the opening.
  **Migration** Add the fields or `..` in patterns, and the fields or `..Default::default()` in
  literals.
- **Breaking:** `node_app::Error` has four new variants: `Queries`, `Movements` and
  `Classifications`, for a query client or a file reader that cannot start, and `Listen`, for a
  listener that cannot be bound. **Migration** Add arms to exhaustive matches.
- **Breaking:** loading a `node-app` configuration with `adoptions` now
  [reads the file](rust/crates/node-app/README.md#how-the-books-open), in `Config::load` and
  `Config::from_document`. v0.6.0 never opened it. It refuses a file that is missing, cannot be read
  or that the books cannot take with the new variant `ConfigError::Adoptions`, which names the fault
  and, where one line is at fault, its number. It refuses an owner that is not registered for its
  row with `adoptions.owner/strategy.registrations`. The manifest names what was read, so a changed
  file needs a new stream. **Migration** Add an arm to exhaustive matches on `ConfigError`, and keep
  the file with the configuration. The shipped `examples/full.json` needs
  [`adoptions.csv`](rust/crates/node-app/examples/adoptions.csv) in the working directory.
- **Breaking:** a `node-app` configuration with `adoptions` has a longer manifest, which holds
  their digest, so one just within `node.manifest_bytes` is refused at load, naming that
  setting. **Migration** Raise `node.manifest_bytes`.
- **Breaking:** `node-app` now refuses a configuration that states one currency code with two
  scales among the opening cash, the instrument definitions and the risk policies' value caps.
  This also applies to data-only nodes. The refusal is at load, so v0.7.0 neither resumes nor
  reads a stream of such a configuration. With it, v0.7.0 posts none of the stream's pending
  notices, sends none of its unsent outbox rows and applies no further turn to its projections.
  **Migration** Keep v0.6.0 with the unchanged configuration to read or finish the stream and to
  send what it owes first. Then state each currency with one scale, and start a new stream with
  new `node.stream` and `node.manifest` ids. A node of the new stream posts none of the old
  stream's notices; the relay of its `publication`, on the same schema, sends the unsent rows
  there in order, the old stream's included. It does not pass a row parked after 20 failed
  attempts: that row and every row behind it wait, across restarts, until you
  [reset it](rust/crates/node-app/README.md#data-publication).
- **Breaking:** `node-app` now refuses a configuration in which two of the broker accounts
  (`facts`, `approval.broker`, `operator.broker` and `publication.credential`) have the same
  secret, even in different files, or in which two of `facts`, `approval.broker` and
  `operator.broker` state the same user name. **Migration** Give each account a secret of its own.
  A user name is optional: an account without one keeps using its secret as a token, and stating
  one makes that secret a password. Where `facts`, `approval.broker` or `operator.broker` states a
  user name, no other of them may state the same one. `publication` has no user name setting.
- **Breaking:** `node-app` names other settings for some configurations that v0.6.0 already
  refused. Two signed endpoints with one publisher now name
  `approval.publisher/operator.publisher`, and a shared or unprotected secret or a shared user
  name names the account's own setting, where v0.6.0 named `approval.broker/operator.broker` or
  the endpoint's publisher settings. **Migration** Update code that matches on these names.
- Tests with stored nodes now cover the refusals of the design's
  [proof before a place leaves](docs/design/node-library.md#proof-before-a-place-leaves) and
  several refusals at startup. No library behaviour changes.

### Shadow in v0.7.0

The production chain runs as it would for a sending node. A place that clears is committed as a
command. A later turn returns it as `DeliveryCheck` with `shadow_withheld`: execution closes the
order as never sent and risk frees its reservation. A process that ends between a place's commit and
its withholding restarts with the command still owed. It returns as unknown, because the node cannot
tell from the record that nothing was sent: the node
[asks the venue](rust/crates/node-app/README.md#after-a-restart) about it, and the order stays open
with its reservation until an answer settles it.

The node sends no order command: it has no command transport, a place is withheld, a cancel returns
`NotSent`, which the journal records as an unknown outcome of the cancel, and no setting or call
turns sending on. The node's README has
[the whole of it](rust/crates/node-app/README.md#run-the-full-profile-in-shadow).

A node of the full profile takes `publication`, and the shipped `examples/full.json` has it. No
test runs a full node with it: the publication tests run data-only nodes.

Before you add accounts, know two limits:

- **Each registration has one account.** A strategy's position is attributed to the strategy and
  the instrument, not to an account, so startup refuses a registration of several accounts.
  Registrations of one account each may share a node.
- **A risk rule binds the scope it is written for.** A long-only rule of the node counts the
  node's whole position in an instrument, so with several accounts on a node it does not keep one
  account from selling what only another account holds. Give each account, or each strategy, its
  own rule.

### Journal compatibility of v0.7.0

**Replay revision.** 3, as in v0.6.0.

**Earlier streams.** A data-only stream of v0.6.0 is read and resumed by a data-only node with the
same configuration, with or without `publication`. A configuration that v0.7.0 refuses for its
currency scales is refused when it is loaded, so v0.7.0 neither resumes nor reads its stream, and
delivers nothing that stream still owes. Keep v0.6.0 with the unchanged configuration to read or
finish it and to send what it owes first, then correct the scales and start a new stream. v0.6.0
wrote no stream of the full profile. Streams of v0.4 and v0.5 are refused, as by v0.6.0.

**What v0.6.0 stored.**

| Stored by v0.6.0 | In v0.7.0 |
|---|---|
| A data-only stream and its manifest | Read and resumed. No step. |
| Its snapshots | Loaded. No step. |
| The inbox, journal, snapshot and delivery tables | Used as they are. No schema step. |
| The projection, fee and audit tables | Used as they are. No schema step. |
| The outbox table | Used as it is. No schema step. |
| The migration history table | Used as it is. No schema step. |
| Outbox rows | Format unchanged. Unsent rows are sent as before; a parked row and those behind it wait until [reset](rust/crates/node-app/README.md#data-publication). |

**Schema and roles.** There is no new migration step and no new grant.

**What a manifest binds.** A full-profile manifest now also holds a SHA-256 digest of the
adoptions read from the `adoptions` file, in the file's order. A manifest without `adoptions`
leaves the field out and keeps its bytes.

**Limits and record counts.** No limit changed and a data-only node records what it did before. A
manifest with `adoptions` is longer: raise `node.manifest_bytes` if loading refuses its size. A
full node records venue facts, signed messages, adoptions, accounting inputs and query answers,
and the turns they cause.

**Upgrade.** Stop the node. Start v0.7.0 with the same configuration on the same schema. A full
node needs a new stream, with new `node.stream` and `node.manifest` ids. If v0.7.0 refuses the
configuration for its currency scales, it neither resumes nor reads the stream and posts or sends
nothing with that configuration: first run v0.6.0 with it unchanged, to read or finish the stream
and to send its pending notices and unsent outbox rows. Then correct the scales and start a new
stream.

**Going back.** Stop the node and start v0.6.0 with the same configuration on the same schema: it
resumes a data-only stream that v0.6.0 wrote, with the turns v0.7.0 added. v0.6.0 does not load a
calendar schedule that states `phases`, even as an empty list, and the manifest holds the
calendars, so removing the field does not help: v0.6.0 cannot resume a stream whose configuration
states it. It starts no full node.

## [0.6.0]

A data-only node can now publish its data facts to JetStream, and a bar stream can warm up
with up to 500 daily bars. A node no longer resumes a stream written under other replay rules,
a recovery no longer hides a close that is due and missing, and a data timer that is due is kept
until its check has run.

**Every stream that `node-app` wrote in v0.4 or v0.5 is refused by v0.6.0, also one with a
snapshot at its committed end. Nothing migrates it.** Keep the program and configuration that wrote it to read
or finish it, and start a new stream with new `node.stream` and `node.manifest` ids and a new
`node.build`, as the [new stream procedure](docs/design/node-library.md#release-plan) describes.

### Breaking changes from v0.5.1

Match the crate names below to the **Breaking:** entries in [Changes in v0.6.0](#changes-in-v060).
Each entry gives the steps under **Migration**.
[Journal compatibility](#journal-compatibility-of-v060) says what happens to stored data.

- `node-app` refuses every stream written by v0.4 and v0.5, at startup and in `Config::open_reader`.
- `node-app` adds the variant `ManifestMismatch` to `RunnerError` and returns it at startup instead of `RunnerError::Store(StoreError::WrongStream)`.
- `node-app` adds the variant `Publication` to `Error`.
- `node-app` adds the field `publication_stall` to `Status`.
- `node-app` starts a data-only configuration with `publication`, which v0.5.1 refused at startup.
- `node-app` writes a larger manifest, so a configuration just within `node.manifest_bytes` is now refused.
- `contracts` adds the variant `NodeData` to `Event`.
- `contracts` exports new names at its root, some of which make a glob import beside `data-engine` or `market-data` ambiguous.
- `inbox`, `journal-postgres`: `InboxStore::hold` takes the source tag as a new first argument.
- `journal-postgres` records a held receipt only for the input with its source tag and key.
- `data-engine`: a recovery keeps or records a missing bar that is past its grace, which changes replay of a journal with a recovery input.
- `connector-client`, `node-app` accept a bar stream's `history` of 101 to 500, which v0.5.1 refused at startup.
- `data-engine` keeps a due timer until its check has run and `DataState::restore` takes one more argument; `node`'s data snapshot may hold the rearmed flag, and an earlier snapshot loads with it unset.

### Changes in v0.6.0

- **Breaking:** `node-app` writes a [replay revision](rust/crates/node-app/README.md#replay-revision)
  into each stream's manifest and refuses a stream with no revision or another one, before it
  loads a snapshot or replays a turn. A refused stream is left as it was. Startup returns
  `RunnerError::ManifestMismatch` and `Config::open_reader` returns
  `ReaderError::ManifestMismatch`. **Migration** Start a new stream, as above.
- **Breaking:** `node-app` adds `RunnerError::ManifestMismatch`. A changed setting that is part
  of the manifest returns it too. **Migration** Add an arm to exhaustive matches, and move any
  handling of `RunnerError::Store(StoreError::WrongStream)` to it.
- **Breaking:** `node-app` adds the replay revision to the manifest, which grows by a few bytes.
  **Migration** Raise `node.manifest_bytes` if loading now refuses the manifest's size.
- **Breaking:** both `node-app` entry points accept
  [`publication`](rust/crates/node-app/README.md#data-publication) on a data-only node and send
  the data facts to JetStream, at least once and in journal order for a stream. v0.5.1 refused
  such a configuration at startup. **Migration** To keep the data local, remove `publication`.
  To publish, name a relay role in the [migration](rust/crates/node-app/README.md#migrations),
  give `publication.relay` that role's connection URL and create the JetStream stream before the
  node starts.
- **Breaking:** `node_app::Status` has a new `publication_stall` field and `node_app::Error` a
  new `Publication` variant. **Migration** Add the field or `..` in patterns and literals, and
  an arm to exhaustive matches on `Error`.
- The [`node-app` writer](rust/crates/node-app/README.md#data-publication) stores one
  `node.data` outbox row per selected output in the transaction that commits the turn.
- **Additive:** `node-app` exports `PublicationStall` and `PublicationError`,
  `outbox::Relay::stall` reports whether the oldest unsent row is overdue or parked, and
  `facts_nats::connect_with_token` connects with a token held in memory.
- **Breaking:** `contracts` reads and writes [`node.data` version 1](rust/crates/contracts/README.md)
  for admitted observations, refusals, quality changes and recoveries, as the new variant
  `Event::NodeData`. Existing wire formats are unchanged, and an earlier release does not
  decode the new event. The crate also exports the types of these events at its root. Some share
  a name with a type of another crate: `Continuity`, `Freshness`, `MissingRange`, `Observation`
  and `StreamKind` with `data-engine`, and `Aggressor` with `market-data`. **Migration** Add an
  `Event::NodeData(_)` arm to exhaustive matches, and upgrade a consumer before it subscribes to
  these events. A caller that glob-imports `contracts` with either crate and uses one of these
  names must name it by its path.
- **Breaking:** `inbox::InboxStore::hold` now takes the publisher's mapped source tag (`u16`)
  as its first argument after `self`. `journal-postgres` implements the new signature and
  `node-runtime::Bridge` supplies the tag from `Inbound::source`. No database migration is
  needed. **Migration** Pass the tag in calls to `hold`, and take it in your own implementations.
- **Breaking:** **Fixed:** `journal-postgres` binds a held receipt to its input by source tag
  and key. A local turn with the same key under another tag can no longer take it. Such a
  batch is refused with `StoreError::InvalidBatch`. **Migration** Give local inputs no source
  key. A caller that drives the journal itself may instead append them with their own receipts
  through `append_with_receipts`.
- **Additive:** [`node-runtime`](rust/crates/node-runtime/README.md#inbox-admission) adds
  `Bridge::turn_with` and `Bridge::wait_with` to take local arrivals alongside broker
  deliveries. Broker-only callers can keep using `turn` and `wait`.
- **Breaking:** `connector-client` and `node-app` take a bar stream's `history` up to 500, from 100
  (`MAX_HISTORY`). v0.5.1 refused 101 to 500 at startup: `DataClient::start` returned
  `StartError::HistoryTooLong` and `node-app` refused the configuration. Such a value now starts.
  The [data client](rust/crates/connector-client/README.md#history) asks for the bars in ranges of
  at most 100 expected bars, under one `deadline` for the whole catch-up, and sends nothing unless
  every range is whole. A changed `history` is a changed manifest: a node needs a new stream for it.
  **Migration** If you relied on the refusal to limit `history`, check the value yourself.
- **Breaking:** **Fixed:** a [recovery](rust/crates/data-engine/README.md#recovery) no longer
  clears a bar stream's missing-bar defect while a close past its grace is still missing
  ([#395](https://github.com/white07S/portfolio-core/issues/395)). An open miss stays open and
  is left out of `Recovered::cleared`; a miss not yet recorded is recorded in the recovery's turn
  with its hold request. Where the calendar cannot judge at the recovery's time, as after its
  coverage has ended, an open miss stays open and the baseline is judged for no new one.
  **Migration** Do not take a recovery to mean that the defect cleared: read
  `Recovered::cleared`. Only a journal with a recovery input can replay differently.
  `backtest::run` feeds none, so no backtest needs a rerun for this change. A program that drives `node` itself starts a new stream, as
  [journal compatibility](#journal-compatibility-of-v060) says.
- **Breaking:** **Fixed:** a record or a recovery of one stream no longer replaces a data timer
  that is due before its check has run, so another stream's missing bar is recorded at that check
  ([#401](https://github.com/white07S/portfolio-core/issues/401)). The same holds for a timer
  armed again after a failed check. A recovery in
  [`data-engine`](rust/crates/data-engine/README.md#recovery) first records what its own stream
  missed before the recovery's time. A record at the first instant of the calendar's coverage is
  no longer judged at the instant before it, so it no longer reports `Unknown` or asks for a hold
  for that. `DataState::restore` also takes `DataState::rearmed`, which `node`'s data snapshot may
  now hold. A data snapshot written before this change has no such field and loads with it unset.
  **Migration** Pass what `DataState::rearmed` gave to `DataState::restore`. A journal or a
  backtest can give other results where a record or a recovery came while the data timer was due
  or armed again, or a record came at the first instant of the calendar's coverage. A program that
  drives `node` itself starts a new stream.
- **Fixed:** The [data-only example](docs/guides/data-only.md) and its acceptance test
  now recognize a missed bar recorded at startup when the close has already passed.
  No library behaviour changes.
- The [data-only tests](rust/tests/data_only.rs) cover all four startup timings
  around a bar's close and grace deadline, and a restart while the bar is still
  missing. No library behaviour changes.

### Journal compatibility of v0.6.0

**Replay revision.** 3. This is the first release that stamps one. It refuses a stream with no
revision, which is every stream of v0.4 and v0.5, and also one of revision 1 or 2, which only
builds of `main` between the releases wrote.

**What v0.5.1 stored.**

| Stored by v0.5.1 | In v0.6.0 |
|---|---|
| A `node-app` stream | Refused at startup and by `Config::open_reader`. Not resumed. |
| Its snapshots | Refused with the stream, before one is loaded. |
| The inbox, journal, snapshot and delivery tables | Used as they are. No schema step. |
| The projection, fee and audit tables | Used as they are. No schema step. |
| The outbox table | Used as it is. No schema step. |
| Outbox rows | A v0.5.1 node wrote none. Rows that other code wrote with `outbox::insert` keep their format and are sent as before. |

Notices that an old stream still owes are not delivered by v0.6.0, which does not open it.
Let the old program send them first.

The `journal-postgres` table format is unchanged, so its offline reader still reads an old
stream when given the stream's own manifest. A program that drives `node-runtime` itself has no
replay revision. It must change its manifest and start a new stream too: a journal with a
recovery while a close was past its grace, or with one of the cases of
[#401](https://github.com/white07S/portfolio-core/issues/401) above, does not replay the same,
and a snapshot at the end would hide that.

**Limits and record counts.** `history` may be up to 500, from 100. The manifest holds the replay
revision, so it is a few bytes longer. A recovery that is the first to find a close missing adds a
hold request, and the records that follow from the hold; one that finds a miss already open adds no
missing-bar request. A recovery also records what its stream missed before the recovery's time and
no check had recorded, with any hold that asks for, also when the baseline then clears it. A kept
timer lets its check record what a replaced timer left out. Publication adds one outbox row and one
obligation row for each published fact, and no journal record.

**Roles and grants.** Publication adds one dedicated relay role. Naming it in the migration
grants it `USAGE` on the schema and `SELECT` and `UPDATE` on `outbox`, and grants the writer
`INSERT` on `outbox`. Without publication the roles and grants are those of v0.5.1.

**Upgrade.** Stop the node with the program that runs it, after its pending notices are sent.
Keep that program and its configuration. Set new `node.stream` and `node.manifest` ids and a new
`node.build`, then start v0.6.0 on the same schema.

**Going back.** Run the old program with its old configuration and ids: v0.6.0 has not changed
its stream. It cannot open a v0.6.0 stream, and nothing is copied from one. Outbox rows that are
still unsent stay until a v0.6.0 relay sends them.

**Publication when the broker is away.** A node started while the broker is away fails start-up.
In a running node, events are delayed while the writer goes on committing.
After 20 failed attempts the oldest row is parked and holds back every row behind it. Delivery
resumes only after the [reset the README describes](rust/crates/node-app/README.md#data-publication).

**The destination's inbound check.** Startup refuses a destination stream that takes inbound
messages, and also refuses when more streams take one inbound publisher's subjects than the
server names in one answer. Both apply only with inbound publishers, which no configuration
that v0.6.0 starts has.

## [0.5.1]

You can now use a stopped node's validated configuration to read its journal.

There are no breaking changes. A journal written by v0.5.0 is read and replayed
unchanged under v0.5.1. The [v0.5.0 warning](#050) still applies to streams
written by v0.4.0. **Do not open a v0.4.0 stream with v0.5.1.**

- **Additive:** `node-app` adds [`Config::open_reader`](rust/crates/node-app/README.md#read-a-stopped-nodes-journal).
  It returns a read-only `JournalReader` that pages through committed turns in
  order. `ReaderError` reports failures when opening, reading or closing the stream.

## [0.5.0]

The node now reports each hold placement and release, even when trading stays halted.
This release also adds a startup check for Unix socket directories and an offline
reader for PostgreSQL journals.

**Do not open a v0.4.0 stream with v0.5.0. Before starting v0.5.0 for the first
time, set `node.stream` to a new stream ID and change `node.build` so the node
will refuse to open the old stream.** Keep the v0.4.0 build for existing journals.

A journal written by v0.4.0 does not replay under v0.5.0. Each hold placement or
release adds one output, and replay compares outputs exactly. With unchanged
configuration, `node-app` builds the same manifest. If the old stream ends in a
snapshot, v0.5.0 can resume without error and append turns. Neither version can
then replay the stream from the start.

### Breaking changes from v0.4.0

Match the crate names below to the **Breaking:** entries in [Changes in v0.5.0](#changes-in-v050).
Each entry gives the steps under **Migration**. Manifests and recordings need no
conversion. A journal does not carry over.

- `node` adds `Code::HoldPlaced` and `Code::HoldReleased` and expands `Code::ALL` from 46 to 48 entries.
- `node` adds the field `hold_reason` to `Notice`.
- `node` uses one more message and output per hold placement or release, changing replay.
- `notify-http` sends the new codes and an optional `hold_reason` field.
- `backtest` changes the `turn` columns in reports and the record positions in the journal.

### Changes in v0.5.0

- **Breaking:** `node` emits `Code::HoldPlaced` and `Code::HoldReleased` notices even
  when trading stays halted. Repeated requests for an active hold add no notice.
  **Migration** Handle both codes in exhaustive matches and add `hold_reason: None`
  to existing `Notice` literals. Include the field or `..` in patterns. Allow one more
  message and output per hold placement or release. Old notices still decode.
- **Breaking:** `notify-http` includes the hold reason in placement and release notices.
  Placement notices have severity `critical` for a halt and `warning` for a
  reduce-only restriction. Every release has severity `info`. The example configurations set
  `notify.min_severity` to `warning`, which filters out releases. Set it to `info`
  to receive them. A hold request that replaces the current fault with a different
  fault code produces a placement notice and no release notice.
  **Migration** Accept `hold_placed`, `hold_released` and the optional `hold_reason`
  field in HTTP receivers.
- **Breaking:** `backtest` adds a journal record for each hold placement or release.
  This shifts subsequent record positions and the `turn` values in reports.
  A v0.4.0 backtest journal cannot be verified or replayed under v0.5.0.
  **Migration** Rerun the backtest and regenerate stored reports and journals.
- **Additive:** `node::wire::optional_reason` is now public for serializing optional hold reasons.
- **Additive:** `session-uds` adds `check_acceptor_socket_path` to check the socket group
  and directory at startup in either mode. `accept` still checks both when it binds.
- **Additive:** `journal-postgres` adds [`PostgresReader`](rust/crates/journal-postgres/README.md#inspect-an-existing-stream-offline)
  to read committed turns from an existing stream with SELECT privileges. It excludes
  writers across pages and requires no migration. `OpenReaderError` distinguishes a
  missing stream from other errors.
- `journal-postgres` now runs `Journal::read` and `turn_for_output` on `PostgresJournal`
  in read-only transactions without locking the stream row. The new text of
  `Error::WriterBusy` is `another reader or writer owns this stream`.
  In `node-app` the message now reads `another reader or writer owns the stream`.

## [0.4.0]

[`node-app`](rust/crates/node-app/README.md) runs a data-only node with PostgreSQL.
This release also adds Unix sessions between users, a price grid per bar stream and
a journal lookup by output position. The [example](docs/guides/data-only.md) recovers
a missed bar and retries a notice after a restart. Publication and the full trading
profile remain [future work](docs/design/node-library.md#optional-publication-and-the-full-profile).

### Breaking changes from v0.3.0

Match the crate names below to the **Breaking:** entries in [Changes in v0.4.0](#changes-in-v040).
Each entry gives the steps under **Migration**. Existing manifests, recordings and journals need no conversion.

- `connector-client` adds `LivenessStartError::BadPeerUid`.
- `session-uds` adds `SocketGroupRequired` and `SocketGroupNotUsed` to `TransportError`.
- `data-engine`, `backtest` add `bar_price_step` to `StreamSettings`, `Stream` and `SourceDeclaration`, and add `Unfit::BarPriceStep`.

### Changes in v0.4.0

- **Breaking:** `connector-client` adds `LivenessClient::start_with_peer_uid` to require a
  specific Unix user on every connection. **Migration** Keep `LivenessClient::start` for
  the same-user default. Add an arm for `BadPeerUid` to exhaustive matches on
  `LivenessStartError`.
- **Breaking:** `session-uds` can run its two ends as different users. Set
  `TransportConfig::with_peer_uid` on each end and `with_socket_group` on the acceptor
  as described in the [security boundary](rust/crates/session-uds/README.md#security-boundary).
  **Migration** Add `SocketGroupRequired` and `SocketGroupNotUsed` to exhaustive matches
  on `TransportError`. The same-user default is unchanged.
- **Breaking:** `data-engine`, `backtest` accept an exact positive decimal string in
  `data.streams[].bar_price_step` for adjusted bars. Strategies receive these bars, but
  they cannot supply reference prices or simulated fills. Cross-source comparisons
  require matching grids. **Migration** Add `bar_price_step: None` in Rust literals for
  `StreamSettings`, `Stream` and `SourceDeclaration` to keep the instrument grid. Include
  the field or `..` in patterns. Handle `Unfit::BarPriceStep` when a recording declares a
  different step. To change or remove a step on an existing journal, start a new stream.
- `instruments` exposes `InstrumentSpec::check_sign` to check the price sign independently
  of the tick grid.
- `journal-postgres` adds `PostgresJournal::turn_for_output` to read the committed turn
  containing a pending output position. Existing callers and schemas need no changes.

### Running a data-only node

- `node-app` validates data-only and full configurations from files or JSON bytes,
  including source bindings and secret references. It builds the journal manifest and
  checks its encoded size against `node.manifest_bytes`. Allow room for the whole manifest.
  Startup accepts only the data-only profile without publication.
- [`node_app::migrate` and `node-migrate`](rust/crates/node-app/README.md#migrations)
  install and upgrade a dedicated PostgreSQL schema. Start with an empty schema and
  separate runtime roles. Rerunning the migration revokes schema `USAGE` and table,
  column and sequence grants from omitted roles, even those with only a column grant.
  Check membership in the migration role separately, since members may also create
  objects. A failed rollback preserves the installation error.
- `start` and `start_with_poster` assemble the six production engines, restore the latest
  valid snapshot and replay the remaining journal. The runner merges local inputs,
  handles timers and guards shadow dispatch. It has no order transport.
- Daily bars resume from the last committed close, with missing history first. Optional
  file closes require a matching `cross_source_price` detector per stream. The liveness
  client checks `node.session_peer_uid` on every connection.
- Current and audit projectors resume from PostgreSQL. A separate connection checks
  the entire audit chain at startup and periodically. A recorded break stops audit
  writes and places a hold.
- Use `notify` for HTTP or omit it and supply a `NoticePoster`. The writer continues
  committing while delivery runs. Retries and restarts preserve the notice key.
- Watch readiness, projection lag and faults through `Running::status`. Readiness
  leaves the startup hold in force. `run_until` supervises shutdown, commits `Stop`,
  drains notices and saves a snapshot within the configured deadline.

## [0.3.0]

The third release. It adds to the node of v0.2.0:

- the cash of each currency in the connector's account answer, a fee a connector publishes, and
  conversions of cash between currencies;
- adoption of the positions an account already holds, and their attribution to a strategy;
- an operator's endpoint over HTTP (`operator-http`, with `signed-http`), and reconcile and release
  commands carried out only while fresh;
- version 2 of a connector's order events and their translation, and executions that are not the
  node's as rows of a report;
- `accounting-file`: cash movements, conversions, adoptions and classifications from CSV files;
- an orders port that sends nothing, for shadow running;
- the history and repair of a daily bar stream;
- several instruments in one simulated venue and one backtest;
- cash movements and adoptions in a backtest's recording.

All crates are in `rust/crates`; the [list of crates](docs/guides/crates.md) says what each does.
These are libraries: no shipped program trades against a venue.
[Not built yet](docs/architecture.md#not-built-yet) lists what is missing.

**Reading the migration notes.** Every entry that needs a change on your side begins with
**Breaking:** and says what to do under **Migration**. The list below has one line for each, which
begins with the same crates as its entry; `movements-file`, which was in no release, is now
`accounting-file`. Entries run newest first, so apply them from the bottom up. **A journal or
saved state written by v0.2.0 is not read by this version: start a new journal.** What a note says
of a crate, type or saved form that v0.2.0 did not have concerns only programs built from a commit
of `main` between the two releases.

### Breaking changes

- `portfolio`, `portfolio-engine`, `node`, `strategy-engine`, `accounting-file`, `backtest`: cash
  conversions; the saved books, a movement's journal form and `Output` change.
- `connector-client`, `node`, `portfolio`, `portfolio-engine`, `venue-contract`: an execution that
  is not the node's is a report row; new enum variants, and the foreign-row policy takes an id.
- `backtest`, `accounting-file`: recordings may hold cash movements and adoptions; `RunSettings`
  and `Recording` gain a field.
- `contracts`, `operator-http`, `node`, `controls-engine`, `journal`: operator commands expire;
  the journal's message version is 3.
- `connector-client`, `example-strategies`: bar history; `DataStreamSettings` and `StartError`
  change, and the crossover is version 2.
- `movements-file` is now `accounting-file`: change the dependency and the imports.
- `contracts`, `connector-client`: the `order.fee` event; `order_event_input` takes the cash
  currencies.
- `node-runtime`, `node`: `ShadowOrders`; new variants of `Transport` and `Code`.
- `sim-venue`, `backtest`: several instruments; the run setting `instrument` is now `instruments`,
  `InvalidConfig` and `SimError` gain variants and `ReportError::Positions` is removed.
- `risk-engine`, `node`: an owned adoption is the strategy's position; `AdoptionChange` has a new
  field.
- `contracts`, `orders`, `connector-client`: the order events move to version 2.
- `signed-http`, `approval-http`: start-up refuses weak or shared approval keys.
- `contracts`: the `operator.command` event is a new variant of `Event`.
- `connector-wire`, `connector-client`, `ibkr-mapping`: the account answer carries a ledger of
  each currency; `QueryClient::start` takes the cash currencies.
- `portfolio`, `portfolio-engine`, `node`, `controls-engine`, `strategy-engine`: adoption; new
  types and variants, and earlier saved state is refused.
- `portfolio`: `RestoredPosition` has a `filled` field.

### Changes

- **Breaking:** `portfolio`, `portfolio-engine`, `node`, `strategy-engine`, `accounting-file`,
  `backtest`: a conversion of cash from one currency to another is one accounting input, applied to
  both currencies or neither, and it is neither a withdrawal and a deposit nor profit. New:
  `portfolio::CashConversion`, `Book::admit_conversion`, `ConversionChange`, `ConversionLeg`,
  `MovementTotals::conversions` (a term of `net()` and of the cash identity), the accounting kind
  `conversion`, which a source must be bound for, `AccountingInput::Conversion`,
  `Output::conversion`, `Fact::Conversion`, `Tag::ConversionFact`, `Event::Conversion`,
  `ApplyError::InvalidConversion` and `CurrencyNotHeld`, `AccountingRefusal::CurrencyNotHeld` and
  `accounting_file::MovementsFaultKind::BadCounter`.
  A movements file takes a row of the kind `conversion` with the columns `counter_currency` and
  `counter_amount`. The saved books gain a required `conversions` list and each saved total a
  required `conversions` amount, so **saved books without them are refused**. The totals a
  `movement` fact carries gain the same required amount: **the fact's journal form changed**. The
  journal's message version stays 3, because no release has carried version 3, and neither this
  build nor an earlier one reads the other's journals once a movement was booked, with or without
  a conversion. An earlier build also cannot read a journal, or a saved book, that holds a
  conversion. `RestoredAccounting` gains a type parameter for the conversions, and so do the
  signatures of `Book::restore` and `PortfolioState::restore_book`. **Migration:** add arms for the
  new variants to exhaustive matches; add `conversion` to `Output` implementations; give
  `MovementTotals::restored` the conversions total and `RestoredAccounting` the field
  `conversions`; `read_movements` now returns `MovementRow`, a movement or a conversion; and do not
  restore a snapshot of the books, or replay a journal that holds a movement, written by an
  earlier build.
- **Breaking:** `connector-client`, `node`, `portfolio`, `portfolio-engine`, `venue-contract`: an
  execution that is not the node's is a row of the report, not a gap. The query client gives
  `node::ReconciliationRow::UnattributedExecution { execution_id, executed_at }` for an execution
  the connector ties to no place command (no `instrument`: a trade made by hand, a conversion of
  currency, another program's order), whatever its client order id and contract, so it no longer
  leaves the executions kind incomplete; one without its id or its time still does, and one with
  its `instrument` is read as before. The books take the row as foreign and halting unless a
  classification names its id; an id their ledger holds differs whatever is classified. It books
  nothing. The row is written
  `{"unattributed_execution": {"execution_id": ..., "executed_at": ...}}` in the journal, whose
  message version stays 3, and the saved books gain a required `unattributed` list of the rows
  being staged, so saved books without it are refused. An earlier build cannot read a journal, or
  a saved book, that holds the new row. New: `portfolio::Unattributed`,
  `Snapshot::push_unattributed`, `Snapshot::with_unattributed`, `Snapshot::unattributed`,
  `Finding::Unattributed`, `portfolio_engine::ReportRow::Unattributed`, a field `unattributed` of
  `Reconciliation::Compared` and `venue_contract::Answer::Unattributed`. The policy of
  `Comparison::advance` and `Book::reconcile_with` now takes the `ExecutionId`, not the
  `Execution`. **Migration:** change a policy to `Fn(&ExecutionId) -> ForeignPolicy`; add arms for
  the new variants to exhaustive matches on `ReconciliationRow`, `ReportRow` and `Finding`; name or
  skip `unattributed` where you destructure `Reconciliation::Compared`; and do not restore a
  snapshot of the books saved by an earlier build.
- **Breaking:** `backtest`, `accounting-file`: a recording may hold `movements.csv` and
  `adoptions.csv`. A run delivers the adoptions just before it reconciles and each cash movement
  when simulated time reaches its effective time, under the source the new setting
  `RunSettings::accounting` (`AccountingSettings`: `source`, `max_rows`) names, and completes its
  start-up report from the book, so that adopted positions and moved cash agree. A movement dated
  before the start or after the last event refuses the run, and a run fails when the book does not
  take a movement or an adoption or when adoptions are left undelivered. The report counts an
  adopted instrument as booked, adds the adopted cost to a position's, and lists a currency only
  adopted in, with an opening cash of 0. `Recording` gains `accounting` (`AccountingFiles`),
  `DriverError::Cash` is replaced by `DriverError::Accounting`, which holds the new
  `AccountingFilesError`. A recording without the files writes the journal it wrote before.
  `accounting-file` gains `read_movements`, with its `ReadError`, and `read_adoptions`, which read
  a file whole for a caller that delivers it itself. **Migration:** add `accounting: None` where
  you build a `RunSettings`, set `accounting` where you build a `Recording` (its default is no
  files), and match `DriverError::Accounting` where you matched `DriverError::Cash`. A directory
  that already holds a file of either name now has it read: set `backtest.accounting`, or move
  the file away.

- **Breaking:** `contracts`, `operator-http`, `node`, `controls-engine`, `journal`: a reconcile or a
  release is carried out only while fresh and at most once while it is valid. `operator.command`
  gains a required `expires_at_ms`, the expiry its request was signed with, which `operator-http`
  copies from the request. No release carried the event without it, so it is amended in place at
  version 1, and a record without it is refused with `InvalidData`. `node::OperatorInput` gains
  `expires_at`, and its journal form gains `expires_at` (nanoseconds, as other times). **The
  journal's message version is now 3**, and the saved controls state is version 3, with the
  commands taken: an older journal is refused by its version, and an older snapshot of the
  controls partition is refused by its version. Controls refuses a reconcile or a release whose
  expiry is not after the turn's time (`expired`); a halt, a kill and a cancel are judged by their
  role alone and are carried out whenever they arrive. It remembers the id, content and expiry of
  each reconcile and release it admits until that expiry: the same id with the same content and
  expiry changes nothing (`duplicate`); with another content or another expiry it is refused
  (`conflict`) and the turn is rejected with `Code::DuplicateConflict`. "Once" holds only while the
  command is valid: after its expiry the same id signed again is a new command and is taken. A
  command is remembered when it is admitted, even if it then has no effect, so a retry is a new
  command id. `Fact::OperatorRefused` carries `refusal: OperatorRefusal` in place of `missing`:
  `MissingRole(RequiredRole)`, `Expired`, `Duplicate`, `Conflict`, `LifetimeTooLong` or
  `CapacityReached`, written `{"missing_role": "halt_cancel"}`, `"expired"`, `"duplicate"`,
  `"conflict"`, `"lifetime_too_long"` and `"capacity_reached"`; the parameter of
  `ControlsEmitter::operator_refused` changes the same way. Two new settings bound the memory:
  `controls.capacity.commands` (default 64, at least 1: zero is refused at configuration) is how
  many ids it holds, and `controls.command_lifetime_ms` (default one hour) is the longest a
  reconcile or a release may be valid; one whose expiry lies further ahead of the turn's time is
  refused as `lifetime_too_long`, rejected with `InvalidInput` and not remembered; a lifetime of
  zero is refused at configuration (`InvalidSettings::ZeroCommandLifetime`). When the memory
  is full a reconcile or a release is refused as `capacity_reached` and no other command is.
  `controls_engine::Config::with_command_capacity` (taking a `NonZeroUsize`),
  `Config::with_command_lifetime`, `DEFAULT_COMMAND_CAPACITY`, `DEFAULT_COMMAND_LIFETIME`,
  `ControlsState::admit_command`, `ControlsState::set_command_verdict`,
  `ControlsState::command_carried` (which the node's execution reads, for the turn that set it),
  `CommandContent`, `CommandAdmission`, `ReasonNumber` and `TakenCommand` are new, and
  `ControlsSnapshot` has a `commands` field. **Migration:** add arms for
  `InvalidSettings::ZeroCommands` and `ZeroCommandLifetime` to exhaustive matches; give each
  `OperatorInput` and `OperatorCommanded` an expiry, match `refusal` where you matched `missing`,
  give each reconcile or release of a run its own command id and an expiry within the lifetime,
  start new journals for the nodes you upgrade, and set `controls.capacity.commands` and
  `controls.command_lifetime_ms` if their defaults are not what you want.
- **Breaking:** `connector-client`, `example-strategies`: a bar stream can fetch the daily bars it
  lacks. The setting `data_client.streams[].history` (0 by default, at most 100; the new
  `MAX_HISTORY`) is how many expected bars before its next one the client asks for in one range
  request, when it starts and again before the next expected bar after a bar could not be delivered.
  All but the newest enter as observations, the newest as a recovery of the next generation, which
  clears the stream's lasting defects; a missing date or a bar a live bar would not pass sends
  nothing. The moving-average crossover takes every admitted bar into its window and decides only on
  a current one; a repaired bar and the live bar after it are both admitted current. The crossover's
  `VERSION` is now 2, as it decides differently: a registration names `"version": 2`. A date the
  connector never answers holds back the stream's bars for up to `history` expected bars; the
  README says what an operator does. `DataStreamSettings` has a new field `history`
  and `StartError` a new variant `HistoryTooLong`, and `StartError` is not `non_exhaustive`.
  **Migration:** set `history: 0` where `DataStreamSettings` is built, add an arm for
  `HistoryTooLong` to an exhaustive `match` on `StartError`, and change a crossover registration's
  `version` to 2.
- **Breaking:** `movements-file` is now `accounting-file`, the source of accounting inputs read
  from files, and gains two sources beside `MovementsSource`, which is unchanged in behaviour.
  `AdoptionsSource` reads the lots an account already holds from a CSV file (`evidence`,
  `instrument`, `quantity`, `cost`, `owner`; one row for each lot) once, when it starts, whole or
  not at all, and sends them as adoptions of at most seven lots named `<evidence>#<part>`; its
  `start` takes the settings, the `portfolio` settings and the node's `InstrumentSet`, and refuses
  the file with the line at fault when the book of the settings would not take it whole (a lot the
  book refuses, an instrument over `lots_per_position` in all its holdings, holdings of one
  instrument that differ in sign or owner, more instruments than `limits.positions`), on an
  unknown instrument or on a book that does not bind the tag for `adoption`. `Settings::fresh_book`
  in `portfolio-engine` is new: a book as the engine starts it. `ClassificationsSource` reads
  decisions about foreign executions (`execution`, `class`, `evidence`) at every poll as
  `MovementsSource` reads its file, and refuses a book that does not bind the tag for
  `foreign_evidence`. Adds the `adoptions` and `classifications` settings: the crate's schema is now
  at `rust/crates/accounting-file/config-schema.json` (it was `movements-file`'s) and its root has
  three sections, `movements`, `adoptions` and `classifications`. `MovementsFault` is
  now `Fault<MovementsFaultKind>`, an alias, so code that names it is unchanged.
  **Migration:** depend on `accounting-file` and import `accounting_file::` in place of
  `movements_file::`; the `movements` settings and the type names are unchanged.
- **Breaking:** `contracts`, `connector-client`: a connector's commission reaches the book.
  `order.fee` (version 1; `OrderFee`) names the venue and account, the execution, the charge's own
  id, the exact amount as decimal text (zero or more), the currency's code, when it was charged and
  the id of the broker's record. Unlike the other order events it refuses unknown fields, so a
  field added to it is a new version. `order_event_input` turns it into `Input::Accounting` with
  the fee and parks as `Undecodable` a fee whose currency is neither one an instrument settles in
  nor one of the program's cash currencies, or whose amount is negative, not decimal text or too
  long for a decimal. `contracts::Event` has a new variant `OrderFee` and `contracts` re-exports
  `FeeId` and `EvidenceId`. The book refuses a fee dated after the time of its turn as not
  effective, and treats the same fee id under another time or evidence id as a conflict, so a
  connector publishes a fee again field for field as before, with a time not ahead of the node's
  clock. The query client still drops a commission in an execution answer. **Migration:**
  `order_event_input` takes a new last parameter, `cash_currencies: &[Currency]`, the currencies of
  the program's book: pass the currencies of its opening cash (`&[]` for none beyond those the
  instruments settle in). Add an arm for `Event::OrderFee` to every exhaustive `match` on
  `contracts::Event`. Bind the connector's source to the book for fees, as for other accounting,
  and have the connector publish `order.fee` for every commission report.
- **Breaking:** `node-runtime`, `node`: `ShadowOrders`, an orders port that sends nothing, for
  running a node on live data with no order able to leave it. It answers each placement with the new
  `Transport::Withheld`, which only it can make; the runner returns that as a `DeliveryCheck` with
  the new code `shadow_withheld`, so the order is closed as never sent, its reservation is released
  and no hold is raised. The journal records each command and that it was withheld. The proof,
  `Withheld`, is made only by the crate and is for one record: under another it is an unknown
  outcome. **Migration:** an exhaustive `match` on `Transport` (such as a test double of an orders
  port, or `connector_client::contract`'s harness) and on `Code` needs an arm for the new
  variant; an earlier version cannot read a journal that holds the new code `shadow_withheld`, so
  do not run one over a journal a shadow run wrote.
- **Breaking:** `sim-venue`, `backtest`: one simulated venue trades several instruments, each with
  its own resting orders, last quote, grids and participation. `Config::with_markets` and `Market`
  are new and `Config::new` is unchanged; `InvalidConfig` gains `NoInstruments` and
  `DuplicateInstrument`, and `SimError` gains `UnknownInstrument`. In `backtest`, the run
  setting `instrument` is now `instruments`, a list of distinct instruments; `book.csv` has a row
  for each open position of a currency, and `summary.json` lists each open position of a
  currency in which more than one instrument was booked or more than one position is open (the
  new, optional `positions`), where the report refused several (`ReportError::Positions` is
  removed). `filled_quantity` adds units of different instruments. A run of one instrument
  writes the same journal, files and summary as before. **Migration:** write
  `instruments = ["ACME"]` where the settings had `instrument = "ACME"`; add arms for
  `InvalidConfig::NoInstruments` and `DuplicateInstrument` and for `SimError::UnknownInstrument` to
  exhaustive matches, and remove an arm for `ReportError::Positions`.
- **Breaking:** `risk-engine`, `node`: an accepted adoption that names an owner counts as that
  strategy's own position of the instrument (`RiskState::adopt`, which adds the quantity the
  adoption added), so the strategy can reduce it under its rules and under reduce-only, and its caps
  and breach evaluation see it. An adoption without an owner stays unattributed.
  `portfolio_engine::AdoptionChange` has a new field `added`, the signed quantity the adoption
  added. **Migration:** construct `AdoptionChange` with `added`; saved risk state is unchanged in
  form.
- **Breaking:** `contracts`, `orders`, `connector-client`: a connector's order events say what
  they are about. `order.acknowledged`, `order.rejected`, `order.cancelled`, `order.modified` and
  `order.filled` move to version 2: each carries `venue` and `account`, and `order.filled` also
  `instrument`, `side` and `currency` (the code of the currency the execution settled in).
  Version 1 is refused with `UnsupportedVersion`. `connector-client` ships the translation,
  `order_event_input`, from such an event to the node's fact or the reason the delivery is
  parked; it takes the scopes its connector may name and refuses an event of another scope. In
  `orders`, `Fill::to_event` becomes `Execution::to_event`, `OrderEvent::to_event` takes the
  `Scope`, and `Fill::from_event` and `OrderEvent::from_event` take no instrument: a fill's and a
  modification's amounts are read as the venue states them, checked only to be representable.
  **Migration:** upgrade the connectors that publish these events and the programs that read them
  together, with no version 1 event still waiting; replace a hand-written translation of them
  with `order_event_input`. In calls of `orders`, make an `Execution` and call its `to_event` where
  you called `Fill::to_event`, pass `OrderEvent::to_event` the `Scope`, and drop the
  `InstrumentSpec` argument of `Fill::from_event` and `OrderEvent::from_event`.
- `benches`: the instruction ceilings are re-measured on the hosted runner (Valgrind 3.22.0,
  image 20261129.29.1) and set at the count plus 5%. The applied turn counts 27,293 (ceiling
  28,658), against 27,223 on main before the recent changes and 27,257 with adoption; the 36
  instructions this change adds come from the larger `order.*` event types the turn code is built
  with, which carry `venue`, `account` and, for a fill, `instrument`, `side` and `currency`: they
  are the content of the version 2 events and cannot be dropped. The failed turn (43,071), the state
  copy (16,526) and the colliding ledger (127,261) are re-measured the same way; the other three
  workloads are unchanged.
- `operator-http`: new crate, the operator port over HTTP. `Endpoint` takes `POST /commands`: a
  signed request carrying a halt, kill, cancel, reconcile or release-hold command becomes an
  `operator.command` envelope on the facts broker, and `operator_input` turns it into the node's
  operator input behind `facts-nats`. The principal's tag is the credential's. Adds the
  `operator.*` settings (README configuration reference). **Migration:** none; give the endpoint
  its own broker account, as the right to publish on its subject is the right to halt, cancel and
  release holds.
- **Breaking:** `signed-http`, `approval-http`: new crate `signed-http`, what `approval-http` and
  `operator-http` share: the signature, age and nonce rules, the loopback-only server, and the
  publish to the broker. `approval-http` keeps its behaviour, settings and tests; `BrokerSettings`,
  `ScopeName`, `ScopeSettings`, `Publish`, `PublishError` and `Refused` are now defined there and
  re-exported by it. Two changes for `approval-http`: the 4096 remembered nonces are a bound for
  each credential, not for all of them (one credential at its limit is answered `busy` and no longer
  holds another back), and start-up refuses a public key of small order (the all-zero key among
  them) and one key under two credentials (`BadKey`, `BadPrincipals`). **Migration:** give each
  credential its own real key.
- **Breaking:** `contracts`: new event `operator.command` (`OperatorCommanded`, `OperatorCommand`,
  `OperatorScope`, `AccountScope`, `HoldSource`, `HoldReason`). **Migration:** a reader that
  matches `Event` exhaustively adds the variant. The event is read strictly: an unknown field,
  at any depth, refuses it, so a field added to it is a new version. A reconcile names its account
  in a `scope`, as the node's journal writes it. A command signed again is another delivery; the
  node carries a reconcile or a release out at most once while it is valid (see the entry on
  operator commands above, and the README of `operator-http`).
- **Breaking:** `connector-wire`, `connector-client`, `ibkr-mapping`: the connector's account answer
  carries the cash of each currency. `/v1/account` gains `ledger` (each account's base
  currency and, for each currency, the cash balance and the exchange rate to the base currency)
  and `ledger_unavailable`; both may be absent on reading. A report's cash rows now come from the
  ledger, one for each currency, and no longer from `TotalCashValue`, which is the total in the
  base currency. `QueryClient::start` takes the cash currencies of the program's book, and
  `QueryFaultKind` gains `UnknownCashCurrency`, which carries a `CashCode`. A ledger balance is
  passed on exactly as the broker states it, even finer than its currency's unit. `AccountLedger`
  and `CurrencyLedger` are new in `connector-wire`; `ibkr-mapping` gains `ledger::ledgers`.
  **Migration:** serve the account's `ledger` from your connector's `/v1/account`, or cash is not
  complete in a report; upgrade the programs that read the answer before the connector sends the
  new fields, as an earlier version refuses them. Pass `QueryClient::start` the currencies of your
  book's cash, add an arm for `UnknownCashCurrency` to exhaustive matches on `QueryFaultKind`, and
  add `ledger` and `ledger_unavailable` where you build an `AccountSummary`.

- **Breaking:** `portfolio`, `portfolio-engine`, `node`, `controls-engine`, `strategy-engine`:
  adoption of existing positions. A new stream can start with the positions an account already
  holds, without the account being flat first. An adoption is an accounting input, recorded in the
  journal like a fee: one instrument, up to seven lots (signed quantity and unit cost, oldest
  first), an evidence id and optionally the owning strategy. It changes the position and its lots
  only, is accepted only from a source bound for the new kind `adoption`, and only in the opening
  of the stream, while its start-up hold has never been released. An instrument held in more lots
  is adopted by several adoptions, each appending its lots after those already adopted; a book
  refuses an adoption for an instrument whose position was not made by adoptions alone. A wrong
  adoption is not corrected in its stream: a new stream is needed. The start-up hold is still
  released only when the books agree with the venue's report. The Portfolio part of the
  architecture document describes it, and its paragraph on changing configuration no longer asks
  for a flat account. The cash identity of a book has a term for the cost basis adopted, since an
  adoption adds cost basis without cash.
  **Migration:** `portfolio::Book::adopt`, `Adoption`, `AdoptedLot`, `AdoptionRecord` and
  `Book::adoptions` are new; `RestoredAccounting` has a fifth type parameter and an `adoptions`
  field; `ApplyError` has `InvalidAdoption` and `PositionHeld`.
  `portfolio_engine::accounting` takes an `AdoptionTerms` (pass `AdoptionTerms::default()` to
  refuse adoptions); `AccountingInput` has an `Adoption` variant (at most `MAX_ADOPTED_LOTS`, 7,
  lots, so that it keeps its fixed size), and `AccountingKind` and `AccountingRefusal` have new
  ones; `Output` has an `adopted` method; `restore_book` takes the adoptions. `node` has
  `Fact::Adoption`, `BreachCause::Adoption`, `Tag::AdoptionFact` and the codes
  `adoption_outside_opening` and `adoption_position_held`; a full book fails an adoption's turn
  with `capacity_reached`, while the other accounting inputs still fail with `invariant_violation`.
  The saved form of the portfolio partition has a required `adoptions` list per book, and the
  controls partition's is version 2 with a required `startup_released` (a state with neither that
  nor the start-up hold is refused), so earlier saved forms are refused.
  `controls_engine::ControlsState::startup_released` and
  `strategy_engine::StrategyState::registered` are new.
- **Breaking:** `portfolio`: `Position::filled` says a fill has been booked on a position, and
  `Book::adopt` refuses `PositionHeld` by it. **Migration:** `RestoredPosition` has a `filled`
  field; the node's saved form of a book carries it, so older saved books are refused.
- `movements-file`: new crate. `MovementsSource` is an `Arrivals` source of cash movements
  (deposits, withdrawals, interest, dividends and charges) read from a CSV file for one book, each
  row with the id of the record that shows it. `start` takes the settings, the `portfolio`
  settings and the runner's clock. Rows are sent once per run in the file's order, once they are
  effective; a row that cannot be a movement is left out and reported with its line, an amount is
  passed on exactly and normalized, and the book's own rules answer a repeat or a conflict. Adds
  the `movements.*` settings (README configuration reference). **Migration:** none.
- Docs: the Architecture page opens with an overview diagram and a map of its sections. Six more
  diagrams show the turn and its commit, the trading state and its holds, the order lifecycle, an
  order's path through risk, controls' clearance and final barrier, and the dispatch guard, the
  backtest, and the venue link.
- Docs site: its check also refuses a flow drawn as a chain of arrows on one line of a text block.
- Docs: in titles and prose the project is written Portfolio Core; the repository and its address
  keep `portfolio-core`.

## [0.2.0]

The second release, and the first with the trading node. All crates are in `rust/crates`; the
[list of crates](docs/guides/crates.md) says what each does.

- **Base types:** `money`, `instruments`, `clock`, `ids`, `market-data`, `contracts`, `orders`,
  `portfolio`, `venue-access`.
- **Node:** `node`, `node-runtime`, `journal`, `cache`, `bus`, `timers`.
- **Engines:** `data-engine`, `strategy-engine`, `risk-engine`, `controls-engine`,
  `execution-engine`, `portfolio-engine`.
- **Proof:** `sim-venue`, `venue-contract`, `backtest`, `example-strategies`.
- **Adapters, storage and sessions:** `journal-postgres`, `projections-postgres`, `outbox`,
  `inbox`, `session`, `session-uds`, `connector-wire`, `connector-client`, `ibkr-mapping`,
  `facts-nats`, `closes-file`, `approval-http`, `notify-http`.

These are libraries: no shipped program trades against a venue.
[Not built yet](docs/architecture.md#not-built-yet) lists what is missing.

**Reading the migration notes.** v0.1.0 held only `money`, `session` and `session-uds`. Coming
from it, read [prices and quantities](#price-and-quantity-migration-from-v010),
[instrument rules](#instrument-rules-migration) and the `clock` entry, which changes
`session::Timestamp`. The other notes marked **Migration** are for programs built from a commit
of `main` between the two releases; where an entry says "unreleased" or "never released", it
means not in v0.1.0. Entries run newest first, so apply them from the bottom up.

**Id capacities.** Ids are text with a fixed capacity
([where each number comes from](docs/architecture.md#ids)). An id that does not fit is refused,
never truncated.

| Ids | Capacity (bytes) | What the capacity rests on |
|---|---|---|
| account (`AccountId`), instrument (`InstrumentId`) | 32 | confirmed by observation of what a venue sends |
| venue order and permanent order (`VenueOrderId`) | 64 | the venue's documentation, until an adapter has placed orders |
| execution (`ExecutionId`) | 64 | the venue's documentation, until an adapter has placed orders; where a venue documents no maximum (IBKR documents none), on the margin the capacity leaves |
| client order (`ClientOrderId`) | 36 | the venue's documentation, until an adapter has placed orders; a venue may take less, and nothing checks that |

- Docs: the architecture document's adapter, data port and venue link sections describe what is on
  main, and the page as a whole now does. Limits a user should know: no shipped program composes
  the adapters into a node, the only shipped market data is daily bars, no fee comes from a
  connector, the PostgreSQL adapters are built without TLS, the notifier honours proxy variables,
  nothing delivers notices or schedules the full audit chain check by itself, a command the client
  reports as not sent is taken as unknown, and the connector links take a bearer token only. The
  slice table is replaced by a table of where each adapter lives and which test holds it.
- Docs: the architecture document's proof and base types sections describe what is on main, with
  the limits a user should know: a backtest delays what the venue reports but not order entry, it
  does not hold orders to their session, closing-auction fills ignore the bar's volume, events of
  equal time go by file and row rather than source tag, a fault script is given in code only, no
  node checks a venue's client order id limit, and a venue's rejection text is not recorded. The
  slice table is replaced by a table of where each part lives and which test holds it.
- Docs: the architecture document's execution, portfolio and turn-order sections describe what
  is on main, with the limits a user should know: an unseen command is not sent again, a command
  reported as not sent is taken as unknown, reconciliation starts only when an operator asks and
  has no timeout, the dispatch guard and the final barrier run no risk check again, a strategy is
  told of no fill, a source bound for confirmations is trusted, and a failed accounting turn is
  reported as `invariant_violation`. Their slices are replaced by a table of where each part
  lives and which test holds it.
- Docs: the architecture document's data, strategy, risk and controls sections describe what is
  on main, with the limits a user should know: nothing of controls runs before a strategy but the
  strategy's own view of node and strategy holds, a strategy chooses unique client order ids and
  cannot modify an order, an operator's release names a hold's source, scope and reason rather
  than its id, no recovery evidence is checked for a finding's hold, test evidence is declared
  and not verified, and control evidence names no order. Their slices are replaced by a table of
  where each part lives and which test holds it.
- `connector-client`, `sim-venue`, `node-runtime`: questions to the venue are bounded and their
  failures kept. At most `orders_client.query_limit` (8 unless set) are outstanding; the others
  wait, in order, instead of each starting a task. `waiting()` says how many, and
  `QueryClient::load` also how often questions began to wait because every place was taken, and
  how many faults did not fit in the fault channel, which were dropped without a trace before.
  The program that composes the node turns this into a notice. A task that panics or is cancelled
  now gives the new fault `QueryFaultKind::Failed` instead of nothing. `venue-contract` checks the
  bound.
  **Migration:** implement `VenueQueries::waiting` in your own query port (`QueryAdmission` keeps
  the queue). Set `query_limit` if you build `OrdersClientSettings` in code. Handle
  `QueryFaultKind::Failed` where you match on the kinds. A `VenueHarness` that should be checked
  beyond its bound implements `query_limit` and `ask_together`.
- `adapter-acceptance`: the production chain and its guard are tested with the shipped orders
  client against the fake connector. No library change, nothing to migrate.
- Docs: the architecture document's Node section describes what is on main instead of the plan,
  limits included: no input retries a turn that was not applied, orders cannot be modified,
  shutdown sends no order command, a stuck publication places no hold, and no snapshot is taken
  unless you ask or a shutdown drains in time. It lists why a runner stops and what to do, and
  the node's slice table now says where each part lives and which test holds it.
- Docs: the architecture document's overview, order of work and crate sketch describe what is on
  main, with its limits (no state migration between manifests, no shipped operator adapter) and a
  "Not built yet" list. The `node` and `node-runtime` READMEs are corrected on releasing the fault
  hold and on `Stop`.
- `ibkr-mapping`: a pacing limit with a `max` of zero used to admit every request and keep a
  history that grew without end; a `per` of zero held nothing back either. `Pacer::new` now
  refuses both with `pacing::InvalidLimit`, which names the limit. `Limit` is now comparable. An
  empty list of limits still sets no limit on the number of requests, as `Pacer` now documents.
  **Migration:** `Pacer::new` returns a `Result`; handle the error where you build a pacer from
  your own limits. `Pacer::historical` and `Pacer::contract_details` are unchanged.
- `node`, `data-engine`: the data engine's hold for a stale quote or trade is now released by
  condition, by the next eligible observation or by the session closing, and the release is
  journalled in the turn that caused it. The register's reference data control owns that hold, so
  it never merges with risk's halt of an instrument it cannot value, which an operator still
  releases. Every other data hold, a missed bar's included, is an operator's as before.
  `DataState::stale_cleared` is new.
  **Migration:** the stale data hold's published reason is a finding of the reference data
  control, no longer of the holds control. An operator's `ReleaseHold` of it is refused: it ends
  by itself. A journal holding such a hold does not replay to the same outputs.
- `node`, `controls-engine`: a failed timer turn no longer leaves the node halted for the life of
  its journal. A reconciliation asked for after the failure that agrees arms the suspended timers
  again from the current time, each published as the new `Fact::TimerRearmed`, and the fault hold
  can then be released. A rearmed timer fires once, not once for each deadline it missed.
  `data_engine::timer_rearmed`, `StrategyState::timer_rearmed` and `ControlsState::timer_rearmed`
  tell each owner the new deadline.
  **Migration:** add arms for `Fact::TimerRearmed` and `TimerRequest::Rearm` where you match
  them. A composition of your own subscribes timer owners to `Tag::TimerRearmedFact`, and calls
  `ControlsEmitter::rearm_suspended_timers` on its own evidence of reconciliation. A journal in
  which a reconciliation followed a failed timer turn does not replay to the same outputs.
- `risk-engine`, `node`: a refusal by risk says which limit refused the order. `RuleRefusal` has
  the new fields `scope` and `measurement` (measured value, cap and unit), and the node publishes
  it as the new `Fact::RiskRefused`, beside `risk_refused` or the failed recheck of an approved
  order.
  **Migration:** set the two fields where you build a `RuleRefusal`. Add arms for
  `Fact::RiskRefused` and for `Unit::Price` and `Unit::Count`, and subscribe to
  `Tag::RiskRefusedFact` to hear of it. `Denial` is large enough for clippy's
  `result_large_err`.
- `risk-engine`, `node`: an order needs a node rule or a rule of its account that covers its
  instrument. A strategy or instrument rule alone now refuses it as `instrument_not_allowed`, and
  `Production::try_new` refuses such a registration as `ProductionError::NoBaselinePolicy`.
  **Migration:** add a node or account rule for every account and instrument a registration may
  trade. `Policies::has_baseline` says whether one exists.
- `controls-engine`, `node`: the chain enforces the policies the controls configuration was
  checked against, which it now keeps (`controls_engine::Config::policies`).
  **Migration:** remove the `policies` argument of `Production::try_new`.
- `node`: risk's failures are no longer all `capacity_reached`: an amount that does not fit is
  `arithmetic_overflow` and a state that contradicts the node is the new `Code::RiskState`
  (`risk_state`). A recheck of an approved order that risk cannot judge rolls the turn back
  instead of withdrawing the request.
  **Migration:** add a `RiskState` arm where you match `Code`. A journal holding a risk refusal
  does not replay to the same outputs.
- `controls-engine`, `node`: every operator command is refused unless its principal holds the
  role for it in the command's scope. Before, a cancel and a reconciliation ran for any
  principal. A refusal is journalled as the new `Fact::OperatorRefused`, with the principal, the
  command and the missing `RequiredRole`, and the audit log records it. `Role::AttestAccounting`
  is removed: nothing checked it.
  **Migration:** give `halt_cancel` to whoever cancels orders, and `release_hold` or
  `halt_cancel` to whoever asks for reconciliations. Remove `attest_accounting` from
  `controls.principals`; settings that still name it are refused. Add an `OperatorRefused` arm
  where you match `Fact`, and subscribe to `Tag::OperatorRefusedFact` to hear of it. A journal
  holding a cancel or reconciliation without these roles does not replay to the same outputs.
- `connector-client`, `facts-nats`, `closes-file`, `node-runtime`: a producer task that ends no
  longer leaves a healthy reading standing. The liveness client reports the session down once. A
  data stream or closes file task that ends, a stream that has asked for every expected bar
  included, is reported as a fault of the new kind `TaskEnded`. A NATS reader that ends is
  reported as one loss, and from then on the node places no order until it has been started again;
  cancels are still sent. Nothing is restarted by itself.
  **Migration:** `DataFault::close` is now an `Option`; it is `None` for `TaskEnded`. Add a
  `TaskEnded` arm where you match `DataFaultKind` or `ClosesFaultKind`. Implement
  `Broker::has_ended` and `Inbound::source_ended` (`false` if yours cannot stop for good).
- The guides "How it works" and "The crates" describe what is on `main`: the engine chain as
  built, every crate by group, and what is still missing. **Migration:** none; documentation only.
- `connector-client`: a report now reads the connector's positions and account routes, so the
  books can agree with a funded or invested account, and an empty book no longer agrees with an
  account that holds positions.
- `node`: the end of a report states completeness separately for orders, executions, positions
  and cash (`Completeness`), and the books do not agree unless executions, positions and cash are
  all complete. `VenueFact::ReconciliationEnd::complete` and `account_end` take a `Completeness`.
  `orders_client.contracts`, `QueryConnectError::BadContracts`, `InstrumentSet::iter` and
  `venue_contract::Answer::Holding` are new. The simulated venue reports no positions and no cash
  and says so. The journal's `message_version` is 2.
  **Migration:** a journal written by an earlier version is refused, so start a new one. List the
  instrument of each contract the account may hold in `orders_client.contracts`. A connector's
  execution interface must serve `/v1/positions` and `/v1/account`. Make
  `execution.capacity.report_rows` and `portfolio.capacity.report_rows` hold the position and
  cash rows too. A venue adapter of your own sets each flag only for what it read, and
  `OrdersClientSettings` built in code needs `contracts`.
- `node`, `controls-engine`, `execution-engine`: the start-up hold and the fault hold are
  released only when execution's own order report of every account ended complete and agreeing,
  on the same report the books last agreed with, and the fault hold also only on a report asked
  for after the failed turn
  ([the rule](rust/crates/node/README.md#the-production-chain)). Before, a release looked at the
  books and ignored a report that was still being compared or had dropped rows.
  `ReleaseError::OrderReportNotAgreed`, `DecisionCode::ReleaseOrderReportNotAgreed`
  (`release_order_report_not_agreed`), an `OrderReport` value of `StartupPrerequisite` and
  `FaultPrerequisite`, `ExecutionState::report_agreement` and `ReportAgreement` are new, and
  `portfolio_engine::Agreement` has a new field, `request_id`.
  **Migration:** a venue adapter must list every open order in its report, or the report differs
  and the holds stay. Ask for one account's report at a time and wait for its result. Make
  `execution.capacity.report_rows` hold a whole report. Handle the new variants in exhaustive
  matches, set `Agreement::request_id` where you build one, and record the new prerequisite if
  you drive `ControlsState` yourself. Controls, execution and portfolio state saved by an earlier
  version is refused, so start a new journal.
- The README is short: its long sections are now guides under [`docs/guides/`](docs/guides/),
  with new ones that list the [extension points](docs/guides/extending.md) and the
  [crates](docs/guides/crates.md). Quick start and Configuration are unchanged. On the
  documentation site, existing pages keep their addresses. **Migration:** none; documentation only.
- `node`, `controls-engine`: a lost venue session or an ingress gap now halts the node until it
  is reconciled and an operator releases the hold
  ([the rule](rust/crates/node/README.md#the-production-chain)). Before, an active node went on
  placing orders. The holds are `Reason::SessionLost` and `Reason::IngressGap`; cancels are not
  blocked. `portfolio-engine` adds `PortfolioState::reconciliation_started_since`, and
  `Agreement` and `ControlsSnapshot` gain `requested_at` and `session_restored`.
  **Migration:** a node now halts on a lost session or an ingress gap: after either, wait for
  the session to be up, send `OperatorCommand::Reconcile` for every account and release the hold
  with `OperatorCommand::ReleaseHold`. A session that is not up when the node starts halts it
  too. Handle the new variants in exhaustive matches on `Reason`, `DecisionCode` and
  `ReleaseError`. Controls and portfolio state saved by an earlier version is refused, so start
  a new journal.
- Each setting's type, default, bounds and meaning is written only in its crate's
  `config-schema.json`, and the documentation site's settings pages show them from there. The
  README's tables of options are gone; an example of every setting is in
  [`docs/guides/example-manifest.json`](docs/guides/example-manifest.json), which CI validates
  against the schemas together with the settings examples in the documents. The option tables of
  `docs/architecture.md` are replaced by links to the schemas. **Migration:** none;
  documentation and checks only.
- Every setting in the `config-schema.json` files has a description with its meaning, unit and
  effect, and the configuration reference check fails for a setting without one.
  **Migration:** none; types, defaults and bounds are unchanged.
- `backtest`: replay acceptance tests over the simulated venue's scripted faults, each run
  restarted from genesis and from a snapshot at every turn end
  ([how](rust/crates/backtest/README.md#the-self-check)). The README starts with a quick start
  that backtests an example from a fresh clone; a test runs its commands as written.
  **Migration:** none; no code outside tests
  changes.
- `example-strategies`: the second example strategy, `MidpointMeanReversion`, a mean reversion
  on the quote midpoint, with a configuration example whose orders fill in parts and its expected
  report ([how](rust/crates/example-strategies/README.md#the-quote-strategy-mean-reversion-on-the-midpoint)).
  `example-backtest` runs both. **Migration:** none.
- `example-strategies`: a new crate with the first example strategy, a moving-average crossover
  on bars, a configuration example with its expected report, and the tool `example-backtest`,
  which runs a recording, checks the journal with `--verify` and reports on it
  ([how](rust/crates/example-strategies/README.md)). **Migration:** none.
- `backtest`: the report. `report` reads a run's journal and writes `orders.csv`, `fills.csv`,
  `book.csv` and `summary.json`, with its schema ([how](rust/crates/backtest/README.md#the-report)).
  It reads the journal alone and runs nothing again: no setup, settings or strategy is passed in.
  It is a library call with no setting. **Migration:** none.
- `data-engine`: `reference_price` is the eligibility rule of `DataState::reference`, for a reader
  of recorded quality. `portfolio-engine`: `CashSettings::balance` reads a configured balance.
  **Migration:** none.
- `execution-engine`: closed orders are reclaimed, so `execution.capacity.orders` no longer
  bounds every order ever placed. A new order that finds the partition full lets go of each
  closed order with no unknown command and no due cancel that has been quiet for longer than
  the new optional setting `execution.closed_order_retention`, which defaults to and is at least
  `execution.ledger.retention`
  ([the rule](docs/architecture.md#reclaiming-closed-orders)). After that its late reports and
  fills are refused as unknown and its fees can no longer be confirmed. Client order ids must
  not be used again. `orders` adds `ExecutionLedger::advance`. **Migration:** `await_approval`,
  `approval_ended`, `venue_event`, `command_refused` and `absent` take the turn's `now` before
  `out`, and `report_row` takes it last. Code that builds `Settings` adds `closed_order_retention`, and code that builds
  `SavedOrder` adds `touched_at`. Handle `SettingsError::ClosedOrderRetention`. An execution
  snapshot made before reads as before, and the orders in it are never reclaimed.
- `backtest`: a run's dispatch is guarded as in live, by `Production::dispatch_guard`
  ([how](rust/crates/backtest/README.md#a-run)). A command the guard holds is closed as never
  sent; before, the driver sent it. **Migration:** a run in which nothing is held writes the same
  journal; the outputs of one in which a command is held may change, so renew what you expect of
  it.
- `node-runtime`: engine replay acceptance tests. Traces of the production chain with data gaps,
  a weekend, a closing auction, diverging sources, waiting fees, an unmarked instrument,
  approvals and a send of unknown outcome are restarted from a snapshot and from genesis and
  must go on alike, with no allocation in any turn. **Migration:** none; no code outside tests
  changes.
- `backtest`: the self-check. `Finished::verify` replays the journal a run wrote from genesis
  and from a snapshot and requires the recorded outputs and the run's final state, which
  `Finished::state` now holds ([how](rust/crates/backtest/README.md#the-self-check)).
  **Migration:** code that builds `Finished` or matches `DriverError` exhaustively handles the
  new field and variant, and the runner's `limits` must hold a snapshot of the node.
- `node`: the production chain has its dispatch guard, `Production::dispatch_guard`
  ([what it checks](rust/crates/node/README.md#dispatch-guard)). A command it holds is closed as
  never sent, which releases its reservation. `Code::StaleClearance` is new.
  `execution_engine::Clearance` gains `book_revision`, kept by
  `ExecutionState::record_book_revision`, and `controls-engine` adds
  `ControlsState::approval_lapsed`. A held command is also reported as a `Fact::Rejected` with its
  ids and the guard's code. On `LifecycleInput::DeliveryFailed` the chain now records the
  command's outcome as unknown and asks the venue about it (`ExecutionState::undelivered`); a
  "not found" answer from a venue declared `absence_is_final` settles an unknown command
  (`ExecutionState::absent`): a place closes as `NeverSent`, a cancel counts as refused.
  **Migration:** `LifecycleInput::DeliveryCheck` and `DeliveryFailed` also carry the command's
  `command_id` and `client_order_id`, and `DeliveryCheck` the guard's `code`, so a journal that
  holds the earlier forms cannot be read. `Runner::request` now refuses `DeliveryCheck` with
  `RequestError::RunnersOwn`: only the dispatcher makes it. Build `Clearance` with
  `book_revision`, and add `StaleClearance` to exhaustive matches on `Code`. An execution snapshot
  made before reads as before.
- `backtest`: the driver. `run` feeds a recording through a node of the production chain and the
  simulated venue over a simulated clock and writes the node's journal, whose manifest records
  what the node was built from, so a replay under other settings is refused
  ([how](rust/crates/backtest/README.md#a-run)). `sim-venue` adds `SimVenue::next_due`,
  `SimOrders::next_due` and `SimOrders::answers`; `node-runtime` adds `Runner::into_journal`.
  **Migration:** none.
- `node`: the production chain is durable: `RiskState` and `ControlsState` are `Persist`
  (`RiskSnapshot`, `ControlsStateSnapshot`, both version 1) and `ProductionChain` is `Durable`, so
  the commit runner drives it and `restore` rebuilds it from a snapshot or the journal. A
  restored controls state keeps accepting the emitters of its own configuration; their identity is
  not saved. `controls-engine` adds `ControlsState::load`, `save_into`, `empty_snapshot`,
  `HoldId::new`, `HoldId::get` and `HoldKey::new`, and refuses two approval requests with one
  number. `risk-engine` adds `RiskState::restore`, `Reservation::saved`, the capacity and window
  accessors and their saved types. **Migration:** none for stored data: there was no journal or
  snapshot of this chain to read. A program that rebuilt it by replaying its own inputs can now
  run it with the commit runner and a journal that starts empty.
- CI also runs the `facts-nats` tests that need NATS with JetStream. **Migration:** none.
- `node`: the production chain: `ProductionChain` and `Production` compose the six engines into
  one node ([how](rust/crates/node/README.md#the-production-chain)), with `Engines::disposition`
  for deferred order facts, `Engines::continuation` and `Node::continuation` for waiting work,
  `Fact::Unplaced` and `Tag::UnplacedFact` to release the reservation of an order that was not
  recorded, and `Code::RiskRefused`. **Migration:** exhaustive matches on `Fact`, `Tag` and `Code`
  need the new variants. An earlier version cannot read a journal that holds them.
- `node`: `OperatorCommand::ReleaseHold` has a `reason`, and the production chain releases the
  one hold that source, scope and reason name. **Migration:** give the `reason` of the hold's
  `Fact::Hold`. A journal holding a release without it cannot be read.
- `node-runtime`: the runner admits `SweepContinue` and `ReportContinue` by itself while the
  engines report such work. After such a turn that was not applied, it admits none until another
  turn has been applied.
- `controls-engine`: the start-up hold is not released while the audit log's hold is in force
  (`ReleaseError::AuditLogUnhealthy`, `release_startup_audit_log`), and
  `ControlsState::asks_for_activation` says whether any scope needs an activation.
  **Migration:** exhaustive matches on `ReleaseError` and `DecisionCode` need the new variants.
- `controls-engine`: each bundle of emitters carries its partition's identity
  (`Config::issue_emitters`), and a state of an issued configuration refuses another bundle's
  (`PlaceError::ForeignEmitter`); `ControlsState::apply_startup_hold` places the start-up hold
  again. **Migration:** after `ControlsState::restore`, use the emitters it returns: older ones are
  refused. Exhaustive matches on `PlaceError` need the new variant.
- `strategy-engine`: `AttributedPosition` has no `account`: risk attributes positions per strategy
  and instrument. **Migration:** drop the field where you build one.
- `adapter-acceptance`: an end-to-end test of a node over its adapters, with a fake connector,
  NATS and PostgreSQL ([run it](rust/tests/adapters.rs)). No library change, nothing to migrate.
- `projections-postgres`, `controls-engine`, `node`: a stopped, broken or lagging audit log now
  halts trading until its cause is gone
  ([how](rust/crates/projections-postgres/README.md#holds)). `AuditMonitor`,
  `node::AUDIT_LOG_VENUE`, `node::audit_log_health`, `ControlsState::audit_log` and
  `Reason::AuditLog`, and `node_runtime::External::source`. No setting turns the hold off.
  **Migration:** a composition with
  `audit.enabled` runs the monitor and passes its readings to controls; exhaustive matches on
  either `Reason` and on `PlaceError` need the new variants. An earlier version cannot read a
  journal or snapshot that holds them.
- `risk-engine`, `node`: a limit that a mark, fill, fee or cash movement breaks is now reported
  and restricts trading ([how](rust/crates/node/README.md#broken-limits)).
  `RiskState::breaches`, `Engines::breaches`, `RiskEmitter::excess`, `Fact::Breach`,
  `Tag::BreachFact`, `Reason::Breach` and `breach_hold`. A limit that stays broken is reported
  once. An operator releases its hold with `ControlsState::release_breach` and `StandingLimits`,
  only once the limit holds again. **Migration:** implement `Engines::breaches`, which otherwise
  judges nothing; exhaustive matches on `Fact`, `Tag`, either `Reason`, `ReleaseError`,
  `PlaceError` and `DecisionCode` need the new variants. An earlier version cannot read a journal or snapshot
  that holds them.
- `risk-engine`: a rule of one instrument's scope now counts that instrument alone; its gross
  exposure included other instruments' booked positions.
- `portfolio-engine`: the report lifecycle: `report_begin`, `report_row`, `report_end`,
  `report_continue` and `report_timer`, an agreement that late inputs make out of date and that
  expires, `PortfolioState::reconciled_since`, and recorded evidence about foreign executions
  ([details](rust/crates/portfolio-engine/README.md#reports)). New required settings
  `portfolio.report_max_age` and `portfolio.capacity`. **Migration:** add them to the manifest;
  an `Output` implements `report_finding`, `reported`, `report_pending` and `report_timer`;
  exhaustive matches need `AccountingInput::Classification`, `AccountingId::Classification`,
  `AccountingKind::ForeignEvidence`, `AccountingError::EvidenceFull` and `Alert::Report`.
  A portfolio snapshot in the earlier form is refused: each book is now `contents` and
  `reports`.
- `node`: `Fact::BookReport` and `Fact::BookDifference` with `Tag::BookReportFact` and
  `Tag::BookDifferenceFact`, ten report codes, `report_timer_id`, `report_timer_book`,
  `BookAccounting`, `requested_report`, `account_row`, `account_end` and `book_report_code`.
  **Migration:** exhaustive matches on `Fact`, `Tag` and `Code` need the new variants. An
  earlier version cannot read a journal that holds them.
- `portfolio`: a `Snapshot` can be filled row by row without allocating, and `Comparison` can be
  saved and restored. **Migration:** exhaustive matches on `SnapshotError` need `Full`.
- `connector-client`: `OrdersClient::connect` refuses a manifest in which
  `orders_client.behaviour` and `execution.venues[].behaviour` of the connector's venue differ,
  or the venue is not listed (`ConnectError::Behaviour`, `ListedVenue`, `BehaviourMismatch`).
  **Migration:** pass `connect` the venue and the manifest's `execution.venues`.
- `connector-client`: the `contract` module (`test-support`), with which a connector's author
  runs the write checks and the venue contract suite against their connector;
  `fake::FakeConnector::broker`, `replace_book` and `restart`.
- `execution-engine`: the setting `execution.venues`, the declared behaviour of each venue, which
  the retry decision now reads instead of an argument. **Migration:** `not_found` no longer takes
  `VenueGuarantees`; list the venues in the manifest, or every unknown command stays unknown.
  Code that builds `Settings` adds `venues`
  ([details](rust/crates/execution-engine/README.md#retrying)).
- `strategy-engine`: fee and cash-movement facts, `Event::Fee` and `Event::Movement`, delivered
  only to strategies of the account, an applied fee only to its owner and to none when the owner
  is unknown. **Migration:** exhaustive matches on `Event` need the two arms.
- `controls-engine`: the hold of an overdue fee, `Reason::FeeOverdue`, released only by
  `ControlsState::release_overdue_fees` once no fee of the account is overdue and the account has
  reconciled since (`AccountAccounting`). **Migration:** exhaustive matches need
  `Reason::FeeOverdue`, `PlaceError::OverdueFeeHold`, `ReleaseError::FeesUnresolved` and
  `AccountNotReconciled`, and the `DecisionCode`s `ReleaseFeesUnresolved` and
  `ReleaseAccountNotReconciled`. An earlier version cannot read a snapshot with such a hold.
- `execution-engine`: `ExecutionState::association`, the read-only confirmation of an execution
  the ledger has dropped.
- `node`: `fee_owner`, `confirmation`, `overdue_fee_account` and `overdue_fees_resolved`; a
  strategy may subscribe to `Tag::FeeFact` and `Tag::MovementFact`.
- `portfolio`: `FeeChange::order`, the order of the execution that applied the fee.
  **Migration:** code that builds a `FeeChange` sets it. An earlier version cannot read a fee
  fact that carries it.
- `portfolio`: `FeeChange` and `MovementChange` moved here from `portfolio-engine`, which still
  exports them. `orders`: `ExecutionLedger::is_too_old` is public.
- `projections-postgres`: the audit log. `AuditProjector` writes the approvals, holds, operator
  commands, control findings and decisions, manifests and notices of the journal to a hash-chained
  table; `verify_audit_log` and the `audit-verify` command find an edited, removed or reordered
  row; `AuditProjector::finding` reports a stopped, broken or lagging log. It places no hold
  itself. New settings `audit.enabled`, `audit.kinds`, `audit.export_head` and `audit.max_lag`.
  The projection schema version is 3. **Migration:** apply `AUDIT_MIGRATION` after
  `FEE_MIGRATION`; code that builds `Settings` adds `audit`, and `Settings` is no longer `Copy`;
  exhaustive matches on `Error` need `MaxLag`, `BrokenChain`, `Encode` and `Export`.
- `portfolio-engine`: a source bound to a book for `confirmation` may be bound for no other kind
  of that book, so a fee's source cannot vouch for the execution its fee names. **Migration:** a
  configuration that binds one source for `confirmation` and another kind must give confirmations
  their own source. Exhaustive matches of `SettingsError` need `ConfirmationNotAlone`.
- `controls-engine`: the kill switch. `ControlsState::kill` places an operator-release halt with
  `Reason::Kill`, and `release_kill` releases it only once `SweptOrders` shows every order of its
  scope resolved. **Migration:** exhaustive matches need `Reason::Kill`, `EvidenceKind::Halt`,
  the `DecisionCode`s `Killed` and `ReleaseSweepIncomplete`, `ReleaseError::SweepIncomplete` and
  `PlaceError::KillOnly`. `release_by_operator` refuses a kill's hold.
- `execution-engine`: the kill's cancellation sweep. `ExecutionState::kill` marks the open orders
  of a scope and `sweep` requests their cancels, looking at a bounded number of orders a turn. It
  goes on from `sweep_cursor`, saved in a snapshot and given back with `restore_sweep`. A cancel
  that may not have succeeded is reported as `CancelIncomplete`. New required setting `execution.capacity.sweep_step`. **Migration:** add the setting; `Output` gains
  `sweep`, `SavedOrder` gains `kill` and `Reason` gains `CancelIncomplete`. Snapshots without a
  killed order are unchanged; an earlier version cannot read one with a killed order.
- `node`: `OperatorCommand::Kill`, `LifecycleInput::SweepContinue`, `Fact::Sweep` with
  `Tag::SweepFact`, `Reason::Kill`, the code `cancel_incomplete`, and `risk_scope` and
  `killed_scope`. **Migration:** exhaustive matches need the new arms; an earlier version cannot
  read the new records.
- `connector-client`: `LivenessClient`, an `Arrivals` source that tells the node
  `SessionStatus` facts from a `session` with the connector over a Unix socket. New optional
  settings section `session`. **Migration:** code that builds `ConnectorClientSettings` adds
  `session`; a manifest needs no change.
- `projections-postgres`: `projection_fee`, the latest state of each fee, projected from the
  journal. The projection schema version is 2. **Migration:** apply `FEE_MIGRATION` after
  `MIGRATION` and grant the projector's role the new table; the projector then applies the
  journal again.
- `connector-client`: `QueryClient`, the `VenueQueries` port over a connector's execution
  interface. "Not found" is reported as a fact only if the venue is declared to prove absence
  with it. New settings `orders_client.query_timeout`, `query_endpoint`, `query_retry` and
  `behaviour`, and the fake connector serves the execution interface. **Migration:** add
  `query_timeout` and `behaviour` to `orders_client`.
- `connector-wire`: `Order::phase` (`OrderPhase`), `Execution::instrument` and
  `Execution::executed_at`, all optional. **Migration:** code that builds these types adds the
  fields. A connector that leaves them out gets incomplete reports.
- `portfolio-engine`: fee and cash-movement inputs. `accounting` admits an `AccountingInput` from
  a source bound to its book; a fee whose execution is not booked waits and is applied by the fill
  that books it; `fee_timer` makes it overdue once at its deadline and asks for an account halt.
  A `Confirmation` from a source bound for `confirmation` applies the waiting fees of an
  execution that was booked earlier and that the execution ledger no longer holds.
  New required settings `portfolio.fee_execution_grace` and
  `portfolio.books[].accounting_sources`. **Migration:** add the settings; `Output` gains `fee`,
  `movement`, `refused`, `alert` and `fee_timer`; `fill` takes the turn's time; `FillError` gains
  `Fee`; `restore_book` takes a `RestoredAccounting`.
- `node`: `Input::Accounting`, `Fact::Fee`, `Fact::Movement` and `Fact::AccountingRefused` with
  their `Tag`s, `portfolio_timer`, `portfolio_timer_book`, `accounting_code`, and the codes
  `accounting_not_effective`, `accounting_conflict`, `accounting_evidence_missing`,
  `duplicate_accounting`, `accounting_nothing_waiting` and `fee_execution_overdue`. `Books::apply` publishes the fees a fill
  applied. The portfolio snapshot keeps fees, movements, totals and waiting fees. **Migration:**
  exhaustive matches need the new arms; size `timers` for one timer per book; a portfolio
  snapshot in the earlier form is refused; an earlier version cannot read the new records. Output
  envelopes and bus deliveries grow, within the 512-byte limit.
- `node-runtime`: `External::new` takes an accounting input.
- `portfolio`: `Book::restore` also takes the saved fees, movements and totals
  (`RestoredAccounting`); `saved_fees`, `movements`, `net_income` and `MovementTotals::restored`
  are new. It refuses totals that the saved fees and movements do not add up to.
  **Migration:** pass an empty `RestoredAccounting` for a book that has admitted none.
- `node-runtime`: `VenueQueries`, the read-only query port (`ask`, `poll_answer`), with `Query`
  and `QueryAnswer`: a venue fact with the question it answers and the observation cutoff. The
  runner does not call it; your program asks and gives each answer's fact to the node as an
  input. **Migration:** none.
- `sim-venue`: answers queries (`SimVenue::on_query`, `Answered`, and `VenueQueries` for
  `SimOrders`), and the scripted fault `Action::Late`. **Migration:** `SimVenue::poll` now
  returns `Result<Vec<Timed>, SimError>`.
- `venue-contract`: recovery checks (`run_recovery`) for unknown outcomes and reports, with
  `Query`, `Answer`, `VenueHarness::ask`, `Fault::Late` and `Behaviour::absence_is_final`.
  **Migration:** none for a harness; `ask` defaults to `Unsupported`. A harness that maps
  `Fault` should add `Late` or keep answering `Unsupported`.

- `execution-engine`: recovery. `ExecutionState::delivery` takes a command's correlated outcome;
  an unknown one asks for a halt and records a read-only `Query`. `not_found` and
  `Retry::decide` say whether an unchanged command may be sent again, by default never.
  `reconcile`, `report_row`, `report_end` and `report_continue` stage a bounded order report and
  compare it over as many turns as it needs. New required settings
  `execution.capacity.report_rows` and `report_step`. **Migration:** add the settings; `Output`
  gains `query`, `report_pending` and `reconciled`, `Reason` gains `DeliveryUnknown`, `Issued`
  gains `send` and `SavedOrder` gains `former_cancel`. `command_refused` now refuses a place or
  cancel whose delivery is known or unknown.
- `node`: `Fact::VenueQuery` and `Fact::ReportPending` with `Tag::QueryFact` and
  `Tag::ReportPendingFact`, `LifecycleInput::ReportContinue`, `VenueFact::CommandNotFound`,
  `report_row`, and `ExecutionEmitter::query`, `report_pending` and `reconciled`.
  `ReconciliationRow::Order` gains `quantity` and `phase`, and `VenueFact::ReconciliationEnd`
  gains `cutoff` and `complete`. The execution snapshot keeps each command's delivery state, the
  former cancel and the staged report. **Migration:** exhaustive matches need the new arms; a
  journal holding an order report row or end written by an earlier version no longer reads, and
  an earlier version cannot read the new records. Earlier snapshots restore with every command
  `Staged` and no report.
- `node-runtime`: `LifecycleInput::ReportContinue` can be requested.
- `approval-http`: new crate, the approvals port over HTTP. `Endpoint` takes `POST /approvals`
  with an Ed25519-signed request (expiry, nonce, age limit, scope), and publishes an
  `approval.decided` envelope; `approval_input` turns it into the node's approval input behind
  `facts-nats`. Adds the `approval.*` settings (README configuration reference). **Migration:**
  none.
- `contracts`: new event `approval.decided` (`ApprovalDecided`, `ApprovalScope`).
  **Migration:** exhaustive matches on `Event` need the new arm; an earlier reader refuses the
  type as unknown.
- `facts-nats`: `NatsPublisher` publishes to JetStream and waits for the stream's confirmation,
  and `requires_tls` checks broker addresses. **Migration:** none.
- `controls-engine`: approvals. `Approvals` gives each scope `EachOrder` (the default),
  `EachActivation` or `None`. `ControlsState::submit` clears a passed order or records a durable
  request and returns an `AwaitingOrder`; `decide_approval` checks principal, identity, epoch and
  expiry, and `sweep_approvals` / `fire_approvals` end requests by time or a restrictive hold.
  New settings `controls.approval_policy`, `controls.approval_ttl` and
  `controls.capacity.approvals`. **Migration:** with no policy set, `clear` now refuses every
  order with `ApprovalRequired`: set the settings, or give `Config::with_approvals(Approvals::none())`
  to keep the earlier behaviour. `Output` gains `approval` and `refused`; `ControlsSnapshot`
  gains the approval table; `DecisionCode` and `EvidenceKind` gain approval values.
- `risk-engine`: `RiskState::recheck` judges an already reserved order on the current state
  without charging its admission again.
- `execution-engine`: `ExecutionState::await_approval` records a `WaitingForApproval` order,
  `place` of its cleared order approves it and `approval_ended` closes it as `NeverSent`.
  **Migration:** `Tracked::place` and `SavedOrder::place` are now optional.
- `node`: `Fact::Approval` and `Fact::ApprovalRecheckFailed` with `Tag::ApprovalFact` and
  `Tag::RecheckFact`, `RiskEmitter::recheck_failed`, `approval_decision` and `submit_code`.
  **Migration:** exhaustive matches on `Fact` and `Tag` need the new arms, the largest output
  envelope grows by 8 bytes, and a journal or snapshot holding an approval or a waiting order is
  not readable by an earlier version.
- `closes-file`: new crate. `ClosesSource` is an `Arrivals` source of daily bars read from a CSV
  file of closing prices, for the `cross_source_price` detector. Its source is reference-only: it
  refuses to start if a data reference names its tag. A bad file or row is a coded `ClosesFault`.
  Adds the `closes.*` settings (README configuration reference). **Migration:** none.
- `controls-engine`: the built-in `cross_source_price` detector (`PriceComparison`) compares one
  price of two sources' bars with the same expected close. A distance above the threshold, or a
  bar that is absent or has a quality defect at the close plus the grace, is a finding with both
  values that asks for the configured hold. New settings
  `controls.detectors[].price_comparison` and `.capacity.pending_comparisons`. A `Detector` may
  now drive its timer by its own `deadline`; `data-engine` gains `DataState::expected_bars`.
  **Migration:** `ControlsState::arm_detectors` also takes the `DataState`; `Registration` gains
  `price_comparison`, `Finding` and `FindingRecord` gain `comparison`, and
  `DetectorCapacitySettings.state_bytes` is optional. `node::Finding` gains `comparison`; a
  journal holding a finding with one is not readable by an earlier version.
- `execution-engine`: new crate, the execution partition. `ExecutionState` turns a
  `ClearedOrder` into a `PendingNew` order and an opaque, move-only place `Command`, stages one
  cancel per order, applies venue order facts, closes a command refused before it left as
  `NeverSent`, and books fills through `ExecutionLedger::admit` and `NewExecution::apply`.
  Nothing is sent. New settings `execution.id_namespace`, `execution.command_ttl`,
  `execution.capacity.orders` and `execution.ledger.*`.
- `node`: the execution mapping. `ExecutionEmitter` is `execution_engine::Output` and `Books`
  its `Book`; `ExecutionState` is `Persist` (`ExecutionSnapshot`); `CommandData` is the record of
  a command and converts to `orders::Command`. New `ExecutionEmitter::rejected`,
  `execution_code` and `fill_code`. **Migration:** `Code` gains `OrderContradiction`,
  `UnknownOrder`, `CommandExpired` and `Overfill`; exhaustive matches need an arm, and a journal
  holding one is not readable by an earlier version.
- `orders`: saved state. New `OrderRecord`, `Order::to_record` and `Order::from_record`, and
  `ExecutionLedger::replace`, `entries`, `observed_at` and `capacity`. `money`: new
  `Notional::to_units` and `from_units`.
- `ibkr-mapping`: new crate, pure mapping from Interactive Brokers records to the `connector-wire`
  types: decimals, request pacing, trading hours and history windows, tested with made-up
  fixtures. It does no I/O and is listed as an adapter in the dependency policy. Uses `jiff` with
  its bundled zone data (`tzdb-bundle-always`), so trading hours do not depend on the host's zone
  database. **Migration:** none.

- `connector-client`: `DataClient`, the node runtime's `Arrivals` source of daily bars from a
  connector's data interface. It asks for each bar the calendar expects, compares the
  connector's contract with the instrument and its trading hours with the bar's date, retries
  and waits out `busy` within a deadline,
  numbers the observations itself (`ingress_counter`) and reports each bar it cannot get as a
  `DataFault`. `fake::FakeDataConnector` is its fake. Adds the `data_client.*` settings (README
  configuration reference). `instruments`: adds `InstrumentSpec::tick`. `node-runtime`: adds
  `External::input`. **Migration:** a `ConnectorClientSettings` built in code needs the
  `data_client` field (`None` for no bars); manifests need no change.
- `controls-engine`: detectors and the mandatory checks. A `Detector` reads typed facts and its
  own timer and returns bounded findings; controls validates them, records each and owns the
  hold. A timer firing later than `controls.timer_lateness` is itself a critical finding. `ControlsState::permission`, `clear` and `recheck` check reconciliation, holds, calendar
  coverage, session phase and cut-off and reference data at both barriers; `clear` consumes a
  `PassedOrder` and alone makes a `ClearedOrder`. Approval policies are not applied yet. New
  settings `controls.detectors` and `controls.timer_lateness`. **Migration:**
  `controls.timer_lateness` is required; `Settings::config` also takes your detector
  implementations; `ControlsSnapshot` gains `detectors` and `next_finding`; `Reason` gains
  `TimerLate`, `EvidenceKind` gains `Finding` and `DecisionCode` gains ten codes.
- `node`: the controls mapping. `controls_engine::ControlsState` is a `node::ControlsState`,
  the controls emitter is the detectors' output, and `controls_timer_owner` names the detector of
  a timer. Each finding, each hold change of a detector and the evidence of that change are facts:
  new `Fact::Finding`, `Fact::Evidence`, `Reason::Finding`, `Tag::FindingFact` and
  `Tag::EvidenceFact`. `Reason::Finding` names the detector, so two detectors' holds stay apart.
  The controls partition is not `node::Persist` yet. `projections-postgres` stores the new reason
  as `finding:<control>:<number>`, or `finding:<control>:timer_late` for a late timer. **Migration:** exhaustive matches on `Fact`, `Reason` and `Tag`
  need an arm; a journal holding a finding is not readable by an earlier version.

- `portfolio-engine`: new crate, the portfolio partition. `PortfolioState` holds one bounded
  `portfolio::Book` per configured venue and account with a revision for each, and is the
  `orders::FillBook` of the node. New `portfolio.books`, `portfolio.accounting_capacity` and
  `portfolio.waiting_fee_capacity` settings.
- `portfolio`, `node`: snapshots of the books. New `Book::restore` with `RestoredPosition`, which
  replaces a book's cash and positions after checking its rules and limits, and
  `Position::lots`. `PortfolioState` is `node::Persist` (`PortfolioSnapshot`), so a node using it
  can be `Durable`.
- `node`: the booking bridge. New `Engines::fill`, called for every execution input before its
  subscribers, with the new `Books` and `FillViews`; `booking_code` maps a refused booking to a
  `Code`. The accounting fact `PortfolioChange` is now `portfolio-engine`'s and adds the order,
  side, filled quantity, price, cash, realized profit and book revision; an output envelope grows
  accordingly. **Migration:** the journal form of the `portfolio` fact gains `client_order_id`,
  `side`, `filled`, `price`, `cash`, `realized` and `revision`. It is amended in place, as no
  release has carried it yet: a record in the earlier form is refused, so a journal written
  before must be replayed with the build that wrote it. An engine that books fills moves that
  from `Engines::execution` to `Engines::fill`.

- `connector-client`: new crate. `OrdersClient` is the node runtime's `OrdersPort` over HTTP to a
  broker connector: bearer token from a file, a start-up check of the connector's access, one
  write per command with the command id as idempotency key, and the mapping of what was seen to
  `NotSent`, success, refused or unknown. With the `test-support` feature it has an in-process
  fake connector. Adds the `orders_client.*` settings (README configuration reference).
  `connector-wire`: adds the order interface (`orders` module: `CommandRequest`,
  `CommandAccepted`, `CommandError`, `AccessReport`; a place carries the venue, account and
  instrument of its command) and now depends on `contracts`. `node`: adds
  `Code::VenueUnreachable` (`venue_unreachable`). **Migration:** an exhaustive match on `Code`
  needs an arm; a journal holding the new code is not readable by an earlier version.

- `facts-nats`: new crate. `FactsInbound` implements the node bridge's `Inbound` over a `Broker`:
  a delivery's publisher comes from its subject, never from its payload, and an unknown publisher,
  a malformed envelope or one naming another publisher is parked. `NatsBroker` is the JetStream
  consumer (one delivery at a time, in stream order; a dropped link is a gap; TLS required off
  loopback). You supply the translation from an envelope to a node input. Adds the `facts.*`
  settings (README configuration reference). **Migration:** none.
- `orders`, `contracts`: a place command and its order carry the venue, account and instrument
  they are for. `PlaceOrder` has `scope` and `instrument`, `Order` exposes `scope()` and
  `instrument()`, and a fill for another venue, account or instrument is refused
  (`InvalidReason::OtherScope`, `OtherInstrument`) without changing the order, book or ledger.
  `contracts` re-exports `VenueId`, `AccountId` and `InstrumentId`. `sim-venue` refuses a place
  that is not for its own scope (`NotPermitted`) or instrument (`UnknownInstrument`), and
  `venue-contract` checks that every venue refuses such a place (`foreign_place_is_refused`, part
  of `run_all`). **Migration:** `PlaceOrder::new` takes the scope and the instrument after the
  client order id, and a match on `InvalidReason` needs the two new arms. `order.place` requires
  `venue`, `account` and `instrument`. Its version 2 is amended in place, as no release has
  carried it: a record in the earlier form is refused, never read with a default, so upgrade
  publishers and readers together, with no earlier place still waiting to be read.
- Repository: build output (`target*/`, `node_modules/`, object and Rust library files) is
  ignored at any level, and CI fails when git tracks it or a file larger than 5 MB.

- `data-engine`, `node`: the data quality lifecycle. Each stream is judged against a
  `timers::Calendar`: a quote or trade is `Stale` once its age reaches `max_age` in an open
  session and `Closed`, with no hold, outside one; a bar stream must deliver each expected bar by
  its close plus `bar_grace`, or it carries the new `MISSING_BAR` defect (a late bar does not
  erase it) and a hold, also before its first bar, and keeps its last completed bar as the
  reference through a closed session; a bar that is not one of the calendar's expected bars is
  refused as `UnexpectedBar`; a time outside the coverage is `Unknown` and holds. `check`
  re-judges every stream at a time you pass and keeps the engine's one timer (`Output::timer`, `node::data_timer(0)`)
  at the next change, so silence is noticed; `recover` starts a later generation from a baseline
  and clears `GAP`, `CONFLICT`, `OUT_OF_ORDER` and `MISSING_BAR`. New facts `DataFact::Quality`
  and `DataFact::Recovered`, input `MarketData::Recovery`, refusals `StaleGeneration` and
  `UnexpectedBar`, causes `Stale`, `CalendarUnavailable` and `MissingBar` (mapped to `StaleData`, `CalendarUnavailable`
  and `IngressGap`). New `data.streams[].venue`, `max_age`, `bar_schedule` and `bar_grace`
  settings. **Migration:** `DataConfig` has a `calendar` field; every stream needs `venue` and
  `max_age` (quotes, trades) or `bar_schedule` (bars); `DataState::reference` takes the time
  instead of a `Freshness` verdict, and `Freshness` gains `Closed` and `NoData`;
  `DataState::restore` takes the armed deadline; `Output` has three new methods; `Admitted`
  and `Entry` have a `freshness` field, `Entry` has `overtaken`, and `Defects::ALL` grows. The journal and
  snapshot forms of `Admitted` and the data partition add `freshness` (and `armed` and
  `overtaken`). They are amended in place,
  as no release has carried them yet: a record in the earlier form is refused, so a journal
  written before must be replayed with the build that wrote it.

- `controls-engine`: new crate, the controls partition. `Register::new` validates the control
  register (unique ids, owners, enforcers, the six mandatory controls each once, and passing test
  evidence for the configured version of every required control). `ControlsState` keeps holds
  scoped to the node, an account, a strategy or an instrument, each with a release rule
  (`Condition` or `Operator`), merges repeat requests, starts the node halted and has reserved
  slots for the startup and fault holds. A hold is released by its id; the startup and fault holds
  need every recorded prerequisite and an authorised principal, and a condition release needs
  the control's later passing run. A released hold still makes older clearances stale, and a
  snapshot restores the whole state. A release returns evidence either way. `decide` reads
  `risk_engine::PassedOrder` against the holds. Adds the `controls.*` settings (README
  configuration reference). `ids`: adds `PrincipalTag`, which `node` re-exports unchanged.
  `risk-engine`: exports `scope_of`. **Migration:** none.
- `sim-venue`, `venue-contract`: scripted faults. `Script` is a list of `(Match, Action)` entries
  (`Match::Command(n)`, `Match::Place(n)`, `Match::Order(id)`) added with `SimVenue::script` or `SimOrders::script`;
  the actions are `Reject`, `Unknown { applied }`, `Delay`, `PartialFills`, `Duplicate`,
  `Conflict`, `FeeBeforeFill`, `Disconnect` and `CancelRace`. `venue-contract` gains
  `VenueHarness::inject(Fault)` (default: `Unsupported`), `run_faults` with one check per fault, and
  skipped checks are named in `Faults::skipped`. **Migration:** `sim_venue::Report` has a new
  variant `Session`, and `venue_contract::Fact` (now `non_exhaustive`) has `Fee` and `Session`;
  an exhaustive match on either needs arms. A harness that does not override `inject` needs no
  change.
- `connector-wire`: new crate, the serde types of a broker connector's two HTTP interfaces under
  the `v1` path: execution (positions, account, open orders, executions, order lookup, errors)
  and data (daily bars, contract details, trading hours, errors). Amounts, prices and quantities
  are exact decimals written as JSON text (a JSON number is refused), every type refuses unknown
  fields, and golden fixtures of made-up data pin the wire form. It does no I/O and is listed
  as an adapter in the dependency policy. Adds the workspace dependency `jiff` (time stamps and
  dates) and the `serde-str` feature of `rust_decimal` for this crate only. **Migration:** none.
- CI and `just database-tests` also run the ignored database tests of `projections-postgres`,
  against the same PostgreSQL as the journal and outbox tests. No migration needed.
- `sim-venue`: a fee schedule, required by `Config::new(scope, instrument, spec, participation,
  fees)`. An order owes an amount per unit filled plus a rate of the notional filled, at least a
  minimum per order; each execution is charged what that grows by, reported as
  `Report::Fee(portfolio::ExecutionFee)` and queued by `SimOrders::fees()`. `FeeTiming` places the
  fee with, after or before its execution, to test a fee that reaches the book before its fill.
  `Report` and `TimedFacts` change: `Report` has a new variant, so an exhaustive match needs an
  arm, and `TimedFacts` is generic over its item (default `VenueFact`). The crate now depends on
  `portfolio`. **Migration:** pass a `FeeSchedule` to `Config::new` (zeros charge nothing, but
  still report a zero fee per execution); match the new `Report` variant if you match exhaustively.
- `portfolio`: cash-movement accounting. `Book::admit_movement` applies a `CashMovement`
  (`Deposit`, `Withdrawal`, `Interest`, `Dividend`, `Charge`, with an exact signed amount, own
  `MovementId`, effective time and evidence) to cash and to per-currency category totals
  (`movement_totals`, `MovementTotals::net`), all or nothing, through the path fills and fees
  use. A repeat is a `Duplicate`; the same id with other contents is an `AccountingConflict`; a
  zero amount or a sign that does not fit the kind is `InvalidCashMovement`. Fees and movements
  share one identity table. `ids` gains `MovementId`. **Migration:** `Limits::fee_identities` is
  renamed `accounting_identities` and `Capacity::FeeIdentities` is `AccountingIdentities`; the
  limit now bounds fees and movements together.
- `projections-postgres`: new crate. Read-side tables of positions, orders, executions and holds
  (`MIGRATION`, schema version 1) and a `Projector` that tails a stream's committed turns, applies
  each batch in one transaction with its cursor, reports its lag, and rebuilds from the journal at
  any time. It reads the journal's tables and takes no writer lock. Fees are not projected, as
  the journal does not record them yet. **Migration:** none; apply `MIGRATION` after the journal
  migrations to use it.
- `portfolio`: bounded reconciliation. `Comparison` is a resumable cursor whose `advance` visits a
  chosen number of rows and reports borrowed `Finding`s to a visitor without allocating;
  `Book::reconcile` and `reconcile_with` now collect its output, with unchanged results.
  Adds `Comparison`, `Finding` and `Progress`. No migration needed.
- `sim-venue`: new crate, the matching core of the simulated venue. `SimVenue` takes commands and
  recorded quotes and bars with the simulated time and returns timed order and execution
  reports: quote fills at the touch, bar fills at the open or the limit capped by a
  `participation` share of volume, partial fills, closing-auction orders filled at the
  closing bar's close, and cancels at the order's deadline. Settings are given, never
  defaulted (see the crate README). `instruments`: `InstrumentSpec::lot` returns the lot.
  Fees and scripted faults are not part of it yet. **Migration:** none.
- `sim-venue`: `SimOrders` puts the simulated venue behind `node_runtime::OrdersPort` and queues
  what it reports as `node::VenueFact`s in `TimedFacts`, each for the time it becomes visible.
  `SimVenue::set_session` names the session new orders are taken for (a place for another is
  refused with `NotPermitted`; by default every session is accepted). The crate now depends on
  `node` and `node-runtime`, so the dependency policy lists it as an adapter, not a pure crate.
  It passes the `venue-contract` suite. **Migration:** none.
- `notify-http`: new crate, the notifier destination. `Notifier::post` sends one JSON document
  per notice to `notify.url`, with the notice's stable id (`notice_id`, from its stream and
  journal position) in the body and in an `Idempotency-Key` header, so a repeat is safe and the
  receiver deduplicates. The document holds a fixed list of fields (id, severity, source engine,
  code, scope kind and its strategy or instrument id, correlation ids); an account scope names
  only its kind. `notify.token_file` names a file whose token is sent as a bearer
  credential. Notices below `notify.min_severity` are not sent; a failure is returned with
  its status or kind and never retried inside the crate. The configuration reference gains the
  `notify` keys, with a schema. **Migration:** none.
- `venue-contract`: new crate, the contract suite for venue adapters. Implement `VenueHarness`
  for your venue, declare its `Behaviour` (so far: how a repeated send of one command id is
  answered), and call `run_all` from a test. The first checks cover acknowledgement and duplicate
  sends, ids, fills against quantity, limit prices, cancel and refusal. Fault scripts and
  queries are not part of it yet. **Migration:** none.
- `risk-engine`: the checks and the proof. `RiskState::admit` runs the ordered checks (instrument,
  order kind and phase, instrument rule, position rule, cash, order size, period size, reference
  and price collar, order rate, exposure) against every covering `Policy`, and either refuses with
  a stable `Check` code and rule number, changing nothing, or reserves the order and charges its
  admission in one step and returns a move-only `PassedOrder` that carries the execution phase and
  session, reservation generation, rule version, reference revision and a computed
  `reduces_exposure`. Exposure is the conservative worst case; an aggregate with an unmarked
  instrument is unknown and admits only a proven reduction that leaves the unmarked contributions
  unchanged. `Settings` gains required `policy_version` and `policies` (see the README's
  configuration reference) and `Settings::policies`. **Migration:** a `risk` section without the
  two new keys no longer parses; add them.
- `strategy-engine`: new crate for restricted strategy callbacks. A `Strategy` gets a `Context`,
  its own bounded state bytes and an `Emitter` that places, modifies and cancels limit orders,
  arms and cancels its own timers and asks for holds, and refuses what the registration or the
  trading state does not allow with a coded disposition (`StrategyScope`, `UnsupportedIntent`,
  `TradingHalted`, `InvalidTimer`, `IntentExpired`). Facts for a strategy can be queued and
  delivered later through its own notification timer. The new `strategy` settings are in the
  README's configuration reference. `node`: `Output` on the strategy emitter, `Persist` for
  `StrategyState`, `refusal_code`, `Code::StrategyScope`, `UnsupportedIntent`, `TradingHalted`,
  `InvalidTimer` and `IntentExpired`, and `Reason::Strategy` for a hold a strategy asked for;
  `strategy-engine` and `node` re-export `StrategyTag` from `ids`. A
  callback reads its own orders, the books of its registered accounts and its attributed
  positions through `Context`, filled from `Inputs::views`, and raises coded notices with
  `Emitter::notice` (`Output::notice`, `Code::StrategyNotice`). **Addition to the wire form:**
  `Reason::Strategy` is written as `"strategy"` in a hold request, and `Code::StrategyNotice`
  as `"strategy_notice"`. **Migration:** handle the
  new variants of `Code` and `Reason` in exhaustive matches; existing journals read unchanged,
  but older binaries cannot read a turn that holds any of the new variants.
- CI: a job runs the `journal-postgres` and `outbox` contract tests that need a database, against
  a PostgreSQL service and a NATS server with JetStream (images pinned by digest). `just
  database-tests` runs the same tests locally. **Migration:** none.
- `backtest`: new crate. `read_recording` reads a recorded history (a `recording.json` header
  and `quotes.csv`, `trades.csv`, `bars.csv`) into `market-data` events, refusing with the file
  and row whatever it cannot place. The format is documented in the crate's README. **Migration:**
  none; no existing code uses it.
- `risk-engine`: new crate, the risk engine's state partition. `RiskState` implements
  `cache::State` and holds bounded scoped reservations (made, filled, modified with the worse
  exposure held until settled, released once), usage windows that charge an admission to every
  covering scope or none and expire by recorded time, and per-strategy booked totals. No checks
  or proof yet. A fill after a release is booked with `book_unreserved_fill`. `ids`: new
  `StrategyTag`, the registration number of a strategy. The configuration reference gains the
  `risk.capacity` keys, with a schema. **Migration:** none.
- `portfolio`: fee accounting. `Book::admit_fee` applies a fee through the same cash path as a
  fill when its execution is confirmed, and otherwise holds it in a fixed-capacity waiting table
  with a deadline; booking the fill applies the waiting fees in the same all-or-nothing step.
  Fees have their own ids and are deduplicated for good; a reused id with other contents is
  `ApplyError::AccountingConflict`. New `applied_fees`, `waiting_amount`, `waiting_fees`,
  `expire_fees`, `confirm_execution`; `ids` gains `FeeId` and `EvidenceId`. **Migration:**
  `Limits` has two new required fields, `fee_identities` and `waiting_fees` (at least 1, the
  second at most the first); `Capacity` and `ApplyError` have new variants, so handle them in
  exhaustive matches. `portfolio` now depends on `clock`.
- `data-engine`: new crate for data admission. `admit` checks a feed record (source, revision,
  shape and bounds, sequence, event time, clock skew) and keeps the latest observation of each
  stream; `DataState::reference` gives an eligible reference price, given your verdict on its
  freshness. Calendar freshness and recovery are not built yet. `node`: new
  `MarketData::Observation`, `DataFact::Admitted` and `DataFact::Refused`, `Persist` for the
  data partition and `Output` on the data emitter. **Migration:** handle the new variants in
  exhaustive matches; existing journals read unchanged, but older binaries cannot read a turn
  that holds any of the new variants. The README's configuration reference is now checked
  against the settings' schema in CI.
- `orders`: local order states. `Order::awaiting_approval` starts an order as
  `Status::WaitingForApproval`; `Order::apply_local` takes a `LocalEvent`, which approves it or
  closes it as `Status::NeverSent`. Neither state takes venue events or fills.
  **Migration:** handle the two new `Status` variants in exhaustive matches. `node` journals
  them as `waiting_for_approval` and `never_sent`; existing journals read unchanged, but older
  binaries cannot read a turn that holds either.
- `node-runtime`: the dispatch boundary. `Dispatcher` keeps committed order commands,
  `Runner::dispatch` asks a guard and gives an eligible one to your `OrdersPort` as a `Dispatch`,
  which only the runtime makes, and the result returns as an input. A command left by an earlier
  process is not resent: it returns as `DeliveryFailed` with `Code::DeliveryUnknown`. `node`: new
  `DispatchGuard` and `Eligibility`; no guard over real engines yet. `Release` has two new methods,
  `poll_report` and `take_report`, with defaults. **Migration:** none for existing code or stored
  journals.
- Execution phases. Every order now names one session occurrence and phase, `Continuous` or
  `ClosingAuction`, and `Calendar::with_phases` in `timers` takes each phase's execution and
  order-entry intervals and submission cut-off. `Order::phase` keeps it and
  `Order::check_modify_phase` refuses a modify that would change it. New: `ids::ExecutionPhase`
  and `ids::PhaseId`; `timers::PhaseIntervals` and `PhaseRecord`. **Migration:**
  `PlaceOrder::new` and `ModifyOrder::new` take a `PhaseId` before the deadline.
  **Breaking change of the wire contract:** the event types `order.place` and `order.modify` move
  from version 1 to version 2, with required `phase`, `session` and `occurrence`; version 1 of
  either is refused, not read as continuous. Upgrade their publishers and readers together. `SessionId` moved to `ids` and is still
  re-exported by `timers`. `CalendarError` has seven new variants and the message of
  `UnknownSession` changed.
- `node-runtime`: `Bridge` admits transport deliveries through the inbox receipt. A duplicate is
  acknowledged with its original turn, a conflict stops the runner and is parked, and a poison
  input is parked and committed as a fault that halts the node. `node`: new
  `LifecycleInput::InputFault`. `inbox`: new `InboxStore`, `Lookup`, `Parked` and `decode`.
  `journal-postgres` implements `InboxStore` and `PoisonHandler`.
  **Migration:** handle `LifecycleInput::InputFault` in exhaustive matches, and `Reason::Fault`
  in `apply_hold`. Older binaries cannot read a journal that holds an `InputFault` turn.
  `inbox::admit` now parks an envelope whose source differs from the delivery's. With the
  bridge on PostgreSQL, also grant SELECT, INSERT and UPDATE(`alerted_at`) on `inbox_poison`;
  no schema change.
- `orders`: the execution ledger hashes with a fixed seed, so one build does the same work for
  the same executions on every run, and `copy_from` copies the table without hashing any key.
  Execution ids can now be chosen to collide; a lookup then compares at most the ledger's
  capacity in keys. A new instruction ceiling bounds the cost of a full ledger of 32 colliding
  ids. The three whole-turn instruction ceilings are now the measured count plus 5%. No migration: behaviour and API are unchanged.
- `timers`: expected-bar calendars. `Calendar::with_bars` takes bar schedules tied to a session
  stream and checks them; `BarSchedule` gives the previous and next expected bar and, for a grace
  you pass in, the last bar that is due and the next to fall due. New types `BarIntervals`,
  `BarScheduleId` and `BarSchedule`. **Migration:** `CalendarError` has four new variants
  (`DuplicateBarSchedule`, `EmptyBar`, `UnorderedBar`, `BarOutsideSession`), and the message of
  `UnknownSession` changed. `Calendar::new` is unchanged.

- Decision-turn checks now cover whole turns: zero allocations for applied and failed turns,
  instruction ceilings for an applied turn, a rolled-back turn and, separately, the state copy,
  and dependency direction rules between pure crates. **Migration:**
  `rust/dependency-policy.json` needs a `dependents` object, which may be empty.

- `node-runtime`: lifecycle. `restore` rebuilds a node from its journal, from the latest
  snapshot or genesis. A `Runner` always commits `Start` first, admits nothing while the clock
  is behind the last turn, reports `sending_blocked` while a gap or a turn is unresolved, stores
  optional snapshots and shuts down within a deadline. It takes no external input before `Start`
  is committed, nothing once shutdown began, and stops if `Start` or `Stop` is not applied.
  `node`: `Start` and `Stop` turns ask controls for a node-wide halt, and the kernel state keeps
  the time of the last turn.
  **Migration:** handle `Turned::ShutDown`, `RunError::ClockBehind` and
  `Stop::LifecycleNotApplied`. `Runner::request` takes
  only delivery checks and failures and returns `RequestError` instead of `SlotTaken`.
  `Replay::try_new` no longer takes `last_now`. `Kernel` and `KernelData` have a `last_now`
  field, so snapshots stored before are refused: restore with `RestoreFrom::Genesis`. Journals
  that hold a `Start` or `Stop` turn recorded before now differ on replay. `Runner` users need
  `apply_hold` to handle the `Startup` and `Shutdown` reasons.

- `node-runtime`: `Replay` reproduces recorded inputs through the same node step from genesis
  or a restored snapshot, checks complete ordered outputs and dispositions, and compares final
  logical state. It refuses incompatible manifests, gaps and backwards time, stops at the
  first mismatch, and never writes journal records or releases external outputs. Migration:
  no existing API or format changes; replay state comparison requires logical `PartialEq`
  on partition snapshot data. Automatic lifecycle recovery remains separate.

- `journal-postgres`: delivery obligations are now stored with their turns. The destination given
  to `PostgresJournal::open_publishing` is projected through `outbox::insert` in the append's
  transaction, under the stable id `event_id(stream, seq)`; every other destination is read and
  settled through `journal::Deliveries`. New public `Error` variants `PublicationChanged` and
  `Outbox`. **Migration:** stop the old adapter and apply `journal_postgres::DELIVERY_MIGRATION`
  after the snapshot migration (schema version 3), plus `outbox::MIGRATION` if you publish. Grant
  the runtime role SELECT, INSERT and UPDATE(`acknowledged`, `suppressed_by`) on
  `journal_obligation`, UPDATE(`publication`) on `journal_stream` and INSERT on `outbox`. The
  first open of each stream fixes its published destination, or none.
- `journal`: shared `test_support::deliveries` contract and `test_support::pending` helper.
- `journal-postgres`: atomic durable snapshot publication through `journal::Snapshots`, identical
  retries, and recovery from invalid snapshots using retained earlier publications. Snapshots
  never prune journal history. **Migration:** stop the old adapter, apply the new
  `journal_postgres::SNAPSHOT_MIGRATION` after the original migration and grant SELECT/INSERT
  on `journal_snapshot`. This advances the schema to version 2 without rewriting existing data;
  the old adapter refuses version 2 and the new adapter refuses unmigrated databases.
- `journal`: shared `test_support::snapshots` contract used by memory and PostgreSQL stores.
- `node-runtime` (new): the commit runner. `Runner` runs one pending turn at a time from a bounded
  ingress queue with reserved gap and lifecycle slots, installs state and releases outputs only
  after the journal commit, resolves a lost commit reply by reading the journal, and installs
  nothing for an already recorded delivery. Automatic start-up, shutdown and order dispatch are not
  built yet. `node` now re-exports `SourceTag` and makes `Node::output_room` public. No
  migration: this only adds.

- `journal-postgres`: durable immutable manifests, exclusive stream writers, atomic turn/inbox
  receipt appends, retries/redelivery/conflicts and bounded validated reads. Delivery is disabled.
  Apply `inbox::MIGRATION` then `journal_postgres::MIGRATION` atomically through your migration
  runner before use; these add tables and do not rewrite existing data. The adapter needs a
  dedicated PostgreSQL session and restricted runtime grants, documented in its README.
- `journal`: shared `Append::validate` framing checks and a `test-support` append/read contract.
  **Breaking:** the public `StoreError` enum adds `Corrupt` for inconsistent stored metadata;
  exhaustive matches must handle this variant. Batch framing is checked before receipt conflicts.
- `node`: durable records and snapshots, made outside the turn. `Recorder` turns a candidate into
  a journal turn, `decode_turn` and `received_input` give the input to replay, and
  `Node::snapshot` and `Node::restore` save and load the composed state; restore applies all of a
  snapshot or nothing, and no record turns back into a command or proof. `timers` gains
  `Timers::capacity`, `last_generation` and `restore`; `journal` gains `Turn::into_outputs`.
  Migration for users of the unreleased crates: the committed `Kernel::position` now advances to
  the last record of each committed turn; to use records, implement `Persist` for your partitions
  and `Durable` for your chain.
- `inbox`: caller-transaction receipt API with fixed references, exact duplicate comparison and
  original-result recovery; commit-before-acknowledge sequencing; poison parking/alert hooks
  for rejected inputs and conflicting duplicates; a PostgreSQL migration template with
  row-level security. Depends only on `contracts`;
  database and node bridge implementations remain separate.

- `node`: timers and calendar coverage. `Node::select` picks the next due timer or queued input,
  with a burst limit (64 unless set); the strategy and controls emitters schedule and cancel their
  own timers; a timer turn consumes its timer; and the end of a calendar's coverage fires a timer
  whose turn asks controls for a node-wide halt, with no market data needed. Late firings give a
  `TimerLate` notice. Migration for users of the unreleased crate: `NodeConfig` takes
  `timer_burst_limit` and `timer_late_after`; `StateConfig` takes `calendars` (`[].into()` for
  none) and its `timers` capacity includes one per calendar; `Message` has a new `Timer` variant
  and `Code` a new `TimerLate`; a timer input that names no armed, due timer now fails the turn;
  a strategy receives only strategy timer firings.
- `node`: a failed turn rolls back completely and still yields a `Candidate`, marked
  `NotApplied`, with three reserved outputs (fault notice, hold request, hold change); a failed
  timer turn suspends that firing. Controls' partition holds the node-wide
  halt, and while it does only cancels are released; nothing releases it yet. Migration for users
  of the unreleased crate: your controls partition implements `ControlsState`; `Node::step`
  returns a `Candidate` instead of a `Result` (read `disposition` and `fault`); implement
  `Chain::command_id`; `Verdict::Refuse` no longer takes a `command_id`; `Engine` has a new
  `Kernel` variant.
- `node`: `Node` runs one turn through your `Engines`: fixed subscriber order, a controls barrier
  before the strategy and another before commands are released, and a `Candidate` to commit or
  drop. `ValidatorsEmitter` is new. Migration: `Chain` now requires `is_cancel`.
- `node` (new): closed input, output and bus message sets of at most 512 bytes per envelope,
  fixed-size turn errors with stable code names, node state composed from engine partitions with
  one write handle at a time, and a restricted emitter per engine. No
  migration: this is a new crate.
- `journal`: the storage port (`Journal`, `Snapshots`, `Deliveries`) and `MemoryStore`, a bounded
  in-memory implementation for tests with injectable failed and unknown writes. `RecordSeq` now
  implements `Default` (before the first record). No migration: this only adds to the unreleased
  crate, and the version-1 format is unchanged.

- `journal` (new): version-1 JSON records, complete turn framing, immutable manifests and
  snapshots, with checked journal positions, strict decoding and bounded buffer encoding.
  Typed durable payloads reuse existing base values; the crate performs no I/O. No migration:
  this is the first journal format; unknown versions require an explicit future migration.
- `timers`: `Calendar`, a validated, immutable trading calendar that you supply: UTC half-open
  session intervals, instrument and venue listings and an explicit coverage, with status and
  next-boundary lookups that do not allocate. Outside the coverage the status is unknown. The
  crate now depends on `ids`. No migration: this only adds to the unreleased crate.
- `orders`: `ExecutionLedger::copy_from` copies or restores all retained executions and the
  recorded time into another ledger's reserved storage without allocating, including at full
  capacity. Both ledgers must have the same capacity and retention horizon; a mismatch panics
  before changing state. No migration: this is an additive API; journal `restore` is unchanged.
- `portfolio`: a `Book` has fixed limits on positions, open lots per position and cash
  currencies, reserves their memory when built, refuses a fill that does not fit
  (`ApplyError::CapacityReached`) without changing anything, and copies into another book with
  `Book::copy_from`; booking and copying allocate nothing. Migration for users of the unreleased
  crate: `Book::new` takes `Limits` as its second argument; `Book::positions` returns an
  iterator in instrument order, not a `BTreeMap` (look one up with `Book::position`); exhaustive
  matches on `ApplyError` need `ZeroCapacity`, `CapacityTooLarge` and `CapacityReached`.
- `bus` (new): `Queue`, a first-in, first-out message queue whose capacity bounds what one turn
  appends and that allocates nothing after construction, and subscription sets that are built at
  start-up and then frozen, delivering in one fixed order. No migration: nothing used it before.
- `timers` (new): a bounded min-heap of one-shot timers ordered by deadline, id and generation,
  with deadline checks, cancellation, suspension of a failed firing and allocation-free copying
  between state banks. It reads no clock: the caller passes the time. No migration: this is a
  new crate.
- `cache` (new): generic committed/working state banks, bounded copy/restore contracts and
  borrowed partition read/write handles. Banks isolate pending changes until an explicit commit
  and restore all working state on reset. No migration: this is a new crate.
- CI checks decision-path crate dependencies, locks and sleeps, zero-allocation primitive
  operations, existing size pins, and instruction counts against committed baselines.
  Contributor recipes document local checks and deliberate baseline updates; wall-clock
  measurements are informational only.
- `orders`: `Scope` is a fixed-size `Copy` value, and `ExecutionLedger` reserves the memory for
  its capacity when built, so admitting an execution, applying it and meeting a duplicate
  allocate nothing in the ledger or the order (a book may, and so do `restore` and a
  conflict). Migration for users of the unreleased crates: `Scope::new` returns `InvalidId`
  instead of `InvalidName` and takes at most 32 bytes each for venue and account;
  `Scope::venue` and `Scope::account` return `VenueId` and `AccountId` (use `as_str` for the
  text); a capacity whose memory cannot be reserved is refused with
  `InvalidLedger::CapacityTooLarge`, a new arm for exhaustive matches.
- `orders`: an `Order` keeps running totals instead of a list of fills, and nothing in it grows
  after construction. At most `MAX_UNRESOLVED` (4) commands with an unknown outcome are held; one
  more gives `Applied::HoldRequired`. Migration for users of the unreleased crates:
  `Order::fills()` is removed (record fills as you apply them; the order offers `filled`,
  `filled_notional` and `fill_count`); `Order::invalid` and `Rejection` are replaced by the count
  `Order::contradictions` (record the event when `apply` returns `Applied::Invalid`);
  `Order::unresolved` returns an iterator, not a slice; exhaustive matches on `Applied` need
  `HoldRequired`. The venue's text gives way to `RejectCode` (defined in `contracts`):
  `OrderEvent::Rejected`, `OrderEvent::CommandRefused` and `CommandOutcome::Refused` carry
  `code` instead of `reason`, `Order::reject_code` keeps it, and the `order.rejected` field
  `reason` is replaced by `code` (still version 1, never released). Record the venue's text in
  your adapter.
- `instruments` (new): venue rules move out of `money`; `Instrument` groups an id, spec and
  tick table, and `InstrumentSet` loads a fixed set at startup, rejects duplicate ids and
  provides allocation-free borrowed lookup. See the migration below.
- `orders`: `ExecutionLedger` is now the one place duplicate executions are detected, with a
  capacity and a retention horizon, and `restore` refills it after a restart. A fill reaches an
  order and a book only through the ledger's `NewExecution::apply`, which changes both and
  records the id only if both accept (a book implements `FillBook::book`, which receives a
  `Booking`). Migration for users of the unreleased
  crates: `Scope` and `Execution` moved from `portfolio` to `orders`; `Fill` and the
  `order.filled` event gain the execution time (`executed_at`, `executed_at_ns`);
  `OrderEvent::Filled` is gone (read the event with `Fill::from_event`, apply with
  `new.apply(&mut order, &mut book)`); a refused fill is returned as `FillRefused` and is not
  counted as a contradiction by the order; `orders::replay` is removed (apply each update in turn).
  `Book::apply`, `ApplyOutcome`, `Book::execution` and `ApplyError::ConflictingExecution` are
  gone, and `reconcile` / `reconcile_with` take the
  ledger.
- `market-data` (new): fixed-size `Copy` bars, quotes and trades with a common header,
  nanosecond event and receive times, and compact source tags. Constructors take typed values;
  cross-field validation belongs to the data port.
- `ids` (new): fixed-size, `Copy`, opaque identifiers, one type per kind: `ExecutionId` and
  `VenueOrderId` (up to 64 bytes), `ClientOrderId` and `CommandId` (36), `AccountId`,
  `InstrumentId` and `VenueId` (32), visible ASCII only. A text that does not fit is refused with
  `InvalidId`, never truncated. Migration for users of the unreleased crates (v0.1.0 has none of
  these types): `contracts` re-exports `ClientOrderId`, `CommandId` and `ExecutionId`, which
  shrink from 256 bytes to the capacities above and become `Copy`; their `new` returns
  `InvalidId` instead of `InvalidName`, and they no longer convert from or into `String`
  (use `new` and `as_str`). `portfolio::InstrumentId` moved to `ids::InstrumentId`, with the same
  change of error and a limit of 32 bytes. The wire form is unchanged; decoding an envelope with
  an over-long id fails.
- `clock`: runtime-free nanosecond `Timestamp`, the `Clock` trait, anchored `RealClock` and
  explicitly advanced `SimulatedClock`, which refuses backwards time. `session::Timestamp`
  remains a re-export: `from_unix_millis(i64)` now saturates to the nanosecond range
  (approximately 1677–2262), and `unix_millis()` rounds down, including before the epoch.
  Use `from_unix_nanos` / `unix_nanos` for full precision. `plus` and `since` retain nanoseconds.
  `session-uds` keeps milliseconds on the wire and adds `accept_with_clock` / `initiate_with_clock`
  for supplied clocks. Default real time is anchored once per transport run, across reconnects;
  restart the transport to obtain a new wall-time anchor after a clock correction.
- `money`: replace the decimal `Price` and `Quantity` with fixed-point counts of 10^-9;
  expose `Size` and `Notional` at the crate root and remove the temporary `money::fixed` path.
  Arithmetic is checked; `MoneyError` gains `TooPrecise` and `OutOfRange`. Exhaustive matches
  need the new arms. Instrument ticks, lots and tier edges must fit nine decimal places and
  the price/quantity range; extra trailing zeros are accepted. `Money` and cash remain decimal.
- `orders`: filled totals and overfill amounts use `Size`. Amounts still travel as decimal
  text with the same event fields and versions; writers omit trailing zeros. Reading amounts
  refuses precision loss, range violations and off-grid values.
- A documentation site with search, generated from the READMEs, the architecture document, the
  configuration schemas and this changelog; `just docs` builds it as static files
  ([details](docs-site/README.md)).

### Price and quantity migration from v0.1.0

| v0.1.0 | After |
|---|---|
| `Price::new(d, &spec)` | `spec.price(d)` |
| `Quantity::new(d, &spec)` | `spec.quantity(d)` |
| `Price::round_to_tick(d, &spec, mode)` | `spec.round_price(d, mode)` |
| `price.value()`, `qty.value()` | `price.to_decimal()`, `qty.to_decimal()` |
| `notional(price, qty)` returns a `Decimal` | it returns a `Notional`; call `to_decimal()` before `Money::settle` |

Import `InstrumentSpec`, `PriceSign` and `TickTable` from `instruments` instead of `money`.
`notional` is now infallible, but converting a notional that cannot fit `Decimal` returns `OutOfRange`. A tick, lot or price with more than nine decimal
places, or outside ±9 223 372 036.854775807, was accepted by v0.1.0 and is now refused.
Quantities must be above zero and fit the same positive bound; `Size` additionally allows zero.
Rounding remains explicit through `spec.round_price(d, mode)`.

### Instrument rules migration

Add a dependency on `instruments` at the same revision as `money`. Its `InstrumentSpec`,
`PriceSign` and `TickTable` retain their methods; the value-construction changes from v0.1.0
are listed above. `money` now contains values and arithmetic only and does not re-export the
moved types. Instrument identity remains `ids::InstrumentId`.

Rule methods now return `instruments::InstrumentError`. Match `InvalidSpec`, `OffTick`,
`OffLot`, `NonPositivePrice`, `BelowMinNotional` and `InvalidTickTable` there instead of on
`MoneyError`; numeric errors are wrapped as `InstrumentError::Value(MoneyError)`. Update
exhaustive matches on `MoneyError`, which drops those rule variants and gains `InvalidStep`
for the newly public `money::round_to_step`. `Notional::abs_below` is public so rule checks
can compare a decimal minimum without narrowing the exact notional.

For users building from `main`, `orders::WireError::Amount::source` is now `InstrumentError`.
The order wire fields and encodings are unchanged.

### Other changes

- `portfolio`: atomic execution deduplication scoped by venue/account, exact FIFO positions,
  cash, cost basis and realized profit; deterministic replay and explicit complete-snapshot
  reconciliation with typed differences, foreign executions and auditable exception hooks.
- `money`: expose the existing exact checked decimal operations in `money::arithmetic`
  for shared accounting rules; their overflow and inexact-result behavior is unchanged.
- `session-uds`: a test and a README note showing that the acceptor's heartbeat interval comes from
  its configured range, and that no transport setting is fixed in the crate.
- `contracts`: order identities (`ClientOrderId`, `CommandId`, `ExecutionId`) and the first order
  records: `order.place`, `order.modify`, `order.cancel` and the execution events
  `order.acknowledged`, `order.rejected`, `order.filled`, `order.cancelled`, `order.modified`,
  all at version 1, with amounts as decimal text.
- `orders`: typed place, modify and cancel commands with deadlines, the three command outcomes
  (success, definitive refusal, unknown), and `Order::apply`, the single transition function:
  duplicate executions change nothing, fills after a cancel apply, overfills are recorded and
  flagged, and contradicting events are kept for reconciliation. Conversion to and from the
  `contracts` records checks amounts against `instruments::InstrumentSpec`.
- `venue-access`: validated read-only/read-write connection modes, a read-only default, typed
  parsing and startup mismatch errors, and examples that construct write operations only for
  read-write connections.

## [0.1.0]

First release of the Rust workspace in `rust/`.

- `money`: `Price`, `Quantity` and `Money` with its `Currency` as distinct exact-decimal types; `InstrumentSpec` (tick, lot, minimum notional, settlement currency, price sign) and `TickTable` for tiered price grids. Rounding only at `Price::round_to_tick`, `TickTable::round` and `Money::settle`, each with an explicit `Rounding` mode.
- `session`: a FIX-style session (logon, heartbeats and test requests, sequence and sending-time checks, logout) as a pure state machine; time is an argument and every phase change is reported.
- `session-uds`: a bounded Unix-socket transport and JSON codec that runs `session` between two processes, with socket-directory and peer-uid checks, reconnects and a bounded shutdown.
- CI: format, clippy, tests, a fuzz build and checks that nothing private leaks into the repository.

Depend on the crates from this repository at this tag (see the README's quick start). Minimum Rust version 1.97.

[Unreleased]: https://github.com/white07S/portfolio-core/compare/v0.8.0...HEAD
[0.8.0]: https://github.com/white07S/portfolio-core/releases/tag/v0.8.0
[0.7.0]: https://github.com/white07S/portfolio-core/releases/tag/v0.7.0
[0.6.0]: https://github.com/white07S/portfolio-core/releases/tag/v0.6.0
[0.5.1]: https://github.com/white07S/portfolio-core/releases/tag/v0.5.1
[0.5.0]: https://github.com/white07S/portfolio-core/releases/tag/v0.5.0
[0.4.0]: https://github.com/white07S/portfolio-core/releases/tag/v0.4.0
[0.3.0]: https://github.com/white07S/portfolio-core/releases/tag/v0.3.0
[0.2.0]: https://github.com/white07S/portfolio-core/releases/tag/v0.2.0
[0.1.0]: https://github.com/white07S/portfolio-core/releases/tag/v0.1.0

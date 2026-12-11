# Review: the architecture document against the code

**Result: 28 findings block v0.2.0, 66 should be fixed, 26 are notes.** Reviewed: `docs/architecture.md` against all of `rust/crates` at commit `bcd9dfdbcf03f70579846adb6728a1da70718136`. No finding is fixed here.

## Summary

| Id | Severity | Area | Finding | Proposed item |
|---|---|---|---|---|
| [R1](#r1) | blocks v0.2.0 | Node, journal, delivery and replay | An ingress gap places no hold: sending resumes after the IngressGap turn | Decide and implement what an ingress gap restricts, or document that it only blocks sending until recorded |
| [R2](#r2) | blocks v0.2.0 | Node, journal, delivery and replay | A suspended timer cannot be rearmed, so the fault hold can never be released | Add a way to rearm suspended timers (or clear them on reconciliation) and test releasing the hold after a failed timer turn |
| [R3](#r3) | blocks v0.2.0 | Node, journal, delivery and replay | No input retries a NotApplied input | Document how a NotApplied fill is recovered (or add the retry path) |
| [R4](#r4) | blocks v0.2.0 | Node, journal, delivery and replay | Holds are released by an operator command, not through the approvals port | Name the operator-command path for hold release and say that no shipped adapter provides it |
| [R5](#r5) | blocks v0.2.0 | Node, journal, delivery and replay | Bare Bar, Quote and Trade inputs are rejected by the production chain | Document Observation and Recovery as the market-data inputs |
| [R6](#r6) | blocks v0.2.0 | Crates, status and order of work | The status text says most of the node is not built | Rewrite "What exists today" from the workspace |
| [R7](#r7) | blocks v0.2.0 | Crates, status and order of work | A changed manifest is presented as needing a "halted migration", but no migration exists | State that configuration, calendar and instrument changes have no supported state migration, and what an operator does when coverage ends |
| [R8](#r8) | blocks v0.2.0 | Data, strategy, risk and controls | Data holds never clear by themselves; the document says freshness holds do | Say that data holds are operator-released halts, or implement condition release for freshness holds |
| [R9](#r9) | blocks v0.2.0 | Data, strategy, risk and controls | An operator release names source, scope and reason, not a hold id | Carry the hold id in the operator release command, or document that a release names the key |
| [R10](#r10) | blocks v0.2.0 | Data, strategy, risk and controls | Recovery prerequisites for releasing holds are mostly not checked | State which releases are checked, or add the missing recovery checks |
| [R11](#r11) | blocks v0.2.0 | Data, strategy, risk and controls | No first controls barrier before the strategy | Implement the first barrier or describe the barriers as they are |
| [R12](#r12) | blocks v0.2.0 | Data, strategy, risk and controls | Risk refusals record neither the check nor the rule | Record the risk check, rule id and measured values for a refused order |
| [R13](#r13) | blocks v0.2.0 | Data, strategy, risk and controls | Missing risk coverage does not stop startup | Check policy coverage at startup, or document that any one covering rule admits an order |
| [R14](#r14) | blocks v0.2.0 | Data, strategy, risk and controls | No order modification, one venue and at most 16 books in the production chain | State the production chain's limits: no modify, one venue, 16 books, a cancel guard that checks only staging and time |
| [R15](#r15) | blocks v0.2.0 | Data, strategy, risk and controls | The command TTL runs from the last risk decision, not from the proposal | Say that the TTL restarts at the approval recheck, or measure it from the proposal |
| [R16](#r16) | blocks v0.2.0 | Data, strategy, risk and controls | The strategy chooses the client order id; the document does not say so | Document the strategy's duty to supply unique client order ids, and the refusals for reuse |
| [R17](#r17) | blocks v0.2.0 | Data, strategy, risk and controls | The engines are described as an unbuilt design | Rewrite the Engines section in present tense, marking what is still missing |
| [R18](#r18) | blocks v0.2.0 | Execution, portfolio and turn order | The start-up and fault holds can be released without a completed order report | Require execution's own report to agree before the start-up or fault hold is released |
| [R19](#r19) | blocks v0.2.0 | Execution, portfolio and turn order | Operator cancel and reconcile are not checked against principal roles | Check the halt/cancel role for operator cancel and reconcile, and enforce or remove attest_accounting |
| [R20](#r20) | blocks v0.2.0 | Execution, portfolio and turn order | No retry of an unseen command; an idempotent-only venue gets silence | State that resend is not implemented, document the NeverSent settlement, and surface an unactioned Resend |
| [R21](#r21) | blocks v0.2.0 | Execution, portfolio and turn order | No periodic or start-up reconciliation and no report timeout | Document reconciliation as operator-driven with no timeout, or implement the two settings |
| [R22](#r22) | blocks v0.2.0 | Execution, portfolio and turn order | The dispatch guard does not do what the text says about revisions and re-checking | Correct the dispatch guard description (what goes stale, and held means closed) |
| [R23](#r23) | blocks v0.2.0 | Proof and base types | Base types are described as not yet in the code | Rewrite the Base types introduction to say what main holds |
| [R24](#r24) | blocks v0.2.0 | Proof and base types | Proof section says its crates and types do not exist | Turn the Proof section from a plan into a description of what main holds |
| [R25](#r25) | blocks v0.2.0 | Proof and base types | No node refuses to start over a venue's client order id limit | Implement the venue client-order-id limit gate or mark it as planned |
| [R26](#r26) | blocks v0.2.0 | Adapters | The query client marks a report complete although it reports no positions and no cash | QueryClient must read positions and cash, or must not declare them complete |
| [R27](#r27) | blocks v0.2.0 | Adapters | A lost connector session after start-up places no hold | Place a hold when the venue session is lost, or document that it does not |
| [R28](#r28) | blocks v0.2.0 | Adapters | The section says the adapters do not exist | Rewrite the Adapters introduction and closing text as a description of what exists |
| [R29](#r29) | should be fixed | Node, journal, delivery and replay | The message vocabulary table is out of date | Update the message table to the implemented sets and say modify is not supported |
| [R30](#r30) | should be fixed | Node, journal, delivery and replay | A restored command returns as an unknown delivery, not as a delivery check | Describe the two paths (held by the guard; left by a restart) separately |
| [R31](#r31) | should be fixed | Node, journal, delivery and replay | Shutdown sends no order commands, cancels included | State that shutdown does not dispatch orders, and that an operator should confirm cancels before stopping |
| [R32](#r32) | should be fixed | Node, journal, delivery and replay | Commands beyond the dispatcher's capacity are never sent | Document dispatch capacity and its overflow outcome |
| [R33](#r33) | should be fixed | Node, journal, delivery and replay | Runner stop reasons are not documented, including a failed Start or Stop turn | List the stop reasons and the recovery for each |
| [R34](#r34) | should be fixed | Node, journal, delivery and replay | Turn selection is missing send results and continuation work | Document the full selection order and the held-back rule |
| [R35](#r35) | should be fixed | Node, journal, delivery and replay | A stuck publication raises no coded delivery fault | Say it is an operator alert hook only (or wire a fault input) |
| [R36](#r36) | should be fixed | Node, journal, delivery and replay | CI rules table and the text under it are stale | Update the CI table to the checks that run today |
| [R37](#r37) | should be fixed | Crates, status and order of work | "What is planned" lists as future work what main already has | Reduce "What is planned" to what main lacks |
| [R38](#r38) | should be fixed | Crates, status and order of work | The dependency sketch does not match the crates | Redraw the dependency sketch from the manifests |
| [R39](#r39) | should be fixed | Crates, status and order of work | Part of the stated dependency direction is not checked in CI | Add component-to-engine rules to the dependency policy |
| [R40](#r40) | should be fixed | Crates, status and order of work | The migration table describes finished work as still to do | Replace the migration table with what changed, or point to the changelog |
| [R41](#r41) | should be fixed | Data, strategy, risk and controls | Data configuration rows have wrong keys and rules | Align the data rows with the settings schema |
| [R42](#r42) | should be fixed | Data, strategy, risk and controls | Risk configuration rows miss required settings and one rule | Align the risk rows, including usage windows |
| [R43](#r43) | should be fixed | Data, strategy, risk and controls | Strategy configuration differs from the table | Align the strategy rows; check registrations against composed strategies |
| [R44](#r44) | should be fixed | Data, strategy, risk and controls | Controls findings and last-run tracking cover detectors only | Describe which conditions produce findings and which only holds |
| [R45](#r45) | should be fixed | Data, strategy, risk and controls | Test evidence is whatever the manifest says | Say that test evidence is declared by the manifest and not verified |
| [R46](#r46) | should be fixed | Data, strategy, risk and controls | An unmarked instrument at admission is halted without the reduce-only request | Request reduce-only at admission or narrow the statement |
| [R47](#r47) | should be fixed | Data, strategy, risk and controls | A strategy can only prove a reduction of its own attributed position | Document that reduction needs the strategy's own fills |
| [R48](#r48) | should be fixed | Data, strategy, risk and controls | Releasing the startup hold needs a usable reference for every streamed instrument | Document the rule, or limit it to instruments that have a reference configured |
| [R49](#r49) | should be fixed | Data, strategy, risk and controls | Breach, overdue-fee, kill and audit-log holds are missing from the hold contract | Add hold reasons and their release paths to the Controls section |
| [R50](#r50) | should be fixed | Data, strategy, risk and controls | A proven reduction needs no reference price at either controls check | State the exemption for proven reductions |
| [R51](#r51) | should be fixed | Data, strategy, risk and controls | Bar stream rules that cause halts are only in the crate README | Add these three rules to the data section |
| [R52](#r52) | should be fixed | Data, strategy, risk and controls | Refusal and reason names differ from the code | List the actual stable codes |
| [R53](#r53) | should be fixed | Data, strategy, risk and controls | Risk emits no reservation-change fact | Remove the claim or publish reservation changes |
| [R54](#r54) | should be fixed | Execution, portfolio and turn order | Strategies are not told of fills, and order facts reach them only in a later turn | Correct what a strategy is told about orders and fills, and when |
| [R55](#r55) | should be fixed | Execution, portfolio and turn order | The strategy runs before controls' detectors see the same fact | Correct the turn-phase order for strategy and detectors |
| [R56](#r56) | should be fixed | Execution, portfolio and turn order | The final barrier does not revalidate risk | Correct the final-barrier description |
| [R57](#r57) | should be fixed | Execution, portfolio and turn order | Accounting capacity and arithmetic failures are reported as invariant_violation | Map accounting errors to capacity and arithmetic codes |
| [R58](#r58) | should be fixed | Execution, portfolio and turn order | A bound source's confirmation is trusted, even after execution has let the order go | Document the confirmation input and its trust boundary |
| [R59](#r59) | should be fixed | Execution, portfolio and turn order | Configuration reference does not match the implemented settings | Replace the execution and portfolio rows with the implemented settings |
| [R60](#r60) | should be fixed | Proof and base types | The simulator does not hold orders to their session in a backtest | State, or enforce, which session and occurrence the simulator checks |
| [R61](#r61) | should be fixed | Proof and base types | Closing-auction fills are not capped by volume | Document that auction fills ignore participation and that liquidity is shared |
| [R62](#r62) | should be fixed | Proof and base types | Latency delays only reports, never the order's arrival or its outcome | Say that backtest latency does not delay order entry |
| [R63](#r63) | should be fixed | Proof and base types | Tie rule between simultaneous events is not source tag order, and the manifest does not record it | Correct the backtest merge rule and the open question |
| [R64](#r64) | should be fixed | Proof and base types | The driver acts as operator, and the run has limits the document omits | Document the backtest's start-up gates and limits in the architecture |
| [R65](#r65) | should be fixed | Proof and base types | There is no `backtest` command-line tool | Name the real report and verify entry points |
| [R66](#r66) | should be fixed | Proof and base types | Fault scripts are not part of the run's settings | Say that fault scripts are code-only |
| [R67](#r67) | should be fixed | Proof and base types | Scripted-fault table: `Late` is missing and `Delay` does not delay results | Bring the fault-action table in line with `Action` |
| [R68](#r68) | should be fixed | Proof and base types | `Behaviour` declares no cutoffs | Remove cutoffs from the Behaviour description or add them |
| [R69](#r69) | should be fixed | Proof and base types | Fees are one schedule per venue, not per instrument class | Correct the fee schedule description |
| [R70](#r70) | should be fixed | Proof and base types | `Book::apply` does not exist; `Order::apply` takes no fill | Describe the fill path as NewExecution::apply and FillBook |
| [R71](#r71) | should be fixed | Proof and base types | No adapter records the venue's rejection text | Drop or implement recording of the venue's rejection text |
| [R72](#r72) | should be fixed | Proof and base types | Open-lot capacity is decided but listed as open | Replace the lot-capacity open question with the rule |
| [R73](#r73) | should be fixed | Adapters | No program wires the adapters | State what the user's composition root must wire, or ship a reference composition over the production chain |
| [R74](#r74) | should be fixed | Adapters | Result mapping: wrong outcome name, and conflict and unauthorised are missing | Align the result mapping table with `result.rs` |
| [R75](#r75) | should be fixed | Adapters | Absence proof is declared by the node's operator, not by the connector | Document who declares venue behaviour and the start-up agreement check |
| [R76](#r76) | should be fixed | Adapters | What a query does not tell the node is not documented | Add query limits and failure behaviour to the section |
| [R77](#r77) | should be fixed | Adapters | Broker facts: no fee or commission path, and the translation is the user's | Document the translation duty and the missing fee path |
| [R78](#r78) | should be fixed | Adapters | The data client asks for daily bars only | Limit the data client text to daily bars |
| [R79](#r79) | should be fixed | Adapters | Data faults are not journalled, and `deadline` is missing from the table | Document `DataFault`, its consumption and `data_client.deadline` |
| [R80](#r80) | should be fixed | Adapters | Configuration tables of the connector link are incomplete | Complete the connector tables or point to the configuration reference |
| [R81](#r81) | should be fixed | Adapters | Store and projection configuration and migrations do not exist as written | Describe the real storage setup (settings, migrations, roles) |
| [R82](#r82) | should be fixed | Adapters | The PostgreSQL adapters are built without TLS | Enable TLS for the PostgreSQL adapters and refuse remote plaintext, or state that it is the user's job |
| [R83](#r83) | should be fixed | Adapters | The notifier honours proxy environment variables | Disable proxies in notify-http |
| [R84](#r84) | should be fixed | Adapters | Security table names mechanisms that are not supported | Correct the security table and decision 4 |
| [R85](#r85) | should be fixed | Adapters | Notices: nothing delivers them, and there is no lag metric or token setting | Document the delivery loop the user must run, and `notify.token_file` |
| [R86](#r86) | should be fixed | Adapters | Approval settings and replay limits are missing | Add approval settings, replay behaviour and the broker permission requirement |
| [R87](#r87) | should be fixed | Adapters | Audit chain check: the running monitor checks only the last row | State that the full chain check must be scheduled |
| [R88](#r88) | should be fixed | Adapters | Closing prices reach strategy callbacks | State that strategies see reference-only bars and must skip them |
| [R113](#r113) | should be fixed | Data, strategy, risk and controls | A reference that is only unusable requests no data hold | Request a hold for an unusable required reference, or narrow the failure table |
| [R114](#r114) | should be fixed | Data, strategy, risk and controls | Risk's state and arithmetic failures are reported as capacity, and only withdraw an approval | Give risk failures their own codes and roll back a failed approval recheck |
| [R115](#r115) | should be fixed | Data, strategy, risk and controls | Evidence for an order decision names no order and drops the hold reason | Record the order and the cause in controls evidence |
| [R116](#r116) | should be fixed | Execution, portfolio and turn order | A command reported as not sent is recorded as unknown and halts the account | Say how `NotSent` and a read-only client end in the node, or release what was provably unsent |
| [R117](#r117) | should be fixed | Adapters | `session.timeout` bounds only the Logon, not a silent connector | Document what each liveness setting bounds |
| [R118](#r118) | should be fixed | Adapters | The liveness link's access rules are not in the architecture | Add the liveness link to the security table |
| [R89](#r89) | note | Node, journal, delivery and replay | "validators" appears as an engine stage but the production chain has none | Say validators is an optional hook, or drop it from the chain diagram |
| [R90](#r90) | note | Node, journal, delivery and replay | Ports table and diagram omit ports and misplace venue facts | Add the query and inbound ports to the table and correct the diagram label |
| [R91](#r91) | note | Node, journal, delivery and replay | The runner never projects input records for audit | Remove the sentence or limit it to a caller of the journal port |
| [R92](#r92) | note | Node, journal, delivery and replay | Timer lateness and scheduler settings differ in detail | Correct the wording and document `timer_late_after` |
| [R93](#r93) | note | Node, journal, delivery and replay | journal-postgres start-up requirements and limits are not stated here | Add the operating requirements, or link the crate README from this section |
| [R94](#r94) | note | Node, journal, delivery and replay | Smaller stale wording: bounded portfolio, planned inbox, replay acceptance tests | Remove planned wording for what exists |
| [R95](#r95) | note | Node, journal, delivery and replay | Restore details a maintainer needs are not stated | Document snapshot fallback and the canonical-form rule |
| [R96](#r96) | note | Node, journal, delivery and replay | The commit and send waits are not measured | Reword as intent or add the measurement |
| [R97](#r97) | note | Crates, status and order of work | venue-contract is classified as pure, not as an adapter or tool | Correct the classification statement for venue-contract |
| [R98](#r98) | note | Crates, status and order of work | One open kernel question already has its first measurement | Update the state-copy question |
| [R99](#r99) | note | Crates, status and order of work | Pull-request wording left in the text | Remove change-relative sentences |
| [R100](#r100) | note | Crates, status and order of work | "None becomes a decision-kernel dependency" is not enforced for session and venue-access | Add dependents rules for session and venue-access, or reword |
| [R101](#r101) | note | Data, strategy, risk and controls | Small mismatches | Tidy small engine-section details |
| [R102](#r102) | note | Execution, portfolio and turn order | Some refusal codes differ from the listed ones | Align the code lists |
| [R103](#r103) | note | Execution, portfolio and turn order | Small cash differences are not listed while a fee waits | State the waiting-fee exclusion in the architecture |
| [R104](#r104) | note | Execution, portfolio and turn order | An unknown result of sending never asks for a halt | Reword the reclaimed-order rule for results of sending |
| [R105](#r105) | note | Proof and base types | Names in the simulator and contract descriptions differ | Correct simulator and harness names |
| [R106](#r106) | note | Proof and base types | Simulator refusals and failure handling are only in the crate README | Add simulator refusal codes and stop behaviour |
| [R107](#r107) | note | Proof and base types | Example strategies: smaller statements | Correct the example-strategy statements |
| [R108](#r108) | note | Proof and base types | Instrument-change open question is partly answered | Close or narrow the instrument-change open question |
| [R109](#r109) | note | Adapters | Small inaccuracies | Correct wording in the Adapters section |
| [R110](#r110) | note | Adapters | Smaller undocumented behaviour | Add these limits where each adapter is described |
| [R111](#r111) | note | Outside the document | node-runtime README: the wrong hold after `Stop` | Correct the Stop description in the node-runtime README |
| [R112](#r112) | note | Outside the document | node README: reconciliation described as not built | Correct the failed-turn section of the node README |
| [R119](#r119) | note | Data, strategy, risk and controls | An instrument not yet observed is halted although its session is closed | Treat a closed session without an observation as closed, or say that it halts |
| [R120](#r120) | note | Node, journal, delivery and replay | No snapshot is taken unless the caller asks or a shutdown drains in time | Say when snapshots are taken and what a crash replays |

## How to read this record

- **Severity.** *Blocks v0.2.0*: the document would lead a user or maintainer to a wrong belief about safety, money, orders, recovery or a public contract, or main breaks a stated guarantee. *Should be fixed*: materially wrong or missing, but not dangerous. *Note*: wording, stale detail or a small omission.
- **Two directions.** "Document not held by code" is a statement of the document that main does not hold. "Behaviour not in the document" is something main does that the document does not say.
- **Paths and lines** are those of the reviewed commit. A code path that starts with a crate name is under `rust/crates/`. A bare `:123` or "lines 12-14" refers to `docs/architecture.md`.
- **Proposed item** is the title of a follow-up issue. Where a finding can be closed either by changing the code or by changing the text, the choice is left to that item.
- **Method.** The document was compared section by section, in both directions, by reading and searching the code. The findings were not reproduced by running the node: unless a finding says otherwise, its evidence is the code at the cited lines. The document's lists of tests were not matched against the test files, nor its slice tables row by row; each area's "Not checked" below says what else was left out.

## Blocks v0.2.0

### R1

**An ingress gap places no hold: sending resumes after the IngressGap turn**

- Direction: document not held by code
- Document: docs/architecture.md:239-244 "A source that cannot pause must report a gap on resumption ... Separate reserved ingress slots carry a coalesced gap fault"
- Code: `rust/crates/node/src/turn.rs:627` (the node asks for no hold on `LifecycleInput::IngressGap`); `rust/crates/node/src/production/trading.rs:54` (data ignores it); `rust/crates/node/src/production/controls.rs:145` (controls ignores it); execution and portfolio fall through their catch-all arms. The turn has no effect. Once it commits, `Runner::sending_blocked` is false again. No hold, notice, data defect or reconciliation follows lost deliveries, venue facts included. The literal latch statement (line 241-242) holds. (Sequence gaps seen by the data engine do ask for a hold; that is a different path.) Later lines also claim a gap requests a hold (597) and starts reconciliation (about 2240).
- Proposed item: Decide and implement what an ingress gap restricts, or document that it only blocks sending until recorded
- Also, a broker gap starts no reconciliation, and a broker outage does not stop trading:
  - Document: docs/architecture.md:2240-2243 "the bridge raises its gap latch (`IngressGap`) and execution's reconciliation runs when the link returns ... If the message broker is down, the node does not trade"
  - Code: the `IngressGap` turn places no hold (rust/crates/node/src/turn.rs:627-631) and the production data and execution handlers ignore it (rust/crates/node/src/production/trading.rs:54 and the lifecycle arms of `execution`). Sending is blocked only until that turn is committed (rust/crates/node-runtime/src/runner.rs:327-340). Orders go over HTTP, independent of the broker, and `facts-nats` only reports the loss (rust/crates/facts-nats/src/nats.rs:180-192). Nothing in the node starts a venue query on a gap.

### R2

**A suspended timer cannot be rearmed, so the fault hold can never be released**

- Direction: document not held by code
- Document: docs/architecture.md:233-235 "suspends that timer generation ... rearming requires a later reconciliation input"
- Code: no input rearms a timer. `Timers::rearm` (`rust/crates/timers/src/heap.rs:290`) has no caller in `node`, `node-runtime` or any engine. `schedule` and `cancel` refuse a suspended timer (`heap.rs:222,246`), which the node records as an ordinary rejection (`rust/crates/node/src/turn.rs:695`). Releasing a fault hold requires that no timer is suspended (`rust/crates/node/src/production/controls.rs:342`). Suspension is saved in snapshots and reproduced by replay. So one failed timer turn (`turn.rs:585`) leaves the node halted for the life of the journal stream. If the suspended timer is the data engine's, its staleness and missing-bar timer also stops.
- Proposed item: Add a way to rearm suspended timers (or clear them on reconciliation) and test releasing the hold after a failed timer turn

### R3

**No input retries a NotApplied input**

- Direction: document not held by code
- Document: docs/architecture.md:231-232 "This also covers a fill that cannot be booked. Only a later, explicit reconciliation input may retry it"
- Code: no input type retries a recorded input (`rust/crates/node/src/message.rs:229`, `Input`; `:188`, `LifecycleInput`). The receipt of a NotApplied turn is stored, so a redelivery is acknowledged as already recorded and never applied (`rust/crates/journal-postgres/src/append.rs`). Report rows of executions are compared, not booked (`rust/crates/node/src/production/trading.rs`, fills are booked only for `VenueFact::Execution`). A fill is booked later only if the venue side sends it again under a new delivery identity.
- Proposed item: Document how a NotApplied fill is recovered (or add the retry path)

### R4

**Holds are released by an operator command, not through the approvals port**

- Direction: document not held by code
- Document: docs/architecture.md:179-180 "an operator releases it through the approvals port"
- Code: release is `Input::Operator` with `OperatorCommand::ReleaseHold` (`rust/crates/node/src/production/controls.rs:255`; `rust/crates/backtest/src/run.rs:303`). An `Approval` input only decides approval requests. `approval-http` sends no release, and no adapter crate produces operator inputs, so a user must write that path to lift the start-up hold.
- Proposed item: Name the operator-command path for hold release and say that no shipped adapter provides it

### R5

**Bare Bar, Quote and Trade inputs are rejected by the production chain**

- Direction: document not held by code
- Document: docs/architecture.md:284 "Input: market data | `Bar`, `Quote`, `Trade` using `market-data`"
- Code: `rust/crates/node/src/production/trading.rs:44` rejects all three with `invalid_input`. The data engine admits only `MarketData::Observation` and `MarketData::Recovery` (`rust/crates/node/src/message.rs:72`), which the table does not list. An adapter written from the table has every record refused.
- Proposed item: Document Observation and Recovery as the market-data inputs

### R6

**The status text says most of the node is not built**

- Direction: document not held by code
- Document: docs/architecture.md:2543-2553 "There is no node, bus, cache, journal or engine chain yet."
- Code: rust/crates holds 38 crates, among them node, bus, cache, journal, node-runtime, data-engine, strategy-engine, risk-engine, controls-engine, execution-engine, portfolio-engine, sim-venue, backtest and journal-postgres. rust/crates/node/src/production.rs composes the six engines. The table lists 8 crates. (The v0.1.0 column holds: the tag contains money, session and session-uds.) The opening statement at line 8 ("Most of the node is not built yet") points readers to this table.
- Proposed item: Rewrite "What exists today" from the workspace
- Also, opening status says most of the node is not built:
  - Document: docs/architecture.md:9-11 "Most of the node is **not built yet**"; also 193-194 "It adds no running node"
  - Code: `rust/crates/` has `node`, `node-runtime`, `bus`, `cache`, `journal`, `journal-postgres` and all six engine crates. Line 10 sends the reader to "Order of work", which says (line 2553) there is no node, bus, cache, journal or engine chain.

### R7

**A changed manifest is presented as needing a "halted migration", but no migration exists**

- Direction: document not held by code
- Document: docs/architecture.md:719-721 "How should a live node load new instrument definitions, calendars or configuration without invalidating replay? The initial implementation requires explicit halted migration." (the same wording is at lines 569 and 576; line 418 says only that resume is refused)
- Code: rust/crates/node-runtime/src/restore.rs refuses any manifest that differs from the stored one (`ReplaySetupError::Manifest`). rust/crates/journal-postgres/README.md: a reopen needs exactly the same encoded manifest. No code carries state (positions, lots, execution ledger, orders) from one manifest or stream to another; a book is constructed from opening cash only (rust/crates/portfolio-engine/src/settings.rs, `Book::new(scope, limits, opening)`). rust/crates/node/README.md says replacing a calendar needs a restart and a new manifest, and a calendar's end of coverage halts the node.
- Proposed item: State that configuration, calendar and instrument changes have no supported state migration, and what an operator does when coverage ends

### R8

**Data holds never clear by themselves; the document says freshness holds do**

- Direction: document not held by code
- Document: docs/architecture.md:1145-1146 "Ordinary freshness holds clear on eligible data or on a recorded reevaluation..." (also :179)
- Code: rust/crates/node/src/data.rs:64-67 asks every data hold as a halt with a fault reason; rust/crates/node/src/production/controls.rs:457-470 turns it into `Reason::Finding` on the holds control with `ReleaseRule::Operator`. `release_condition` has no caller outside controls-engine. One stale quote halts the instrument until an operator releases it.
- Proposed item: Say that data holds are operator-released halts, or implement condition release for freshness holds

### R9

**An operator release names source, scope and reason, not a hold id**

- Direction: document not held by code
- Document: docs/architecture.md:1143 "A release names the exact hold id/generation; it cannot clear unrelated holds"
- Code: rust/crates/node/src/message.rs:160-166 `ReleaseHold { source, scope, reason }`; rust/crates/node/src/production/controls.rs:256-269 looks up whatever hold has that key now. A late or repeated release command can remove a newer hold with the same key. The id protection exists only inside controls-engine (hold.rs, `HoldId`).
- Proposed item: Carry the hold id in the operator release command, or document that a release names the key

### R10

**Recovery prerequisites for releasing holds are mostly not checked**

- Direction: document not held by code
- Document: docs/architecture.md:1148-1153 "Conflicts, gaps without recovery evidence, unknown commands... require explicit recovery evidence and operator release"; "requires resolution of every relevant `NotApplied` input and suspended timer"
- Code: rust/crates/controls-engine/src/state.rs, `release_by_operator`: a `Reason::Finding` hold (every data gap or conflict hold, and engine fault holds) needs only the release role. rust/crates/node/src/production/controls.rs:345-347 records `InputsResolved` from the same boolean as `Reconciliation`; no failed input is tracked.
- Proposed item: State which releases are checked, or add the missing recovery checks

### R11

**No first controls barrier before the strategy**

- Direction: document not held by code
- Document: docs/architecture.md:1081-1083 "They run before strategy and again at finalization"; :920-922 "the first controls barrier supplies the current trading permission. Under a halt, new/modify intents are refused before risk"; :1130 "The first barrier reports permission per phase"
- Code: rust/crates/node/src/production.rs:495-505 `preventative` only arms detector timers. `ControlsState::permission` is called only by the dispatch guard (node/src/production/guard.rs:93). The strategy's `Trading` value uses node and strategy holds only (node/src/production/strategy.rs:53-64), so under an account or instrument halt the strategy sees `Open`, risk reserves and charges the rate and period windows, and controls refuses only at clearance. The checks at clearance and dispatch do run.
- Proposed item: Implement the first barrier or describe the barriers as they are
- Also, the first controls barrier does not check what the text lists:
  - Document: docs/architecture.md:1573-1575 "apply pending holds and check startup, session, calendar, calendar freshness and activation permission per phase/session ... Invoke subscribed strategies ... with this permission"
  - Code: `preventative` only arms detectors (`node/src/production.rs:495-505`). The permission a strategy gets reflects node and strategy holds only (`node/src/production/strategy.rs:53`). Session, calendar, approval, account and instrument checks happen at clearance and the final barrier.

### R12

**Risk refusals record neither the check nor the rule**

- Direction: document not held by code
- Document: docs/architecture.md:804 "Every refusal has a stable engine/rule code, scope, cause and relevant ids"; :1053 "An ordinary refused proposal emits the same evidence" as a breach report
- Code: rust/crates/node/src/production/trading.rs:234-238 drops `RuleRefusal.check` and `.rule` and publishes only `Code::RiskRefused` with strategy scope and client order id. Nobody can tell from the journal which limit refused an order.
- Proposed item: Record the risk check, rule id and measured values for a refused order

### R13

**Missing risk coverage does not stop startup**

- Direction: document not held by code
- Document: docs/architecture.md:964-965 "Every enabled account/instrument needs an explicit baseline policy; missing coverage prevents startup" (also :1640)
- Code: rust/crates/risk-engine/src/lib.rs says the coverage check "needs the node's composition"; `Policies::new` (policy.rs) and `Production::try_new` (node/src/production.rs:188-245) have none. An uncovered order is refused at run time (`instrument_not_allowed`), but an order covered only by a narrow rule (for example one strategy rule) passes with no node or account limit.
- Proposed item: Check policy coverage at startup, or document that any one covering rule admits an order

### R14

**No order modification, one venue and at most 16 books in the production chain**

- Direction: document not held by code
- Document: docs/architecture.md:925 "accepts place/modify/cancel intents"; :981 "including modifications"; :1030, :1037 "Initial modify support requires an atomic same-order replace; otherwise refuse `ModifyUnsupported`"; :1135 `PhaseChangeUnsupported`
- Code: the emitter accepts `Modify` (strategy-engine/src/emit.rs), then node/src/production/trading.rs:248-252 refuses every one with `unsupported_intent`. No modification is admitted or charged; neither `ModifyUnsupported` nor `PhaseChangeUnsupported` exists. The reservation operations `begin_modify`/`confirm_modify` exist but nothing in node calls them.
- Proposed item: State the production chain's limits: no modify, one venue, 16 books, a cancel guard that checks only staging and time
- Also, order modification is described but refused:
  - Document: docs/architecture.md:1219 and 1241 (modification metadata, identity); line 1713 "proven atomic same-order modifications only"
  - Code: `node/src/production/trading.rs:248` refuses every `Intent::Modify` as `unsupported_intent`; execution stages only place and cancel (`execution-engine/src/command.rs`). `node/README.md:171` says so; this document does not.
- Also, the production chain refuses strategy modifications and has other fixed limits the document does not state:
  - Document: not stated; searched for "unsupported_intent", "one venue", "TooManyVenues", "MAX_PRODUCTION", "16 books". The engine sections describe modify as working (for example lines 925-926 and 1037).
  - Code: rust/crates/node/src/production/trading.rs:247-252 rejects every `Intent::Modify` with `UnsupportedIntent`; rust/crates/node/src/production/guard.rs:165 refuses a modify command; rust/crates/node/src/production.rs:46 and :149 allow at most 16 books and one venue. rust/crates/node/README.md states these, and that a risk refusal is published as `risk_refused` without the rule number.
- Also, production composition limits are not in the architecture:
  - Document: not stated in lines 1213-1766; searched for "one venue", "MAX_PRODUCTION"
  - Code: `node/src/production.rs:46,149`: one venue and at most 16 books (`node/README.md:170` has it). Cancel dispatch also does not check that a write-capable port is available (line 1255); `guard.rs` checks only that the command is staged and in time.

### R15

**The command TTL runs from the last risk decision, not from the proposal**

- Direction: document not held by code
- Document: docs/architecture.md:1126 "the earliest of intent deadline, proposal time plus command TTL, entry-interval end and venue cut-off"
- Code: rust/crates/controls-engine/src/barrier.rs, `clear`: `expires = order.decided_at() + command_ttl`; after an approval `decided_at` is the recheck turn (node/src/production/trading.rs, approval branch). Under `EachOrder` an order can be sent long after proposal time plus TTL, bounded by its own deadline.
- Proposed item: Say that the TTL restarts at the approval recheck, or measure it from the proposal

### R16

**The strategy chooses the client order id; the document does not say so**

- Direction: behaviour not in the document
- Document: docs/architecture.md:926-928 lists the proposal's fields without it; :1238-1241 (execution section) says risk keys on `(turn_id, intent_index)` and execution assigns the client order id
- Code: rust/crates/strategy-engine/src/emit.rs `Proposal.client_order_id`; risk-engine/src/check.rs `admit` keys the reservation by it; node/src/production/trading.rs:241-243 rejects an id still reserved as `order_contradiction`.
- Proposed item: Document the strategy's duty to supply unique client order ids, and the refusals for reuse
- Also, client order ids are chosen by the strategy; there is no intent-identity binding:
  - Document: docs/architecture.md:1238-1240 "risk keys the reservation by the deterministic intent identity `(turn_id, intent_index)`. Execution binds that identity to one client order id ... and emits the binding fact"
  - Code: the proposal already carries `client_order_id` and reservations are keyed by it (`node/src/production/guard.rs:72`); the strategy builds it (`example-strategies/src/common.rs:110`). `grep -rn intent_index */src` is empty.

### R17

**The engines are described as an unbuilt design**

- Direction: document not held by code
- Document: docs/architecture.md:767-769 "It is a design, not an available API... Names below describe proposed engine-owned types"; :1622 "initial schema requirements, not implemented settings"; planned wording at :862-867 (extend the calendar with expected bars), :1115 (phase records), :1134 (orders must carry phase), :1177 (additive lifecycle transition); :667-670 marks the four crates "[later]"
- Code: rust/crates/{data,strategy,risk,controls}-engine and node/src/production implement them; CHANGELOG.md lists changes to them.
- Proposed item: Rewrite the Engines section in present tense, marking what is still missing
- Also, status wording says the engines are only a design:
  - Document: docs/architecture.md:1764 "This design changes no code ... not tests claimed to exist or pass for these engines today" (also 767-769, 1622); slice table 1738-1762 has no status
  - Code: `execution-engine`, `portfolio-engine` and the other engine crates exist with tests.
- Also, real engines are still described as later, and the slices as unfiled proposals:
  - Document: docs/architecture.md:616 "Engines, added later", 634-636 "Until real engines exist", 727-763 "These are proposed issue scopes ... they are not filed issues" and "Small test engines ... stand in for the later engine crates"
  - Code: the six engine crates and rust/crates/node/src/production.rs exist; each slice N1 to N22 has its crate or feature on main (including node-runtime's Bridge and Dispatcher, journal-postgres snapshots and delivery projection, and the turn benchmarks).

### R18

**The start-up and fault holds can be released without a completed order report**

- Direction: document not held by code
- Document: docs/architecture.md:1281 "Startup reconciles before releasing its hold. Incremental comparison uses a fixed cursor and pauses activation until complete" (also line 1151, "complete order/position/cash reconciliation")
- Code: `node/src/production/controls.rs:87` `reconciled()` needs an agreement of the books and no order with an unknown outcome. Execution's report result is ignored (`controls.rs:215`). The books count order rows without comparing them (`node/src/accounting.rs`, `account_row`). Execution drops order and execution rows beyond `execution.capacity.report_rows` and ends `Incomplete`, with no hold of its own (`execution-engine/src/state/report.rs:139`). The books have a separate capacity and can still agree. A release is also possible while execution's multi-turn comparison is still pending; nothing pauses it. So an unknown venue order in a dropped or not-yet-compared row does not stop the release.
- Proposed item: Require execution's own report to agree before the start-up or fault hold is released

### R19

**Operator cancel and reconcile are not checked against principal roles**

- Direction: document not held by code
- Document: docs/architecture.md:1657 "roles (approve order, activate, release hold, halt/cancel, attest accounting evidence); no unauthenticated fallback"
- Code: `node/src/production/trading.rs:335-338` runs `Cancel` and `Reconcile` for any principal tag; controls does nothing with them (`node/src/production/controls.rs:282`). `Role::HaltCancel` is checked only for halts and kills (`controls-engine/src/state.rs:631`). `grep -rn AttestAccounting */src` shows only the definition and settings mapping, so that role is never checked either. `ExecutionState::cancel` expects the composition to authorise a `None` requester first.
- Proposed item: Check the halt/cancel role for operator cancel and reconcile, and enforce or remove attest_accounting

### R20

**No retry of an unseen command; an idempotent-only venue gets silence**

- Direction: document not held by code
- Document: docs/architecture.md:1247-1252 "An authoritative not-found result permits retry only when ... Retry needs a new journalled clearance/disposition ..., retains the original id and payload"
- Code: nothing stages a resend. `execution-engine/src/state/recovery.rs:141-170` `not_found` returns `Retry::Resend` and records no refusal for it; the node discards the value and calls `absent` (`node/src/production/trading.rs:354`). With `duplicate_send: idempotent` and `absence_is_final: false`, a not-found answer changes and reports nothing. With `absence_is_final: true`, `absent` (`recovery.rs:87`) instead closes a place as `NeverSent`, releasing its reservation, and treats a cancel as refused. The document does not state this (searched "absence", "NeverSent", "not found"). The execution-engine README says staging a resend "is not here yet".
- Proposed item: State that resend is not implemented, document the NeverSent settlement, and surface an unactioned Resend

### R21

**No periodic or start-up reconciliation and no report timeout**

- Direction: document not held by code
- Document: docs/architecture.md:1664 "`execution.reconcile_interval`, `reconcile_timeout` | Positive durations for periodic reconciliation and incomplete-report/query timeout | Required"; line 1511 "mark `ReportUnaligned` and request a fresh report"
- Code: neither setting exists (`execution-engine/src/settings.rs:17`; unknown keys are refused). A report starts only from `OperatorCommand::Reconcile` (`node/src/production/trading.rs:338`). A report that never ends stays staged until another is requested, and no new one is requested after an unaligned result. The age timer exists only after a first agreement.
- Proposed item: Document reconciliation as operator-driven with no timeout, or implement the two settings

### R22

**The dispatch guard does not do what the text says about revisions and re-checking**

- Direction: document not held by code
- Document: docs/architecture.md:1267-1269 "Any relevant book, risk, data or permission revision change makes clearance stale, even if it might pass again. It must return as a new input for risk and controls to recheck"
- Code: `node/src/production/guard.rs:68-100`. "Data revision" is only the instrument definition revision: a new price does not make a place stale (the reference only has to be usable), and risk's checks such as the collar are not run again. "Risk" is the reservation generation and rule version. A held command is not rechecked: execution records it as never sent, the order closes and the reservation is released (`trading.rs:390`, `node/README.md:395-398`). A port's `NotSent` is recorded as an unknown outcome, not as unsent (`node/README.md:400-402`).
- Proposed item: Correct the dispatch guard description (what goes stale, and held means closed)

### R23

**Base types are described as not yet in the code**

- Direction: document not held by code
- Document: docs/architecture.md:2578-2580 "**None of these changes is in the code yet.** v0.1.0 contains `money`, `session` and `session-uds` only"
- Code: rust/crates/ids/src/lib.rs, rust/crates/clock/src/lib.rs, rust/crates/instruments/src/spec.rs, rust/crates/market-data/src/lib.rs, rust/crates/money/src/fixed.rs, rust/crates/orders/src/ledger.rs: all of the section exists on main. The sentence about what v0.1.0 contains can stay.
- Proposed item: Rewrite the Base types introduction to say what main holds

### R24

**Proof section says its crates and types do not exist**

- Direction: document not held by code
- Document: docs/architecture.md:1769-1771 "it is a design, not an available API; the crates and types it names do not exist yet"; the same framing at :1867-1873 ("Today ... no port carries it"), :2001-2002 ("if E21/E23 do not already export one"), :2068-2069 ("This design changes no code")
- Code: rust/crates/{sim-venue,venue-contract,backtest,example-strategies}; rust/crates/node-runtime/src/queries.rs (`VenueQueries`); CHANGELOG.md [Unreleased]
- Proposed item: Turn the Proof section from a plan into a description of what main holds

### R25

**No node refuses to start over a venue's client order id limit**

- Direction: document not held by code
- Document: docs/architecture.md:2634-2635 "An adapter states its venue's limit, and a node whose id generator can exceed it refuses to start."
- Code: No such setting or check: `grep -rniE "id_limit|max_client|client_order_id_(len|limit|max)|id generator|order_id_len" --include=*.rs rust/crates` is empty. The only limit is the 36 bytes of `ids::ClientOrderId` (rust/crates/ids/src/lib.rs).
- Proposed item: Implement the venue client-order-id limit gate or mark it as planned

### R26

**The query client marks a report complete although it reports no positions and no cash**

- Direction: behaviour not in the document (and main breaks the reconciliation guarantee)
- Document: docs/architecture.md:2181 "Its two forms (order by command id; open orders and recent executions since a cutoff)"; not stated that positions and cash are never reported.
- Code: `QueryClient` reads only `open-orders`, `executions` and `orders/by-client-id` (rust/crates/connector-client/src/query_client/answer.rs:162-212) and sends `ReconciliationEnd { complete: true }` when no row was left out (answer.rs:211). `node::account_end` takes that one flag as completeness of positions, cash and executions (rust/crates/node/src/accounting.rs:100-111), and in a complete report a missing row means zero (rust/crates/portfolio/src/reconcile.rs:19). `connector-wire` defines `/v1/positions` and `/v1/account`, but no client calls them. Consequence: a funded or non-flat book always differs, so the start-up and fault holds cannot be released through this client; an empty book would agree with a broker account that holds positions. Adding rows beside the client does not work, because the end marker's row count would no longer match.
- Proposed item: QueryClient must read positions and cash, or must not declare them complete
- Also, a venue report has one completeness flag, not three:
  - Document: docs/architecture.md:1505 "separate completion of positions, cash and execution window"
  - Code: `node/src/accounting.rs:103` `account_end` sets all three from the single `complete` of `VenueFact::ReconciliationEnd`. Also, execution compares rows with the state of the comparing turn, not as of the cutoff (execution-engine README).

### R27

**A lost connector session after start-up places no hold**

- Direction: document not held by code
- Document: docs/architecture.md:2232 "A lost session is a fact the engines turn into a hold"
- Code: the production chain only records the start-up prerequisite `SessionUsable` (rust/crates/node/src/production/controls.rs:110-116). Execution ignores `SessionStatus` (rust/crates/node/src/production/trading.rs:387). `session_usable` is read only when the start-up hold is released (rust/crates/controls-engine/src/gate.rs). After release, `connected: false` changes nothing that restricts trading.
- Proposed item: Place a hold when the venue session is lost, or document that it does not

### R28

**The section says the adapters do not exist**

- Direction: document not held by code
- Document: docs/architecture.md:2075-2077 "it is a design, not an available API; the crates and types it names do not exist yet, and nothing here ... changes ... a storage schema"; also :2521-2522 "This design changes no code ... not tests claimed to exist", and "(new)" in the slice table.
- Code: all named crates except `ibkr-gateway` and `ibkr-connector` are in rust/crates, with tests; `projections-postgres` adds three migrations (schema version 3) that its README calls a versioned public contract; CHANGELOG.md lists them under Unreleased.
- Proposed item: Rewrite the Adapters introduction and closing text as a description of what exists

## Should be fixed

### R29

**The message vocabulary table is out of date**

- Direction: both
- Document: docs/architecture.md:280-293 "Their initial variants are"
- Code: `rust/crates/node/src/message.rs`. Missing: `Input::Accounting` (fees and cash movements); venue fact `CommandNotFound` (:128); operator `Kill`; lifecycle `InputFault`, `ReportContinue`, `SweepContinue`; many facts (:444: breach, fee, movement, finding, evidence, approval, recheck failed, unplaced, venue query, book report and difference, report pending, sweep). The table lists a modify order command; a strategy's modify is refused with `unsupported_intent` (`rust/crates/node/src/production/trading.rs:247`) and the dispatch guard refuses a modify command.
- Proposed item: Update the message table to the implemented sets and say modify is not supported

### R30

**A restored command returns as an unknown delivery, not as a delivery check**

- Direction: document not held by code
- Document: docs/architecture.md:504-506 "A delayed or restored command whose proof is stale returns as a delivery-check input"
- Code: a command left by an earlier process is never given to the guard. It returns as `LifecycleInput::DeliveryFailed` with `delivery_unknown` (`rust/crates/node-runtime/src/dispatch.rs:388`), execution records the outcome as unknown, asks the venue and halts the account. `DeliveryCheck` is only for a command this process holds and has not sent.
- Proposed item: Describe the two paths (held by the guard; left by a restart) separately

### R31

**Shutdown sends no order commands, cancels included**

- Direction: behaviour not in the document
- Document: docs/architecture.md:270-274 "Drain eligible committed deliveries up to a configured deadline"
- Code: once `shutdown` starts, nothing is sent (`rust/crates/node-runtime/src/runner.rs:374`, `send_parts` requires the live phase); the `drain` closure gets only the journal. No order command is ever "eligible", so a committed cancel not yet dispatched stays owed and comes back after restart as an unknown outcome. Send results not yet taken are also not recorded.
- Proposed item: State that shutdown does not dispatch orders, and that an operator should confirm cancels before stopping

### R32

**Commands beyond the dispatcher's capacity are never sent**

- Direction: behaviour not in the document
- Document: not stated; searched for "capacity" in the delivery text (lines 482-510) and the capacity list (393-396)
- Code: `rust/crates/node-runtime/src/dispatch.rs:253`: when the send queue is full, further committed commands are not queued; each later returns as `DeliveryFailed` / `delivery_unknown`. The same capacity separately bounds commands awaiting a result. (Stated in `rust/crates/node-runtime/README.md`.)
- Proposed item: Document dispatch capacity and its overflow outcome

### R33

**Runner stop reasons are not documented, including a failed Start or Stop turn**

- Direction: behaviour not in the document
- Document: not stated; searched lines 253-275 and for "LifecycleNotApplied"
- Code: `rust/crates/node-runtime/src/runner.rs:94` (`Stop`): `Diverged`, `Unreadable`, `ReceiptConflict`, `Refused`, `Record`, `LifecycleNotApplied`, `Exhausted`. A stopped runner needs a restore. In particular a `Start` turn that is not applied stops the runner (`runner.rs:653`) and no external input is ever admitted.
- Proposed item: List the stop reasons and the recovery for each
- Also, errors and holds does not say that the runner can stop for good:
  - Document: docs/architecture.md:601-604 covers only an unavailable journal and a panic. Line 258 covers different contents or an unreadable store. Searched for "LifecycleNotApplied", "ReceiptConflict", "runner stops": the other stop causes are not stated.
  - Code: rust/crates/node-runtime/src/runner.rs:94-110 `Stop` has `Diverged`, `Unreadable`, `ReceiptConflict`, `Refused`, `Record`, `LifecycleNotApplied` and `Exhausted`. By contrast an unavailable or full store is retried with the same turn (runner.rs:582-584).

### R34

**Turn selection is missing send results and continuation work**

- Direction: behaviour not in the document
- Document: docs/architecture.md:534-536 "After reserved lifecycle/fault work, the runner samples time once and selects one due timer ... otherwise ... the oldest admitted external input"
- Code: `rust/crates/node-runtime/src/runner.rs:704-740`: after the gap and lifecycle slot come the dispatcher's send result, then engine continuation work (kill sweep, report comparison) alternating with timers and external inputs. After a continuation turn that is not applied, no continuation is admitted until another turn is applied (`runner.rs:648`), so a kill's sweep or a report comparison pauses.
- Proposed item: Document the full selection order and the held-back rule

### R35

**A stuck publication raises no coded delivery fault**

- Direction: document not held by code
- Document: docs/architecture.md:497-498 "A stuck publication blocks later records for that destination and raises a coded delivery fault"
- Code: `rust/crates/outbox/src/relay.rs:130,192`: the relay parks the row, stops at it and calls the user's alert hook with `StuckEvent`. Nothing turns this into a node input, fault code or hold; no other crate uses `StuckEvent`. The block covers every later row in the outbox table.
- Proposed item: Say it is an operator alert hook only (or wire a fault input)

### R36

**CI rules table and the text under it are stale**

- Direction: document not held by code
- Document: docs/architecture.md:105 "whole-turn test awaits the node", 109 "whole-turn benchmark awaits the node", 110 "determinism ... planned", 119-121 "the portfolio's unbounded collections ... Full-turn allocation and replay checks need the node and journal, which do not exist yet"
- Code: whole-turn allocation tests in `rust/crates/node/tests/`; applied and failed turn instruction counts in `rust/benches/turn.rs` and `rust/benches/benches/instructions.rs`; replay in `rust/crates/node-runtime/src/replay.rs` with tests in `rust/crates/node-runtime/tests/replay/`; portfolio storage is reserved and bounded (`rust/crates/portfolio/src/book.rs:178`). `CONTRIBUTING.md` already describes the whole-turn checks.
- Proposed item: Update the CI table to the checks that run today
- Also, says a whole turn is not yet proven allocation-free:
  - Document: docs/architecture.md:704-706 "they do not yet prove a whole node turn is allocation-free."
  - Code: rust/crates/node/tests/turn.rs:552-570 `a_turn_allocates_nothing_after_construction` requires zero allocations over 100 turns; rust/benches/turn.rs and rust/benches/baseline.rs gate applied, failed and state-copy instruction counts. (The claim holds for the test engines; CONTRIBUTING.md says so.) Lines 105-122 repeat the stale claim.

### R37

**"What is planned" lists as future work what main already has**

- Direction: document not held by code
- Document: docs/architecture.md:2555-2571 "Node: ... Engines: ... Proof ... Adapters: IBKR data and orders ..."
- Code: node, engines, simulated venue, venue-contract, backtest, both example strategies, journal-postgres, notify-http, approval-http and the audit log (projections-postgres) exist, as do clock and the connector clients. What is still absent: a broker gateway and connector in this repository (slice A14; only connector-client, connector-wire and ibkr-mapping exist), and the "Later" list.
- Proposed item: Reduce "What is planned" to what main lacks

### R38

**The dependency sketch does not match the crates**

- Direction: document not held by code
- Document: docs/architecture.md:645-682. The text allows extra "direct imports of other base value crates" (lines 647-649), so ids, money, contracts and market-data additions are not counted below.
- Code (each crate's Cargo.toml, normal dependencies):
  - controls-engine also depends on data-engine, portfolio-engine, strategy-engine, orders and timers. The portfolio-engine edge reaches a later engine for its `PortfolioChange` type (rust/crates/controls-engine/src/detector.rs:14), although lines 779-782 say cross-engine read contracts are declared by the consumer using base values.
  - execution-engine also depends on risk-engine and strategy-engine.
  - strategy-engine also depends on data-engine and portfolio, and has market-data only as a dev-dependency.
  - risk-engine also depends on portfolio and instruments.
  - data-engine also depends on timers.
  - journal does not depend on money or orders; its project dependencies are clock, ids and market-data.
  - node-runtime also depends on inbox, orders, contracts and ids.
  - portfolio also depends on clock.
  - inbox is marked "planned" and exists.
  - The sketch has no row for the adapter, proof and tool crates (sim-venue, venue-contract, backtest, example-strategies and the adapters). Some are described in later sections, but none of them is in this one picture.
- Proposed item: Redraw the dependency sketch from the manifests
- Also, stated dependencies of example-strategies, backtest, sim-venue and connector-client are incomplete:
  - Document: docs/architecture.md:1788-1797 ("example-strategies depends on the strategy interface only") and 2104-2105
  - Code: rust/crates/example-strategies/Cargo.toml: the default feature `tool` adds backtest, node, node-runtime, sim-venue and journal; without it the library still depends on data-engine. backtest depends on all the engines it composes; sim-venue also on contracts and portfolio; connector-client also on node, data-engine, journal, session, session-uds, timers, venue-contract and others.
- Also, crate dependency table and diagram are incomplete:
  - Document: docs/architecture.md:1788-1791 and :2584-2592
  - Code: Cargo.toml of each: `sim-venue` also uses `contracts`, `portfolio`; `backtest` also `controls-engine`, `data-engine`, `portfolio`, `portfolio-engine`, `risk-engine`, `strategy-engine`, `timers`, `orders` and more; `example-strategies` also `data-engine`, `contracts`, `ids`, `clock`, and by default (feature `tool`) `backtest`, `node`, `sim-venue`; `orders` also `instruments`; `portfolio` also `clock`. Also :1790 'only crate of the three that reads files': there are four, and the example tool reads and writes files.

### R39

**Part of the stated dependency direction is not checked in CI**

- Direction: document not held by code
- Document: docs/architecture.md:685-687 "Dependency-policy entries must classify every new crate and enforce that direction, including no component-to-engine/node edge and no engine-to-bus/node edge."
- Code: rust/dependency-policy.json `dependents` restricts only bus, inbox and node. That covers engine-to-bus, engine-to-node and component-to-node. Nothing refuses a component-to-engine edge such as journal -> risk-engine or bus -> data-engine: both ends are on the allow-list of rust/deny.toml and no cycle would stop it (scripts/check_decision_dependencies.py `check_direction`). Today no such edge exists. What does hold: every member must be classified, pure graphs are checked by cargo-deny, and the CI job `decision-rules` runs both and the script's tests.
- Proposed item: Add component-to-engine rules to the dependency policy

### R40

**The migration table describes finished work as still to do**

- Direction: document not held by code
- Document: docs/architecture.md:690-700 "Create independent bus, cache, timers and journal crates", "Later engine crates", "add bounded state-copy support when integrated", "replace growing storage with bounded startup storage ... documenting API changes when implemented"
- Code: all these crates exist; rust/crates/portfolio/src/book.rs has fixed `Limits`; the revision selection of the instruments row exists in data-engine (rust/crates/data-engine/src/state.rs). A user building from main finds no actual migration step here; CHANGELOG.md has them.
- Proposed item: Replace the migration table with what changed, or point to the changelog

### R41

**Data configuration rows have wrong keys and rules**

- Direction: document not held by code
- Document: docs/architecture.md:1631 `data.streams[].session`; :1633 `bar_grace` "Required for bars"
- Code: rust/crates/data-engine/src/settings.rs `StreamSettings`: there is no `session`; quotes and trades take `venue`, bars take `bar_schedule` (an id). `bar_grace` defaults to 0. Bounds keys are `min_price`, `max_price`, `max_quantity`; `baseline_sequence`, `generation`, `bar_interval` (a numeric identity) are separate keys.
- Proposed item: Align the data rows with the settings schema

### R42

**Risk configuration rows miss required settings and one rule**

- Direction: document not held by code / behaviour not in the document
- Document: docs/architecture.md:1640-1650; :1647 `collar_distance` "per instrument/reference"
- Code: rust/crates/risk-engine/src/config.rs: `risk.policy_version` is required and unlisted; each rule has `venue`/`account`/`strategy`/`instrument` scope fields and an `instruments` list; `collar_distance` is one value per rule; amounts are `{currency, scale, amount}` and an unlisted currency has zero capacity; `risk.capacity` is `reservations`, `positions`, `windows[{scope.., retention, entries}]`, and startup refuses a period or rate window not retained by a window of the rule's exact scope (policy.rs `Policies::new`).
- Proposed item: Align the risk rows, including usage windows

### R43

**Strategy configuration differs from the table**

- Direction: document not held by code / behaviour not in the document
- Document: docs/architecture.md:1638 "data/account-fact subscriptions"; :1639
- Code: rust/crates/strategy-engine/src/settings.rs: no subscriptions setting (observations are filtered by `instruments`, fees and movements by `accounts`); `closing_auction` (default false) is required for auction orders and is the cause of `UnsupportedIntent`; `capacity` is `state_bytes`, `pending`, `timers`, `emissions`, all above zero. `implementation` and `version` are never compared with the composed code: `Production::try_new` takes `(tag, strategy)` pairs and checks only their order, and a registration with no implementation silently never runs.
- Proposed item: Align the strategy rows; check registrations against composed strategies

### R44

**Controls findings and last-run tracking cover detectors only**

- Direction: document not held by code
- Document: docs/architecture.md:1075 "tracks last run/result and finding ids"; :1083-1088 "Detective controls consume... execution contradictions, overfills, reconciliation differences... A finding records control id... observed values and evidence references"
- Code: `record_run` has no caller outside controls-engine, so mandatory controls and risk rules have no last run. The only built-in detector is `cross_source_price`. Problems raised by data, execution and portfolio become holds under the holds control with no `FindingRecord` (node/src/production/controls.rs:457-470).
- Proposed item: Describe which conditions produce findings and which only holds

### R45

**Test evidence is whatever the manifest says**

- Direction: document not held by code
- Document: docs/architecture.md:1078 "This does not invent a passing test from a configuration boolean"
- Code: rust/crates/controls-engine/src/settings.rs `LastTestSettings { test, version, passed, at }` is accepted as written; only `passed` and the version match are checked (register.rs `has_passing_test`).
- Proposed item: Say that test evidence is declared by the manifest and not verified

### R46

**An unmarked instrument at admission is halted without the reduce-only request**

- Direction: document not held by code
- Document: docs/architecture.md:992-993 "Halt the unmarked instrument and request reduce-only for affected aggregate scopes"
- Code: node/src/production/trading.rs:229-237 and `halt_unmarked` request only the instrument halt. Reduce-only is requested only by the breach evaluation (node/src/emit.rs `excess`), which runs after data, fill, fee and movement facts. Increases are still refused.
- Proposed item: Request reduce-only at admission or narrow the statement

### R47

**A strategy can only prove a reduction of its own attributed position**

- Direction: document not held by code
- Document: docs/architecture.md:1017 "account and attributable strategy positions where scoped"
- Code: risk-engine/src/check.rs `reduces` always requires both the account and the strategy position, whether or not a strategy rule exists. Reconciled or unattributed holdings can never be reduced by a strategy under reduce-only.
- Proposed item: Document that reduction needs the strategy's own fills

### R48

**Releasing the startup hold needs a usable reference for every streamed instrument**

- Direction: behaviour not in the document
- Document: docs/architecture.md:1150-1152 "usable data/session state"; :1636 references "Required for every risk-valued instrument"
- Code: node/src/production/controls.rs:325-333: every instrument with a data stream must have a reference or be closed. One with no `data.references` entry is `NotConfigured`, so the startup hold can never be released.
- Proposed item: Document the rule, or limit it to instruments that have a reference configured

### R49

**Breach, overdue-fee, kill and audit-log holds are missing from the hold contract**

- Direction: behaviour not in the document
- Document: docs/architecture.md:1137-1143 (hold table); audit log is described at :2368 only; searched "breach hold" with no release rule found in this section
- Code: controls-engine/src/hold.rs `Reason::{Breach, FeeOverdue, Kill, AuditLog, TimerLate}` and state.rs `release_breach` (refused while anything of the rule is broken or unknown, including because a stream is closed), `release_overdue_fees`, `release_kill`. A plain operator release is refused for the first three.
- Proposed item: Add hold reasons and their release paths to the Controls section

### R50

**A proven reduction needs no reference price at either controls check**

- Direction: behaviour not in the document
- Document: docs/architecture.md:1081-1082 lists "eligible reference data" as a mandatory preventative control with no exception
- Code: controls-engine/src/barrier.rs `check`: `!subject.reduces_exposure && reference(..).is_err()`; the dispatch guard uses `permission`, which skips it only under a reduce-only hold.
- Proposed item: State the exemption for proven reductions

### R51

**Bar stream rules that cause halts are only in the crate README**

- Direction: behaviour not in the document
- Document: docs/architecture.md:874-883
- Code: data-engine/src/fresh.rs `bar_missed`, `overtakes`: a stream owes every expected bar of the calendar, so one starting partway through coverage is `MISSING_BAR` (and halted) at its first check; a bar overtaken by a later one can no longer be admitted. Also admit.rs `validate`: a record of any other generation is `OutOfOrder`, leaves that defect and requests a halt.
- Proposed item: Add these three rules to the data section

### R52

**Refusal and reason names differ from the code**

- Direction: document not held by code
- Document: docs/architecture.md:877 `MissingExpectedBar` (also :2127); :1202-1206 controls refusals; :838-841 data refusals
- Code: no `MissingExpectedBar` (data has `Defects::MISSING_BAR`, `Cause::MissingBar`). data-engine/src/record.rs also has `UnexpectedBar` and `StaleGeneration`. Controls has no `ReleasePrerequisite` (several `release_*` codes), `ControlUntested` (a startup error, `NoPassingTest`) or `PhaseChangeUnsupported`; `SourceDivergence`/`SourceMissing` are finding numbers; `reduce_only_held`, `unreconciled`, `stale_proof`, `activation_required` and others are unlisted (evidence.rs `DecisionCode`). Risk check codes are in check.rs and, see the finding on unrecorded risk rules, are not published.
- Proposed item: List the actual stable codes

### R53

**Risk emits no reservation-change fact**

- Direction: document not held by code
- Document: docs/architecture.md:959 "one `PassedOrder` and a reservation-change fact"; :790
- Code: `RiskState::admit` returns only `PassedOrder`; node/src/message.rs has no reservation fact.
- Proposed item: Remove the claim or publish reservation changes

### R54

**Strategies are not told of fills, and order facts reach them only in a later turn**

- Direction: document not held by code
- Document: docs/architecture.md:1477 "Strategy sees its execution fact and updated book only after booking succeeds"; line 1607 "accepted data and successfully applied venue/accounting facts run through phases 2-4 in their current turn"
- Code: strategies subscribe to data, fee, movement and timer only (`node/src/production.rs:263`). Every order change, venue-driven ones included, is queued as `OrderFact { client_order_id, status }` for the notification timer (`strategy-engine/src/state.rs:14`). No fill quantity or price is delivered.
- Proposed item: Correct what a strategy is told about orders and fills, and when

### R55

**The strategy runs before controls' detectors see the same fact**

- Direction: document not held by code
- Document: docs/architecture.md:1564-1570 "controls detectors and pending holds ... A strategy callback for such a fact is deferred until these owning updates finish"
- Code: delivery order is fixed as data, strategy, risk, controls (`node/src/subscriptions.rs:47`), and both strategy and controls take data facts and timer inputs. A hold raised by a detector from this input is applied before the order leaves, but after the strategy has run.
- Proposed item: Correct the turn-phase order for strategy and detectors

### R56

**The final barrier does not revalidate risk**

- Direction: document not held by code
- Document: docs/architecture.md:1584-1587 "revalidate risk classifications/reservations against the final candidate state (including cash inputs), then controls rechecks ... Replace ephemeral proofs"
- Code: the second barrier asks only controls (`node/src/turn.rs`, `Turn::judge`; `controls-engine/src/barrier.rs:280`). Risk's part is limit-breach holds (`Turn::assess`), which controls then sees. Reservations are not re-checked and the proof is not replaced.
- Proposed item: Correct the final-barrier description

### R57

**Accounting capacity and arithmetic failures are reported as invariant_violation**

- Direction: document not held by code
- Document: docs/architecture.md:1398 "exhaustion uses `NotApplied` and requires explicit halted capacity migration"; line 1526 "map `ApplyError` and `SnapshotError` to ... arithmetic, capacity and conflicting-report codes"
- Code: `node/src/production/trading.rs:453,459` maps every accounting and fee-timer error to `Code::InvariantViolation`, so a full identity or waiting-fee table, or a full foreign-evidence table, looks like a bug. Fills use `booking_code` correctly. No capacity migration facility was found.
- Proposed item: Map accounting errors to capacity and arithmetic codes

### R58

**A bound source's confirmation is trusted, even after execution has let the order go**

- Direction: behaviour not in the document
- Document: docs/architecture.md:1355-1357 and 1375-1378 "execution can supply a journalled read-only association confirmation ... execution confirms only while it holds the order"
- Code: any source bound for `confirmation` applies the waiting fees with the order id it names; neither execution nor the ledger is consulted (`portfolio-engine/src/accounting.rs:333`). The production chain emits no confirmation by itself. The portfolio-engine README states the trust ("The source vouches for the booking").
- Proposed item: Document the confirmation input and its trust boundary

### R59

**Configuration reference does not match the implemented settings**

- Direction: document not held by code
- Document: docs/architecture.md:1622 "These are the initial schema requirements, not implemented settings"; rows 1660-1675
- Code: `execution-engine/src/settings.rs:17`, `portfolio-engine/src/settings.rs:40,53`, and the two `config-schema.json` files. Absent: `execution.scopes`, `execution.phase_calendars`, `reconcile_*`, `portfolio.foreign_policy` (it is a classification input from a `foreign_evidence` source), replay history in `portfolio.books`. Different: `accounting_sources` is `portfolio.books[].accounting_sources`; there are no command-record or staged-command capacities. Missing from the table: `execution.venues` (`duplicate_send`, `absence_is_final`), `execution.capacity.report_step` and `sweep_step`, `portfolio.capacity.foreign_evidence`.
- Proposed item: Replace the execution and portfolio rows with the implemented settings

### R60

**The simulator does not hold orders to their session in a backtest**

- Direction: document not held by code
- Document: docs/architecture.md:1833-1834 "An order's execution phase and session ... is honoured: a closing-auction order fills only at the session's closing bar's close"
- Code: Continuous orders are filled from any quote or bar; the session is checked only when placing and only after `set_session` (rust/crates/sim-venue/src/venue.rs:563), which the driver never calls (`grep -rn set_session rust/crates/backtest/src` is empty). A closing-auction order is matched on `PhaseId::session` only, so the occurrence is ignored (venue.rs:367).
- Proposed item: State, or enforce, which session and occurrence the simulator checks

### R61

**Closing-auction fills are not capped by volume**

- Direction: behaviour not in the document
- Document: docs/architecture.md:1830-1838: the participation cap is given for bars; the Phases bullet does not say it does not apply
- Code: rust/crates/sim-venue/src/venue.rs:366-371 fills the whole remaining quantity whatever the bar's volume, zero included. The crate README says so; the architecture does not. Also not stated here: the participation budget and a quote's shown size are shared by all orders, oldest first (venue.rs:156-161, 353).
- Proposed item: Document that auction fills ignore participation and that liquidity is shared

### R62

**Latency delays only reports, never the order's arrival or its outcome**

- Direction: behaviour not in the document
- Document: docs/architecture.md:2059-2060 "a fixed, configured delay between a send and its first fact"
- Code: rust/crates/backtest/src/run.rs (`venue_next`, `venue_input`) adds `latency` to facts, fees and answers only. `SimOrders::submit` takes the command at the current time and returns its outcome at once (rust/crates/sim-venue/src/orders_port.rs), so a marketable order fills on the quote it answered at any latency. A newly placed order also fills against the last stored quote, whatever its age (venue.rs:589).
- Proposed item: Say that backtest latency does not delay order entry

### R63

**Tie rule between simultaneous events is not source tag order, and the manifest does not record it**

- Direction: document not held by code
- Document: docs/architecture.md:1928-1930 "then data in file order, then by source tag"; :2061-2063 "The tie rule (source tag order) is arbitrary but fixed; the manifest records it"
- Code: rust/crates/backtest/src/read.rs (`read_recording`) reads quotes, trades, bars and stable-sorts by event time: equal times go by file kind, then row. The source tag plays no part. `RunManifest` (rust/crates/backtest/src/setup.rs) holds no tie rule.
- Proposed item: Correct the backtest merge rule and the open question

### R64

**The driver acts as operator, and the run has limits the document omits**

- Direction: behaviour not in the document
- Document: not stated; searched docs/architecture.md:1904-1957 for reconcile, release, hold, approval, book
- Code: rust/crates/backtest/src/run.rs (`connect`, `operate`, `answered`): the driver reports the session connected, sends `Reconcile`, completes the report with the opening cash and releases the start-up hold as `operator`. One book and one venue instrument (setup.rs `book`); approvals are never answered; with the audit log on the hold stays; `portfolio.report_max_age` must outlast the recording; events must be later than `start`; `run` returns `Ok` when turns were not applied (`Finished::not_applied`, node in fault halt). rust/crates/backtest/README.md states most of this.
- Proposed item: Document the backtest's start-up gates and limits in the architecture

### R65

**There is no `backtest` command-line tool**

- Direction: document not held by code
- Document: docs/architecture.md:1943 "`backtest report <journal>`"; :1935 "`backtest --verify`"; :1937 replay is "the only way to examine a finished run later"; :2049-2050 default "a library with a small command-line tool"
- Code: rust/crates/backtest is a library only (`report`, `Finished::verify`). The tool is `example-backtest` in rust/crates/example-strategies/src/bin, which runs only the two example strategies. A finished run is also examined by the report, which replays nothing.
- Proposed item: Name the real report and verify entry points

### R66

**Fault scripts are not part of the run's settings**

- Direction: document not held by code
- Document: docs/architecture.md:1915-1917 "the simulated venue's settings (fees, participation, latency, fault script)" are configuration
- Code: rust/crates/backtest/src/settings.rs `RunSettings` has no script and denies unknown fields; the script is the `Backtest::script` argument (run.rs); example-backtest always passes `Script::new()` (main.rs).
- Proposed item: Say that fault scripts are code-only

### R67

**Scripted-fault table: `Late` is missing and `Delay` does not delay results**

- Direction: document not held by code
- Document: docs/architecture.md:1853-1865, ":1859 `Delay(n)` Makes a result or fact visible `n` of simulated time later"
- Code: rust/crates/sim-venue/src/script.rs: there is a `Late(Duration)` action (outcome `Unknown`, command reaches the venue later), which recovery depends on. `Delay` shifts reports only; the command's outcome is immediate (venue.rs:285-289). `Reject` refuses at delivery only, never as a later order rejection.
- Proposed item: Bring the fault-action table in line with `Action`

### R68

**`Behaviour` declares no cutoffs**

- Direction: document not held by code
- Document: docs/architecture.md:1998-1999 "(duplicate send handling, whether \"not found\" proves absence, cutoffs)"; also :1899
- Code: rust/crates/venue-contract/src/harness.rs `Behaviour` has `duplicate_send` and `absence_is_final` only.
- Proposed item: Remove cutoffs from the Behaviour description or add them

### R69

**Fees are one schedule per venue, not per instrument class**

- Direction: document not held by code
- Document: docs/architecture.md:1842 "a configured schedule per instrument class"
- Code: rust/crates/sim-venue/src/config.rs: one `FeeSchedule` in a `Config` for one instrument. Timing (`WithFill`, `After`, `Before`, fees.rs) is not stated here either.
- Proposed item: Correct the fee schedule description

### R70

**`Book::apply` does not exist; `Order::apply` takes no fill**

- Direction: document not held by code
- Document: docs/architecture.md:2596 "`Book::apply` accepts the `NewExecution`"; :2791 "`Order::apply` and `Book::apply` accept a fill only as that value"; :2813 "`Book::apply` takes the ledger's value"
- Code: The path is `NewExecution::apply(order, book)`, with the book implementing `orders::FillBook::book(Booking)` (rust/crates/orders/src/ledger.rs; rust/crates/portfolio/src/book.rs:918). `Order::apply` takes an `OrderEvent`.
- Proposed item: Describe the fill path as NewExecution::apply and FillBook

### R71

**No adapter records the venue's rejection text**

- Direction: document not held by code
- Document: docs/architecture.md:2781-2782 "the venue's text is recorded by the adapter in the journal"
- Code: The connector order interface carries no rejection text (`grep -n "reason\|message\|text" rust/crates/connector-wire/src/orders.rs` is empty), and adapters do not write the journal.
- Proposed item: Drop or implement recording of the venue's rejection text

### R72

**Open-lot capacity is decided but listed as open**

- Direction: document not held by code
- Document: docs/architecture.md:2829-2830 "Open lots grow with the number of fills. Their capacity, and what happens when it is reached, is undecided."
- Code: rust/crates/portfolio/src/book.rs:28 `lots_per_position`; position.rs:90 and book.rs:948 refuse with `CapacityReached(Capacity::Lots)`. The document does not name the setting (`grep lots_per_position docs/architecture.md` is empty).
- Proposed item: Replace the lot-capacity open question with the rule

### R73

**No program wires the adapters**

- Direction: behaviour not in the document
- Document: not stated; the section reads as if the node composes them (for example :2363-2377 "What the composition owes").
- Code: the workspace has no node binary (only `example-backtest` and `audit-verify`). The only composition with real services is the test rust/tests/adapters.rs, which uses a stand-in chain (`Trading`), not `ProductionChain`, and marks the start-up prerequisites ready by hand (rust/tests/adapters/composition.rs:294). It does not use `DataClient`, `LivenessClient`, `ClosesSource` or `Projector`. The user's program must write: the merged `Arrivals`, feeding `Fact::VenueQuery` to `QueryClient` and its answers back, the translation of broker envelopes into `VenueFact`s, reading, posting and settling notices, running the projector, binding the approval server, and running migrations.
- Proposed item: State what the user's composition root must wire, or ship a reference composition over the production chain

### R74

**Result mapping: wrong outcome name, and conflict and unauthorised are missing**

- Direction: document not held by code
- Document: docs/architecture.md:2165-2170 "`Called(Confirmed)`" and "a definite refusal (a 4xx with a stable code, before any broker call)"
- Code: the outcome is `CommandOutcome::Success`; only a 4xx whose body is `refused` and names the command is `Refused`. A 409 `conflict` and a 401 `unauthorised`, both 4xx with stable codes, are `Unknown` (rust/crates/connector-client/src/result.rs:24-57). There is no "closed circuit"; a read-only client gives `NotSent(invalid_input)` (orders_client.rs `start`).
- Proposed item: Align the result mapping table with `result.rs`

### R75

**Absence proof is declared by the node's operator, not by the connector**

- Direction: document not held by code
- Document: docs/architecture.md:2186 "only when the connector declares in its `Behaviour` that its lookup sees every order it ever accepted"
- Code: the connector reports no behaviour. `orders_client.behaviour.absence_is_final` is a manifest setting (rust/crates/connector-client/src/settings.rs), which must be repeated in `execution.venues[].behaviour` or `OrdersClient::connect` fails with `BehaviourMismatch` (declared.rs). The document states neither the field names (`duplicate_send`, `absence_is_final`) in this section nor the two-place rule.
- Proposed item: Document who declares venue behaviour and the start-up agreement check

### R76

**What a query does not tell the node is not documented**

- Direction: behaviour not in the document
- Document: not stated; docs/architecture.md:2180-2186 searched.
- Code: a lookup reports no outcome of a modify or cancel and no rejection (only `PreSubmitted`, `Submitted`, `PendingCancel`, `Filled`, `Cancelled`, `ApiCancelled` conclude anything); a record without `phase`, `instrument`, `executed_at` or a filled amount is left out and makes the report incomplete; a failed question yields no fact, only a `QueryFault` that is dropped if not taken (64 slots) (query_client.rs, query_client/answer.rs). The README states most of this.
- Proposed item: Add query limits and failure behaviour to the section

### R77

**Broker facts: no fee or commission path, and the translation is the user's**

- Direction: document not held by code
- Document: docs/architecture.md:2224-2226 "Acknowledgements, fills, cancellations, fees and session changes are published by the connector as `contracts` envelopes"
- Code: `contracts::Event` has no fee event (rust/crates/contracts/src/events.rs:219-233). `QueryClient` drops `Execution::commission`. `FactsInbound` takes a user-supplied `translate` function from envelope to node input (rust/crates/facts-nats/src/inbound.rs); no shipped code translates order or session events.
- Proposed item: Document the translation duty and the missing fee path

### R78

**The data client asks for daily bars only**

- Direction: document not held by code
- Document: docs/architecture.md:2093 "`Bar`, `Quote`, `Trade` inputs"; :2117 "daily or intraday bars"
- Code: only `/v1/daily-bars` exists (rust/crates/connector-wire/src/data.rs); no quote or trade; `DataClient::start` refuses a schedule with two bars on one date (`StartError::NotDaily`).
- Proposed item: Limit the data client text to daily bars

### R79

**Data faults are not journalled, and `deadline` is missing from the table**

- Direction: document not held by code
- Document: docs/architecture.md:2137-2139 "a bad record is a refusal in the journal, not a log line"; configuration table :2141-2147
- Code: a record the client cannot read or convert becomes a `DataFault` on a channel (`BadRecord`, `BadAnswer`, `ContractMismatch`, `HoursMismatch`, `NoBar`), never an input (rust/crates/connector-client/src/data_client.rs). A stream waits while that channel is full. `data_client.deadline` is required and absent from the table.
- Proposed item: Document `DataFault`, its consumption and `data_client.deadline`

### R80

**Configuration tables of the connector link are incomplete**

- Direction: behaviour not in the document
- Document: docs/architecture.md:2201-2210, :2247-2253
- Code: missing `orders_client.query_endpoint` and `query_retry` (connector-client/src/settings.rs); `facts.unknown_source_tag`, `facts.user`, `facts.secret_file` (facts-nats/src/settings.rs); `session.venue`, `session.source` (both required), `session.node_id`, `session.connector_id`. `facts.ack_wait`, `session.heartbeat` and timeouts are milliseconds. The root README lists the options.
- Proposed item: Complete the connector tables or point to the configuration reference

### R81

**Store and projection configuration and migrations do not exist as written**

- Direction: document not held by code
- Document: docs/architecture.md:2282-2290 "`store.url` ... `store.pool` ... `store.statement_timeout` ... `projections.enabled` ... applied by a separate command run by an owner role"
- Code: there is no `store.*` setting; `PostgresJournal::open` takes a ready `PgConnection`. The projector settings are `projections-postgres.enabled`, `batch`, `statement_timeout_ms` (required), `audit`. There is no migration command, only SQL constants for the user's migration runner. Roles are the deployment's job (grants are in comments and READMEs). `open` additionally refuses a server with `fsync` or `full_page_writes` off.
- Proposed item: Describe the real storage setup (settings, migrations, roles)

### R82

**The PostgreSQL adapters are built without TLS**

- Direction: document not held by code
- Document: docs/architecture.md:2432-2433 "any other address needs TLS, and the configuration refuses a non-loopback plaintext endpoint at start-up"; :2429 "Node → Postgres"
- Code: `sqlx` is declared with `runtime-tokio` and `postgres` only, no `tls-*` feature (rust/crates/journal-postgres/Cargo.toml:17, projections-postgres/Cargo.toml:21), and no code checks the database address. Unless the user's binary enables a TLS feature of `sqlx` itself, a connection cannot use TLS. `audit-verify` is built this way.
- Proposed item: Enable TLS for the PostgreSQL adapters and refuse remote plaintext, or state that it is the user's job

### R83

**The notifier honours proxy environment variables**

- Direction: document not held by code
- Document: docs/architecture.md:2432-2433 (loopback or TLS)
- Code: rust/crates/notify-http/src/lib.rs:81-85 builds the client without `.no_proxy()`, unlike rust/crates/connector-client/src/http.rs:26. With `HTTP_PROXY` set, a plain-HTTP loopback `notify.url` and its bearer token may be sent to the proxy. Inferred from the HTTP library's default; not tested.
- Proposed item: Disable proxies in notify-http

### R84

**Security table names mechanisms that are not supported**

- Direction: document not held by code
- Document: docs/architecture.md:2424 "a token or client certificate"; :2432 "loopback or a Unix socket by default"; decision 4 "mutual TLS across hosts"
- Code: `Auth` has only `token_file`; the HTTP links accept only `http` and `https` URLs (no Unix socket, no client certificate; the connector-client README says so). The approval endpoint serves plain HTTP on loopback only and refuses every other address (rust/crates/approval-http/src/server.rs:19-25), so remote use needs a TLS proxy.
- Proposed item: Correct the security table and decision 4

### R85

**Notices: nothing delivers them, and there is no lag metric or token setting**

- Direction: document not held by code
- Document: docs/architecture.md:2296-2301 "delivered by the existing delivery projection ... raises its own lag metric"; table :2320-2323
- Code: `notify-http` is one function, `Notifier::post`; the caller reads pending obligations, posts and settles. It has no metric. It returns `BelowMinimum` for the caller to settle. `notify.token_file` is missing from the table (rust/crates/notify-http/src/settings.rs).
- Proposed item: Document the delivery loop the user must run, and `notify.token_file`

### R86

**Approval settings and replay limits are missing**

- Direction: behaviour not in the document
- Document: docs/architecture.md:2320-2330
- Code: `approval.validity` (default 300 s: how long a decision stays valid when it states no time), `approval.publisher`, `approval.subject`, `approval.broker.*`, `approval.publish_timeout` (5 s) (rust/crates/approval-http/src/settings.rs). Nonces are in memory, so after a restart a young enough request is accepted again (it yields the same envelope id). Also whoever can publish on the endpoint's subject can approve.
- Proposed item: Add approval settings, replay behaviour and the broker permission requirement

### R87

**Audit chain check: the running monitor checks only the last row**

- Direction: behaviour not in the document
- Document: docs/architecture.md:2347-2355 "the chain check reports a bad row"
- Code: each step compares only the last row with the head (`broken_end`, rust/crates/projections-postgres/src/audit/mod.rs). An edited older row is found only by `audit-verify` or `verify_audit_log`, which nothing schedules; the hold follows only if that role may write the head (`recorded: false` otherwise). The projections README says to run it on a schedule.
- Proposed item: State that the full chain check must be scheduled

### R88

**Closing prices reach strategy callbacks**

- Direction: document not held by code
- Document: docs/architecture.md:2396-2397 "its bars are never eligible for valuation, risk or order pricing, only for that comparison"
- Code: the source refuses to start if a data reference names its tag (closes-file/src/source.rs), but every admitted bar still goes to strategy callbacks, which can price an order from it. rust/crates/closes-file/README.md says a strategy must pass over them.
- Proposed item: State that strategies see reference-only bars and must skip them

### R113

**A reference that is only unusable requests no data hold**

- Direction: document not held by code
- Document: docs/architecture.md:1612 "Known gaps/conflicts/time defects or an unusable required reference request hold"
- Code: an accepted observation requests a hold only for a sequence gap, a missed bar, a stale quote or trade, or an unavailable calendar (`rust/crates/data-engine/src/admit.rs`, `freshness_cause` at line 168 and its caller). A one-sided quote, an observation flagged `ClockSkew` and an instrument never observed have no usable reference (`reference_price` and `reference` in `data-engine/src/state.rs`) and request none. Risk still refuses what needs the reference.
- Proposed item: Request a hold for an unusable required reference, or narrow the failure table

### R114

**Risk's state and arithmetic failures are reported as capacity, and only withdraw an approval**

- Direction: document not held by code
- Document: docs/architecture.md:1614 "unknown state halts; arithmetic/capacity faults roll back"
- Code: every state failure of an admission, including `Arithmetic`, `UnknownBook` and `UnknownWindow`, rolls the turn back as `capacity_reached` (`rust/crates/node/src/production/trading.rs:244`, and line 77 for reservation changes); every failure of the breach evaluation is `arithmetic_overflow` (`node/src/production.rs:433`). When an approved order is rechecked, the same state failures are not rolled back: `Err(_)` only withdraws the request (`trading.rs:133`).
- Proposed item: Give risk failures their own codes and roll back a failed approval recheck

### R115

**Evidence for an order decision names no order and drops the hold reason**

- Direction: document not held by code
- Document: docs/architecture.md:1197-1199 "Evidence records for pass, refusal, finding, approval and release contain control/rule id, version, phase, scope, cause, evaluated state revisions and decision code"
- Code: the published evidence has no client order id or request id (`rust/crates/node/src/controls.rs:255`). A pass or refusal at clearance and at the final barrier is published with `cause` set to none (`node/src/production/controls.rs:391-398, 493`), although the barrier sets the hold's reason (`controls-engine/src/barrier.rs:369`). Of the evaluated revisions it keeps the permission epoch, rule version and reference revision, none for order or book state. A reader has to infer the order from the other records of the turn.
- Proposed item: Record the order and the cause in controls evidence

### R116

**A command reported as not sent is recorded as unknown and halts the account**

- Direction: document not held by code
- Document: docs/architecture.md:2166 "`NotSent(code)` | provably unsent; reservation may be released"; :1189-1191 "a read-only connection has no write or cancel operation"
- Code: a port's `NotSent` returns as `DeliveryFailed` (`rust/crates/node-runtime/src/dispatch.rs:294`) and execution records it as an unknown outcome, never as unsent (`execution-engine/src/state/recovery.rs`, `undelivered`; stated in `node/README.md`). The reservation is kept, the venue is asked and the account is halted. The node has no access setting, so with a `read_only` orders client it still stages orders and each one ends this way.
- Proposed item: Say how `NotSent` and a read-only client end in the node, or release what was provably unsent

### R117

**`session.timeout` bounds only the Logon, not a silent connector**

- Direction: behaviour not in the document
- Document: docs/architecture.md:2253 "`session.endpoint`, `session.heartbeat`, `session.timeout` | Per the existing session configuration"
- Code: `session.timeout` is only the logon timeout (`rust/crates/connector-client/src/liveness.rs:74`). A silent connector is declared lost after 2.4 heartbeat intervals (`session/src/machine.rs`, `tick`). The logout timeout, the SendingTime tolerance (120 s, past which a message ends the session) and the transport settings keep their defaults and cannot be set (`liveness.rs:85`).
- Proposed item: Document what each liveness setting bounds

### R118

**The liveness link's access rules are not in the architecture**

- Direction: behaviour not in the document
- Document: docs/architecture.md:2231-2232 names a Unix-socket transport "when the connector is on the same host"; the security table ("Security of each link") has no row for the liveness link
- Code: the Unix socket is the only transport, so there is no liveness link across hosts. Trust rests on both processes running as one user; there is no token. The accepting side checks that the socket's directory is private (mode 0700) and the initiating node does not (`rust/crates/session-uds/src/socket.rs`; stated in the `session-uds` README).
- Proposed item: Add the liveness link to the security table

## Notes

### R89

**"validators" appears as an engine stage but the production chain has none**

- Direction: document not held by code
- Document: docs/architecture.md:38 "validators --> data --> strategy --> risk"; 323-324
- Code: `rust/crates/node/src/production.rs` composes six engines; `Production::subscriptions` subscribes nothing to `Engine::Validators`. It is a hook of the `Engines` trait; the data engine's validators run inside data.
- Proposed item: Say validators is an optional hook, or drop it from the chain diagram

### R90

**Ports table and diagram omit ports and misplace venue facts**

- Direction: both
- Document: docs/architecture.md:48 "fills and order state come back through it as inputs"; 62-68
- Code: `OrdersPort::poll_result` returns only the send outcome (`rust/crates/node-runtime/src/dispatch.rs`); fills and order state arrive as external inputs (`Inbound`/`Arrivals`) and query answers. The read-only query port `VenueQueries` (`rust/crates/node-runtime/src/queries.rs`), which the user's program must drive, is not in the table.
- Proposed item: Add the query and inbound ports to the table and correct the diagram label

### R91

**The runner never projects input records for audit**

- Direction: document not held by code
- Document: docs/architecture.md:486 "Input records may be exported to an audit subscriber through the same projection"
- Code: the runner builds delivery obligations from outputs only (`rust/crates/node-runtime/src/runner.rs:548`). `journal-postgres` could publish an input owed to a destination, but no runner path owes one.
- Proposed item: Remove the sentence or limit it to a caller of the journal port

### R92

**Timer lateness and scheduler settings differ in detail**

- Direction: both
- Document: docs/architecture.md:539 "recorded with the scheduler version in the manifest"; 546 "visible as a coded finding"
- Code: lateness gives a `timer_late` warning notice, not a finding (`rust/crates/node/src/turn.rs:655`). The manifest type has no scheduler version, and `timer_burst_limit` is recorded only if the composer puts it in its configuration (`rust/crates/journal/src/state.rs`). The required `NodeConfig::timer_late_after` setting is not stated.
- Proposed item: Correct the wording and document `timer_late_after`

### R93

**journal-postgres start-up requirements and limits are not stated here**

- Direction: behaviour not in the document
- Document: docs/architecture.md:473-480; searched for "fsync", "advisory"
- Code: `rust/crates/journal-postgres/src/lib.rs`: refuses unless `fsync` and `full_page_writes` are on (:124) and the schema is version 3; one writer per stream (`WriterBusy`); one published destination per stream, fixed in the database at first open (not by the manifest, cf. line 486-487); no automatic reconnect (:63), so after a lost connection the program must reopen and restore.
- Proposed item: Add the operating requirements, or link the crate README from this section

### R94

**Smaller stale wording: bounded portfolio, planned inbox, replay acceptance tests**

- Direction: document not held by code
- Document: docs/architecture.md:410-411 "today's growing maps and vectors do not satisfy this contract"; 521 "The planned inbox's poison-message parking"; 579-584 "acceptance tests to add with the implementation"
- Code: `rust/crates/portfolio/src/book.rs:178`; `rust/crates/inbox/`, `rust/crates/node-runtime/src/bridge.rs`; `rust/crates/node-runtime/tests/acceptance.rs` and `tests/replay/`.
- Proposed item: Remove planned wording for what exists
- Also, the inbox is called planned:
  - Document: docs/architecture.md:642 "planned inbox", 660, 750, 753 (also 521)
  - Code: rust/crates/inbox and rust/crates/node-runtime/src/bridge.rs

### R95

**Restore details a maintainer needs are not stated**

- Direction: behaviour not in the document
- Document: docs/architecture.md:260-263, 465-467; searched for "genesis", "canonical"
- Code: a snapshot the partitions refuse fails the restore; the operator must choose `RestoreFrom::Genesis` (`rust/crates/node-runtime/src/restore.rs:15`). Stored turns and snapshots are accepted only in the codec's exact bytes (`rust/crates/node/src/durable.rs:205`). The record fields table (424-429) omits `output_index`.
- Proposed item: Document snapshot fallback and the canonical-form rule

### R96

**The commit and send waits are not measured**

- Direction: document not held by code
- Document: docs/architecture.md:98-99 "They are measured separately from the turn"
- Code: `rust/crates/node-runtime/src/` takes no timing or metric around the append or the send; the benchmarks measure turns and primitives only.
- Proposed item: Reword as intent or add the measurement

### R97

**venue-contract is classified as pure, not as an adapter or tool**

- Direction: document not held by code
- Document: docs/architecture.md:1797-1799 "the dependency-policy file classifies each as an adapter or tool crate" (of the four proof crates)
- Code: rust/dependency-policy.json lists venue-contract under `pure` (and rust/deny.toml allows it). The other three are adapters.
- Proposed item: Correct the classification statement for venue-contract
- Also, `venue-contract` is classified as pure, not adapter or tool:
  - Document: docs/architecture.md:1797-1799 "the dependency-policy file classifies each as an adapter or tool crate"
  - Code: rust/dependency-policy.json lists `venue-contract` under `"pure"`.

### R98

**One open kernel question already has its first measurement**

- Direction: document not held by code
- Document: docs/architecture.md:710-712 "The first whole-turn benchmark must report state-copy cost separately"
- Code: rust/benches/baseline.rs:18 `STATE_COPY`; the choice of copying or an undo log is still open.
- Proposed item: Update the state-copy question

### R99

**Pull-request wording left in the text**

- Direction: document not held by code
- Document: docs/architecture.md:702 "No released API or storage schema changes in this documentation change."
- Code: main has new crates and PostgreSQL migrations (rust/crates/journal-postgres/migrations). Similar sentences are in later design sections.
- Proposed item: Remove change-relative sentences

### R100

**"None becomes a decision-kernel dependency" is not enforced for session and venue-access**

- Direction: document not held by code
- Document: docs/architecture.md:700
- Code: no kernel crate depends on them today, but rust/dependency-policy.json classifies session and venue-access as pure and rust/deny.toml allows them, with no `dependents` rule.
- Proposed item: Add dependents rules for session and venue-access, or reword

### R101

**Small mismatches**

- Direction: document not held by code / behaviour not in the document
- Document: docs/architecture.md:786 (every engine has an output trait); :850 ("complete baseline and continuity evidence"); :976 (`PositionRule`); :1026 ("decision turn"); :1659 ("Positive findings" capacity); :938
- Code: risk-engine has no output trait and returns values; `recover` takes only the baseline record; a `max_position` breach is also reported as `position_rule` (check.rs `positions`); `PassedOrder` holds the decision time, not a turn id; `controls.capacity` has only `holds` and `approvals`; strategy state is a fixed byte slice and every emitter call, refused ones included, spends the `emissions` budget, exceeding it faults the turn (emit.rs); a final-barrier refusal other than expiry is reported as `trading_halted` (node/src/production/controls.rs, `final_barrier`).
- Proposed item: Tidy small engine-section details

### R102

**Some refusal codes differ from the listed ones**

- Direction: document not held by code
- Document: docs/architecture.md:1294-1296 and 1526-1531
- Code: `node/src/code.rs` has no `FeeWaitingForExecution` (a waiting fee is a fee fact) and no `InvalidCashMovement` (the constructor refuses). Not listed: `cancel_incomplete`, `accounting_nothing_waiting`, `report_duplicate_row`, `report_foreign_scope`, `report_currency`. `UnresolvedCommands` is published as `delivery_unknown` (`node/src/execution.rs`).
- Proposed item: Align the code lists

### R103

**Small cash differences are not listed while a fee waits**

- Direction: behaviour not in the document
- Document: docs/architecture.md:1497 "Independent report defects and mismatches still follow their normal hold rules"
- Code: `portfolio-engine/src/report.rs:687,747` drops any cash difference where the venue holds less by no more than the sum of waiting fees in that currency; the report ends unaligned. The portfolio-engine README states this.
- Proposed item: State the waiting-fee exclusion in the architecture

### R104

**An unknown result of sending never asks for a halt**

- Direction: document not held by code
- Document: docs/architecture.md:1342-1344 "a venue's event and a result of sending also ask for a halt of the account where they name it"
- Code: a result of sending carries no account; `unknown_order` has `scope: None`, so no hold is requested (`execution-engine/src/state/recovery.rs:175`).
- Proposed item: Reword the reclaimed-order rule for results of sending

### R105

**Names in the simulator and contract descriptions differ**

- Direction: document not held by code
- Document: docs/architecture.md:1803-1807, :1811, :1875-1878, :1985-1989
- Code: `SimVenue` methods are `on_command`, `on_quote`, `on_bar`, `on_query`, `poll` (no `on_market`); the harness method is `inject` (not `script`) and there is also `behaviour`; the simulator never emits `CommandDelivery` (the outcome goes through `poll_result`), fees are `node::AccountingInput::Fee` rather than a `VenueFact`, and answers also use `CommandNotFound` and `Execution` facts. The suite has three entry points, `run_all`, `run_faults`, `run_recovery`; `run_all` alone runs no fault or recovery check.
- Proposed item: Correct simulator and harness names

### R106

**Simulator refusals and failure handling are only in the crate README**

- Direction: behaviour not in the document
- Document: not stated; searched :1801-1902
- Code: rust/crates/sim-venue/src/venue.rs `place`: market orders and a foreign session are `NotPermitted`, a repeated client order id is `Other`; a `SimError` stops `SimOrders`, later commands are `NotSent(InvariantViolation)` (orders_port.rs).
- Proposed item: Add simulator refusal codes and stop behaviour

### R107

**Example strategies: smaller statements**

- Direction: document not held by code
- Document: docs/architecture.md:1964 "They pass the strategy contract suite"; :1977 "Both ... place limit orders at the quote they act on"
- Code: There is no reusable strategy contract suite for them to run; the restore and no-allocation tests are written in rust/crates/example-strategies/tests/strategy.rs. The bar strategy limits at the bar's close, not a quote (crossover.rs). Not stated: one registration trades one session occurrence (common.rs `Target`; README).
- Proposed item: Correct the example-strategy statements

### R108

**Instrument-change open question is partly answered**

- Direction: document not held by code
- Document: docs/architecture.md:2827-2828 "how an `instrument` event updates the cache without allocating is undecided"
- Code: `InstrumentRevision` selects a definition loaded at start-up (rust/crates/node/src/message.rs `MarketData`), as docs/architecture.md:284 says.
- Proposed item: Close or narrow the instrument-change open question

### R109

**Small inaccuracies**

- Direction: document not held by code
- Document and code:
  - :2103 "the connector's two HTTP interfaces": `connector-wire` has three (`data`, `execution`, `orders` with `/v1/access`).
  - :2104-2105 dependency list of `connector-client`: it also depends on `clock`, `contracts`, `data-engine`, `ids`, `instruments`, `journal`, `node`, `session`, `session-uds`, `timers`, `venue-contract` (its Cargo.toml).
  - :2127 `MissingExpectedBar`: the code has `Cause::MissingBar` with `Code::IngressGap` (data-engine/src/record.rs:333, node/src/data.rs:24).
  - :2272 "the lag is a metric": only a `lag()` method exists.
  - :2275 "every row is keyed by the record's stream position": rows are keyed by business identity and carry `seq`; the highest position wins.
  - :2336 "notice sends": the log records notices committed for delivery, not sends; it also records control decisions other than a pass.
  - :2434-2436 constant-time comparison and masked configuration printing: no node-side code compares a credential or prints configuration.
- Proposed item: Correct wording in the Adapters section

### R110

**Smaller undocumented behaviour**

- Direction: behaviour not in the document
- Document: not stated in the section.
- Code:
  - A message on a subject no publisher has is parked and, like any parked input, halts the node (facts-nats/README.md).
  - The journal store takes an exclusive advisory lock per stream and never reconnects (journal-postgres/src/lib.rs).
  - `closes-file`: one price becomes open, high, low and close; a later change to a sent close is a `Conflict` and the first is kept; no back-fill beyond the latest closed bar.
  - `ibkr-mapping` pacing values: 6 per 2 s, 60 per 10 min, identical requests 15 s apart, contract details 20 per 10 s (pacing.rs).
  - The approval endpoint limits: body 4096 bytes, 32 connections, 4096 nonces, signer clock at most 5 s ahead.
- Proposed item: Add these limits where each adapter is described

### R111

**node-runtime README: the wrong hold after `Stop`**

- Direction: outside the document
- Document: not in docs/architecture.md; seen in `rust/crates/node-runtime/README.md`, which says `Stop` halts with `Reason::Shutdown`
- Code: rust/crates/node/src/production/controls.rs:441: the production chain places the start-up hold again
- Proposed item: Correct the Stop description in the node-runtime README

### R112

**node README: reconciliation described as not built**

- Direction: outside the document
- Document: not in docs/architecture.md; seen in `rust/crates/node/README.md`, "A failed turn"
- Code: the same README's production-chain section, and rust/crates/node/src/production/trading.rs:338 (`OperatorCommand::Reconcile`), contradict it
- Proposed item: Correct the failed-turn section of the node README

### R119

**An instrument not yet observed is halted although its session is closed**

- Direction: document not held by code
- Document: docs/architecture.md:998 "A stream being closed is not a missing-mark defect and must not itself trigger these holds or findings"
- Code: a mark counts as closed only when the reference is `NotFresh(Closed)` (`rust/crates/node/src/production.rs:330`). Before the first observation, or after a revision change, it is `NoObservation` or `OldRevision` whatever the session, so the breach evaluation halts a held or working instrument (`risk-engine/src/breach.rs:242`).
- Proposed item: Treat a closed session without an observation as closed, or say that it halts

### R120

**No snapshot is taken unless the caller asks or a shutdown drains in time**

- Direction: behaviour not in the document
- Document: docs/architecture.md:479 "taking snapshots is optional at first"; :273 "Take an optional snapshot only at a committed boundary"
- Code: the runner stores a snapshot when the caller calls `store_snapshot`, or at shutdown only if the drain finished before the deadline (`rust/crates/node-runtime/src/runner.rs:499`). It takes none on its own, so after a crash the replay starts at the last of those.
- Proposed item: Say when snapshots are taken and what a crash replays

## Checked and held

What was compared and found to hold, and what was not checked, by area.

### Node, journal, delivery and replay

- Overview, environments, profiles (14-31, 58-81): one loop, engine order, the same node for replay and backtest (`rust/crates/node/src/subscriptions.rs`, `rust/crates/backtest/src/run.rs`).
- Decision turn rules and CI mechanisms (85-103, 106-108): crate classification and cargo-deny (`scripts/check_decision_dependencies.py`), lock, clock and float lints (`rust/clippy.toml`), size pins (`rust/crates/node/tests/composition.rs`).
- Compiler-enforced links (124-136): proof types through the production chain (`rust/crates/node/src/production.rs`); cancels need no proof.
- Risk, controls, trading state (138-183): three states, strictest hold, four scopes, start halted, holds survive restart, register fields (`rust/crates/controls-engine/src/{lib,hold,register}.rs`). Sources also include strategy and kernel, which is minor.
- Turn and commit (197-258): working and committed banks, rollback, fault notice, hold request and hold change, bounded ingress, lost-reply resolution (`rust/crates/node/src/turn.rs`, `rust/crates/cache/src/banks.rs`, `rust/crates/node-runtime/src/runner.rs`).
- Start-up (260-268): restore, replay with no delivery, `Start` halt first (`rust/crates/node-runtime/src/restore.rs`, `runner.rs`).
- Size budget, sequence numbers, command ids (300-317) (`rust/crates/node/src/message.rs`, `rust/crates/journal/src/identity.rs`, `rust/crates/execution-engine/src/state.rs`).
- Bus and authority (321-371): breadth-first array queue, fixed order, two barriers, private mailbox instance, single fill-booking path (`rust/crates/bus/src/`, `rust/crates/node/src/{turn,emit,booking}.rs`).
- Cache (373-418): partitions and writers, required capacities, fault reserve (`rust/crates/node/src/state.rs`, `rust/crates/cache/src/`).
- Journal format, port, inbox receipt, delivery guard (420-524): JSON schema, 16 KiB record, unknown fields refused, already-recorded receipts, snapshots, progress and suppression, same-transaction outbox, stable event id, unknown send halts the account (`rust/crates/journal/src/`, `rust/crates/journal-postgres/src/`, `rust/crates/inbox/src/`, `rust/crates/execution-engine/src/state/recovery.rs`).
- Timers, calendars, replay (526-577): ordering, one-shot, burst limit 64, generations, clock-behind refusal, immutable calendar and coverage timer, record-by-record replay comparison (`rust/crates/timers/src/`, `rust/crates/node/src/schedule.rs`, `rust/crates/node-runtime/src/replay.rs`).
- `session` (lines 58-81, 700, 2231, 2537, 2546): the state machine is pure and does no I/O, reads no clock, and its refusals end the session as its README says; nothing in the decision kernel depends on it. `session-uds` takes time through `Clock` (2708, 2715) and carries liveness only in the connector link (`rust/crates/session/src/`, `session-uds/src/`, `connector-client/src/liveness.rs`). What differs is in R27, R117 and R118.
- Snapshot restore (260-268, 465-481): manifest checked before the snapshot is read, stream and manifest of the snapshot checked, canonical bytes only, configured timers only, each partition refuses data outside its rules and a refusal leaves the node unchanged, replay of the suffix compares every output and footer, no delivery, and `compare_state` compares the full state for a caller that has one (`rust/crates/node/src/{durable,saved}.rs`, the `restore` of each partition, `node-runtime/src/{restore,replay}.rs`). See also R95 and R120.
- `contracts`, `inbox` and `outbox` against what the Journal section says of them (482-524): `rust/crates/{contracts,inbox,outbox}/src/`. See R35, R77 and R94.

Not checked or only partly: the individual risk checks and register-driven detector behaviour for lines 143-150 and 159-162 were taken from the engine sections; the compile-fail tests (356) were not read one by one.

### Crates, status and order of work

- Turn errors are a closed code with fixed-size scope and correlation; the 11 initial codes exist with stable wire names (rust/crates/node/src/code.rs). 42 codes exist now; nine are not named anywhere in the document by variant or wire name (TimerLate, StrategyNotice, VenueUnreachable, AccountingNothingWaiting, CancelIncomplete, ReportDuplicateRow, ReportForeignScope, ReportCurrency, RiskRefused); not counted as a finding because the text says "initial".
- Ledger errors map to codes explicitly (code.rs `From<&LedgerError>`).
- A failed turn gives a node-wide fault halt through controls, with no engine called and reserved output room (rust/crates/node/src/turn.rs, rust/crates/node/README.md "A failed turn"). Cancels are not judged by `permit`.
- Journal unavailable: nothing is installed or released and nothing is sent while the turn is unresolved (rust/crates/node-runtime/src/runner.rs:335-341, 582-584).
- No `catch_unwind` in library code (only in tests and test support).
- Components: bus, cache, timers and journal depend on no engine or node; journal does no I/O (their Cargo.toml files). Engines and components have no async runtime or I/O crate (rust/deny.toml allow-list).
- The pure node does not depend on node-runtime, outbox, inbox or a store, and CI enforces it (deny allow-list plus `"inbox": []`).
- Every workspace member is classified in rust/dependency-policy.json; the lists match the 40 members by name (not run: no cargo).
- Engine output traits are defined in each engine crate and name neither bus nor node; proofs `PassedOrder`, `ClearedOrder` and the execution `Command` have private fields; compile-fail tests are in rust/crates/node/src/compile_fail.rs.
- orders -> contracts still brings serde into the graph. session-uds, outbox, inbox, journal-postgres, market-data, instruments, contracts, orders, session, bus, cache and timers rows of the sketch match.
- journal-postgres uses the outbox in the append transaction and the inbox receipt API (its README).
- The new adapter crates are classified as adapters and none is a dependency of node or an engine.
- Every library crate is named somewhere in the document. The workspace members `tests` (adapter-acceptance) and `benches` (decision-checks) are not; they are test tooling. ibkr-gateway and ibkr-connector are named (line 2482) and do not exist, which the document marks as unscheduled.
- Open questions on a fast profile, binary encoding or local store, archival, and per-venue resend guarantees: nothing on main answers them (searched briefly).

Not checked: no cargo, cargo-deny or test run, so transitive third-party graphs and test results were not verified. Slice completion criteria were checked by the presence of the crate, feature and tests, not test by test. For this area, statements in engine, proof, adapter and base-type sections were read only where they state crate lists or dependency rules; the other areas cover the rest.

### Data, strategy, risk and controls

- No engine depends on node, a store, a transport or an async runtime; partitions implement `cache::State`; proofs have private fields (rust/crates/*-engine/Cargo.toml, src/passed.rs, barrier.rs).
- Data: source binding, validator order, duplicates and conflicts, gap and time regression, skew and future data, age bound inclusive at `max_age`, closed versus unknown, cursor not moved by refusals, recovery, reference eligibility and exact midpoint, one timer (data-engine/src/admit.rs, fresh.rs, state.rs, recover.rs).
- Strategy: ascending tag order, restricted context, own timers, intent refusals, faults roll back, snapshot checks schema version (strategy-engine/src/run.rs, emit.rs, state.rs).
- Risk: check order, no mutation on refusal, exposure interval and gross valuation, unknown aggregate, cash with waiting fees and reservations, negative prices, collar, rolling windows and rate, no recheck double charge, release only on a resolved terminal fact, late fills booked, breach requests reduce-only (risk-engine/src/check.rs, holdings.rs, usage.rs, state.rs, breach.rs; node/src/production/trading.rs).
- Controls: register validation, strictest hold, node starts halted, reserved startup and fault slots, three approval policies with strictest wins, expiry, duplicate and conflicting decisions, principals and roles, kill placing a halt and release only when orders resolve, session entry interval and cut-off, detector bounds and restrictions, price comparison threshold and missing-source rules, `approval_policy` default (controls-engine/src/register.rs, hold.rs, state.rs, approval.rs, detectors.rs, comparison.rs).

- Failure table, Data row (1612): refusals, duplicates and flagged acceptance, holds for gaps, conflicts and time defects, none for closure, queue exhaustion as `NotApplied`; except R113. Strategy row (1613): refusals are dispositions without a proof; a callback fault or a full output or pending budget rolls back and halts (`node/src/production/strategy.rs`). Risk row (1614): a refusal keeps no reservation, a breach requests reduce-only, a defective mark halts the instrument and restricts the aggregate in the breach evaluation; except R12, R46, R114 and R119.
- Data port and equivalence (811-835, 2524-2528): bounded ingress, the source tag set by the adapter's handle, receive time stamped with the adapter's clock, one admission path for history, simulation, live input and replay (`node-runtime/src/ingress.rs`, `connector-client/src/data_client.rs`, `closes-file/src/source.rs`).
- Kill sweep and read-only connections (1183-1191): the sweep continues over turns, never replaces an unknown cancel and reports `cancel_incomplete`; a read-only orders client sends nothing (`execution-engine/src/state/sweep.rs`, `connector-client/src/orders_client.rs`). See R116.

Not checked:
- No tests were run, and the "Tests:" paragraphs were not compared with the test files line by line.

### Execution, portfolio and turn order

- Order states, waiting and never-sent transitions, cancel of waiting and working orders, fill scope/instrument check: `orders/src/order.rs`.
- Command ids fixed before staging; one outstanding cancel, repeats coalesce, a refused or expired cancel can be replaced, unknown cancels are not: `execution-engine/src/state.rs`.
- Success, Refused and Unknown delivery handling, halt plus query under original ids: `execution-engine/src/state/recovery.rs`.
- Report rows and end marker; both-direction findings (working-order absence only when complete); report changes no order state: `execution-engine/src/state/report.rs`.
- One fill path, duplicates change nothing, conflicting or too old executions halt, overfill booked in full, failed booking rolls back: `execution-engine/src/state.rs`, `orders/src/ledger.rs`, `node/src/booking.rs`.
- Reclaiming rule: conditions, when it runs, retention bounds, ledger pruning, sweep cursor, late event, row and fill behaviour, fee after reclaim: `execution-engine/src/state/reclaim.rs`.
- Fee and movement fields, signs, identity keys, duplicate and conflict, no eviction, shared cash primitive, waiting table, overdue once, deadline not restarted, fee-id order with the fill, negative cash allowed, future-dated refused: `portfolio/src/{book,fee,movement}.rs`, `portfolio-engine/src/accounting.rs`.
- Fee and movement facts' contents: `portfolio/src/change.rs`. Risk reads the waiting amount: `risk-engine/src/holdings.rs`.
- Bounded resumable comparison, frozen view, late input gives unaligned, report age expiry asks a halt, foreign evidence cannot hide position or cash differences: `portfolio/src/reconcile.rs`, `portfolio-engine/src/report.rs`.
- One input per turn, fill booked before subscribers, holds applied before each strategy call and at the end, cancels not judged, notification timer one nanosecond after now: `node/src/turn.rs`, `strategy-engine/src/run.rs`.
- Committed dispatch capability made only by the runtime; transport results return as inputs: `node-runtime/src/dispatch.rs`.
- Open engine questions (1698-1725): nothing found beyond the modify point above.

Not checked: nothing was built or run. The test lists (1297-1300, 1532-1548) were not matched test by test. `node/src/{wire,state,message,schedule}.rs` were read only for what these sections and the snapshot restore touch. Individual slice rows E1-E23 were not verified one by one.

### Proof and base types

- Quote fill rules, trades unused, no price improvement: rust/crates/sim-venue/src/venue.rs
- Bar fill rule (eligibility, open or limit, participation), deadline cancel, grid refusals using the same `InstrumentSpec::check_order` as risk: sim-venue/src/venue.rs, risk-engine/src/check.rs
- No random faults, script matched in command order: sim-venue/src/script.rs
- No I/O or async runtime in the simulator; query answers and report row count: sim-venue/src/venue/queries.rs
- Contract checks listed at :1880-1897 exist: venue-contract/src/{checks,faults,recovery,track}.rs
- CSV read with the `csv` crate, exact column names, refusals with file and row, no sorting or repair: backtest/src/read.rs
- Timers first, then venue, then data; simulated clock; refusal of a journal with another manifest: backtest/src/run.rs
- Self-check from genesis and a snapshot: backtest/src/verify.rs
- Report files, summary fields, schema version, no ratio: backtest/src/report.rs
- Both example rules, limit orders, required settings, expected-report tests: example-strategies/src, tests/run.rs
- Id types, capacities, `InvalidId`, JSON string form: ids/src
- Fixed-point types, ranges, checked arithmetic, lossless conversion, migration method names: money/src/fixed.rs, instruments/src/spec.rs
- `Timestamp`, `Clock`, real and simulated clock, millisecond rounding: clock/src
- Market-data header and events, size tests: market-data/src/lib.rs, tests/events.rs
- Order totals, 4 unresolved commands, ledger key, duplicate and conflict, horizon, full ledger, scope and instrument check: orders/src, execution-engine/src/state.rs
- Data port and venue link (:2524-2536): node/src/message.rs `MarketData`, facts-nats, connector-client (liveness over `session`)
- Interfaces the proof needs, maintainer decisions and open questions (1980-2071): the query port, `TimedFacts` and the closing-auction default exist as written (node-runtime/src/queries.rs, sim-venue/src/{facts,venue}.rs); differences are in the proof findings above
- `venue-access` (parse values, read-only default, mismatch refuses start-up, checked by the orders client): venue-access/src/lib.rs, connector-client/src/orders_client.rs. No finding here.

Not checked: whether the connector's write routes authenticate (the connector is not in this repository); the proof slice table row by row (:2014-2029), covered by the design-status finding; whether any test was passing, since nothing was run. The README quick start and CI workflows were not read.

### Adapters

- Order sending: one write per command, no retry, no proxy or redirect, per-call timeout, command id and client order id forwarded, place carries venue, account and instrument (connector-client/src/orders_client.rs, http.rs).
- `orders_client.access` is compared with `GET /v1/access` and a mismatch refuses start; a read-only client sends nothing (orders_client.rs; venue-access/src/lib.rs).
- Query: read-only, retried with `busy` honoured, bounded by `query_timeout`; "not found" is `CommandNotFound` only with `absence_is_final`, else `NotSeen` (query_client/answer.rs).
- Connector contract checks exist for idempotency, conflict, durability across restart and read-only routes (connector-client/src/contract.rs, fake.rs).
- Data client: `IngressCounter` numbering, retry defaults 3 attempts and 1 s to 30 s, contract compared and never applied, no interpolation, no replay after restart (data_client.rs, data_client/read.rs).
- `facts-nats`: publisher bound by subject, source never taken from the payload, undecodable or unknown parked, acknowledgement after commit, redelivery returns the original turn, `max_deliveries` default 5 (inbound.rs, settings.rs; node-runtime/src/bridge.rs).
- Projections: five table groups, cursor in the same transaction, rebuild, unknown schema version refused, `enabled` false, `batch` 500 with whole turns, nothing reads them to decide (projections-postgres/src/lib.rs).
- Audit: derived from the journal, hash chain, `audit-verify` names the first bad row, `AuditMonitor` under venue `audit-log`, 30 s stall, node-wide halt `Reason::AuditLog`, production chain halts at `Start` until a healthy reading when composed with a monitor, narrowing kinds refused, `max_lag` required (audit/mod.rs, audit/monitor.rs, controls-engine/src/watch.rs, node/src/production/controls.rs).
- Notifier: stable id from stream and position, allow-listed payload, minimum severity default `warning` (notify-http).
- Approval: Ed25519-signed request with expiry and nonce, one `unauthorised` answer, "not published" is an error, `max_age` 60 s, loopback only (approval-http).
- Closes file: exact decimals, whole-file read, refusal by row number, conflicting duplicate refused, `poll_interval` default 60 s (closes-file/src).
- Secret and token files are refused if group or others can read them (connector-client, facts-nats, notify-http).
- Adapter maintainer decisions and open questions (2485-2523): the audit head is exported only when `export_head` is set, as decision 8 says (projections-postgres/src/audit/mod.rs); decision 4 is in R84.
- `connector-wire`: exact decimals as text, `deny_unknown_fields`, `v1` path, golden fixtures. `ibkr-mapping`: pure, with pacing, hours and window code. No node or engine crate depends on an adapter crate named here; rust/dependency-policy.json classifies them as adapters.

Not checked: nothing was built or run, including the service-backed tests; the contract test lists in the section were not matched case by case against test files; `ibkr-mapping` field mappings and `connector-wire` fixtures were not reviewed line by line.

## Existing checks

Run on the reviewed commit; all passed.

| Command | Result |
|---|---|
| `cargo fmt --all --check` (in `rust/`) | passed |
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | passed |
| `cargo test --workspace --locked` | 1287 passed, 0 failed, 61 ignored |
| `python3 -m unittest discover -s scripts -p 'test_*.py'` | passed |
| `python3 scripts/check_tracked_files.py` | passed |
| `python3 scripts/check_decision_dependencies.py` | passed |
| `python3 scripts/check_config_reference.py` | passed |

Not run: the ignored tests that need PostgreSQL or NATS, the instruction-count and wall-clock benchmarks, the fuzz build and the documentation site build.

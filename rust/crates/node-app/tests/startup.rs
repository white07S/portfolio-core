//! A stored node held at start-up: the rows Reconciliation and Activation of the design's "Proof
//! before a place leaves". Each case changes one condition of the run that passes, reads from the
//! journal why nothing was cleared, and then puts the condition right.

use connector_client::fake::FakeConnector;
use controls_engine::DecisionCode;
use node::ReconciliationResult as OrdersResult;
use orders::Status;
use portfolio_engine::ReportResult as BooksResult;

use super::jetstream::{Jet, Tapped, settle};
use super::shadow::{never_sent, nothing_written, returned, second_book, writable};
use super::*;

/// Buys for the first account, shortly after each bar it sees and after an order of its own is
/// filled or rejected, once it is not halted.
struct BuyEachBar;

impl Strategy for BuyEachBar {
    fn on_event<O: Output>(
        &self,
        context: &StrategyContext<'_>,
        state: &mut [u8],
        out: &mut Emitter<'_, O>,
    ) -> Result<(), StrategyFault> {
        let soon = Timestamp::from_unix_nanos(context.now.unix_nanos() + 500_000_000);
        match context.event {
            StrategyEvent::Observation(_) => {
                out.schedule_timer(0, soon)?;
            }
            // A restarted node sees no new bar before the next one closes.
            StrategyEvent::Order(order) if matches!(order.status, Status::Filled | Status::Rejected) => {
                out.schedule_timer(0, soon)?;
            }
            StrategyEvent::Timer { .. } if context.trading == strategy_engine::Trading::Halted => {
                out.schedule_timer(0, soon)?;
            }
            StrategyEvent::Timer { .. } => {
                state[0] += 1;
                out.place(Proposal {
                    client_order_id: ClientOrderId::new(format!("order-{}", state[0])).unwrap(),
                    account: of_account("main"),
                    instrument: InstrumentId::new("ACME").unwrap(),
                    side: OrderSide::Buy,
                    quantity: Quantity::from_decimal(Decimal::from(10)).unwrap(),
                    limit: Price::from_decimal(Decimal::from(10)).unwrap(),
                    phase: PhaseId {
                        session: SessionId::new(1),
                        occurrence: 2,
                        phase: ExecutionPhase::Continuous,
                    },
                    deadline: Timestamp::from_unix_nanos(context.now.unix_nanos() + 600_000_000_000),
                })?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn of_account(account: &str) -> orders::Scope {
    orders::Scope::new("XNAS", account).unwrap()
}

fn usd() -> Currency {
    Currency::new("USD", 2).unwrap()
}

fn cash(amount: i64) -> ReconciliationRow {
    ReconciliationRow::Cash(Balance::new(Decimal::from(amount), usd()))
}

fn position(quantity: i64) -> ReconciliationRow {
    ReconciliationRow::Position(ReportedPosition {
        instrument: InstrumentId::new("ACME").unwrap(),
        quantity: Decimal::from(quantity),
        currency: usd(),
    })
}

/// An open order that the node never placed, for execution's comparison. The books compare no
/// orders.
fn strange_order() -> ReconciliationRow {
    ReconciliationRow::Order {
        client_order_id: ClientOrderId::new("strange-1").unwrap(),
        venue_order_id: ids::VenueOrderId::new("strange-1").unwrap(),
        quantity: Quantity::from_decimal(Decimal::ONE).unwrap(),
        filled: money::Size::ZERO,
        phase: PhaseId {
            session: SessionId::new(1),
            occurrence: 2,
            phase: ExecutionPhase::Continuous,
        },
    }
}

/// The run that passes, one step at a time, against a connector that would take a command.
struct Stored {
    node: Node<Jet>,
    driver: Driver<BuyEachBar, Tapped>,
    connector: FakeConnector,
    commands: u32,
    bars: u32,
    /// The turns before this one were an earlier process's.
    since: usize,
}

impl Stored {
    /// A started node, which holds itself until the operator releases it.
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    /// The same with `configure` applied to the document.
    async fn with(configure: impl FnOnce(&mut Value)) -> Self {
        let connector = writable().await;
        let mut node = Node::jetstream(30_000).await;
        node.document["orders_client"]["endpoint"] = json!(connector.endpoint());
        node.document["orders_client"]["query_endpoint"] = json!(connector.endpoint());
        configure(&mut node.document);
        let driver = node.start_with(BuyEachBar).await;
        let mut stored = Self {
            node,
            driver,
            connector,
            commands: 0,
            bars: 1,
            since: 0,
        };
        stored.run().await;
        stored.assert_start_up_hold();
        stored
    }

    /// The process ends and another one starts from the journal.
    async fn restart(mut self) -> Self {
        let since = self.turns().await.len();
        self.driver.runner.into_journal().close().await.unwrap();
        drop(self.driver.inbound);
        let driver = self.node.start_with(BuyEachBar).await;
        let mut next = Self {
            driver,
            since,
            ..self
        };
        next.run().await;
        next.assert_start_up_hold();
        next
    }

    async fn run(&mut self) {
        run(&mut self.driver, &mut Sources::default()).await;
    }

    async fn feed(&mut self, feed: Box<Feed>) {
        let mut sources = Sources::default();
        sources.sources.push(feed);
        run(&mut self.driver, &mut sources).await;
    }

    fn now(&self) -> i64 {
        self.node.clock.0.load(Ordering::SeqCst)
    }

    fn pass_time(&self, nanos: i64) {
        self.node.clock.0.fetch_add(nanos, Ordering::SeqCst);
    }

    /// The connector reports its session up.
    async fn connect(&mut self) {
        self.feed(local(4, [session("XNAS")])).await;
    }

    async fn audit(&mut self, healthy: bool) {
        let status = VenueFact::SessionStatus {
            venue: VenueId::new("audit-log").unwrap(),
            connected: healthy,
        };
        self.feed(local(11, [Input::Venue(status)])).await;
    }

    /// The data client recovers the newest closed bar.
    async fn bar(&mut self) {
        self.bars += 1;
        self.feed(local(1, [newest_bar(self.bars)])).await;
    }

    /// A connected session, a healthy audit log and a reference.
    async fn ready(&mut self) {
        self.connect().await;
        self.audit(true).await;
        self.bar().await;
        // A report has to be later than the start-up hold.
        self.pass_time(1_000_000);
    }

    /// The operator's command, over the broker.
    async fn command(&mut self, command: OperatorCommand) -> CommandId {
        self.commands += 1;
        let id = format!("command-{}", self.commands);
        let expires = self.now() / 1_000_000 + 1_000;
        let before = outcomes(&mut self.driver).len();
        self.node
            .stream
            .publish("facts.operators", operator_until(&id, command, expires))
            .await;
        settle(&mut self.driver, before + 1).await;
        CommandId::new(id).unwrap()
    }

    /// The operator asks for a report of `name`.
    async fn ask(&mut self, name: &str) -> CommandId {
        let scope = contracts::AccountScope {
            venue: VenueId::new("XNAS").unwrap(),
            account: AccountId::new(name).unwrap(),
        };
        self.command(OperatorCommand::Reconcile { scope }).await
    }

    /// A report of `name` that the venue observes now and ends at once.
    async fn report_of(
        &mut self,
        name: &str,
        rows: Vec<ReconciliationRow>,
        complete: node::Completeness,
    ) -> CommandId {
        let request_id = self.ask(name).await;
        let cutoff = Timestamp::from_unix_nanos(self.now());
        let answer = report_answer(request_id, of_account(name), rows, cutoff, complete);
        self.feed(answer).await;
        request_id
    }

    /// A complete report of the opening cash, which agrees with an untouched book.
    async fn report(&mut self, name: &str) -> CommandId {
        self.report_of(name, vec![cash(10_000)], node::Completeness::ALL)
            .await
    }

    async fn turns(&mut self) -> Vec<DurableTurn<CommandData>> {
        journal(&self.node, &mut self.driver).await
    }

    /// How the books' comparison of a report and execution's of its order report ended.
    async fn results(&mut self, request: CommandId) -> (Option<BooksResult>, Option<OrdersResult>) {
        let (mut books, mut orders) = (None, None);
        for turn in self.turns().await {
            for output in turn.outputs() {
                match output.payload() {
                    OutputData::Fact(Fact::BookReport(summary)) if summary.request_id == request => {
                        books = Some(summary.result);
                    }
                    OutputData::Fact(Fact::Reconciliation { request_id, result })
                        if *request_id == request =>
                    {
                        orders = Some(*result);
                    }
                    _ => {}
                }
            }
        }
        (books, orders)
    }

    /// What the journal records about the operator's command `id`.
    async fn decisions(&mut self, id: CommandId) -> Vec<DecisionCode> {
        let turns = self.turns().await;
        let of_command = |turn: &&DurableTurn<CommandData>| matches!(turn.input().payload().0, Input::Operator(input) if input.command_id == id);
        decisions(turns.iter().filter(of_command))
    }

    async fn release(&mut self) -> Vec<DecisionCode> {
        let id = self.command(release_startup()).await;
        self.decisions(id).await
    }

    /// The release is refused for `why`, the hold stays and nothing is cleared.
    async fn refused(&mut self, why: DecisionCode) {
        assert_eq!(self.release().await, [why], "{:?}", super::held(&self.driver));
        // Long enough for the strategy to have ordered, had the node let it.
        self.pass_time(600_000_000);
        self.run().await;
        self.assert_start_up_hold();
        self.assert_nothing_cleared().await;
    }

    fn assert_start_up_hold(&self) {
        assert!(
            holds(&self.driver, Reason::Startup),
            "{:?}",
            super::held(&self.driver)
        );
    }

    /// Since this process started no place command is committed, its port was given nothing and
    /// the connector counted none.
    async fn assert_nothing_cleared(&mut self) {
        let turns = self.turns().await;
        assert_eq!(issued(&turns[self.since..]), []);
        assert_eq!(given(&mut self.driver), []);
        nothing_written(&self.connector).await;
    }

    /// The release is taken and the order that follows is approved, committed and withheld.
    async fn passes(mut self) {
        assert_eq!(
            self.release().await,
            [DecisionCode::HoldReleased],
            "{:?}",
            super::held(&self.driver)
        );
        self.release_findings().await;
        let request = self.order().await;
        self.approve(request).await;
        self.run().await;

        let turns = self.turns().await;
        let placed = issued(&turns[self.since..]);
        assert_eq!(placed.len(), 1, "{:?}", super::held(&self.driver));
        assert_eq!(given(&mut self.driver), placed);
        let [withheld, _] = returned(&turns[self.since..]);
        assert_eq!(withheld, [(placed[0], node::Code::ShadowWithheld)]);
        assert_eq!(never_sent(&turns, placed[0]).len(), 1);
        nothing_written(&self.connector).await;
        self.close().await;
    }

    /// An operator releases what was found on the way: the hold of the bar that was missed
    /// before the first one came, and those of a report that differed. Each is named as the
    /// journal names it.
    async fn release_findings(&mut self) {
        let mut found = Vec::new();
        for turn in self.turns().await {
            for output in turn.outputs() {
                let OutputData::Fact(Fact::Hold(change)) = output.payload() else {
                    continue;
                };
                let hold = change.hold;
                if !matches!(hold.reason, node::Reason::Finding { .. } | node::Reason::Fault(_))
                    || hold.source == node::Engine::Kernel
                {
                    continue;
                }
                // As the journal writes a hold: the names are those of an operator's command.
                let written = serde_json::to_value(OutputData::<CommandData>::HoldRequest(hold)).unwrap();
                let named = &written["hold_request"];
                let release = json!({"release_hold":
                    {"source": named["source"], "scope": named["scope"], "reason": named["reason"]}});
                if change.placed && !found.contains(&release) {
                    found.push(release);
                }
            }
        }
        for release in found {
            self.command(serde_json::from_value(release).unwrap()).await;
        }
    }

    /// Run until the strategy's order waits for its approval.
    async fn order(&mut self) -> node::ApprovalFact {
        let before = self.turns().await.len();
        // After a restart the strategy first hears of its earlier order, a change at a time.
        for _ in 0..10 {
            self.pass_time(600_000_000);
            self.run().await;
            let turns = self.turns().await;
            if let Some(request) = approval_requests(&turns[before..]).next() {
                return request;
            }
        }
        panic!("no approval request: {:?}", super::held(&self.driver));
    }

    async fn approve(&mut self, request: node::ApprovalFact) {
        self.commands += 1;
        let id = format!("approval-{}", self.commands);
        let decision = granted(&id, request, self.now() + 60_000_000_000);
        let before = outcomes(&mut self.driver).len();
        self.node.stream.publish("facts.approvals", decision).await;
        settle(&mut self.driver, before + 1).await;
    }

    async fn close(self) {
        self.driver.runner.into_journal().close().await.unwrap();
        self.node.close().await;
    }
}

fn approval_requests(turns: &[DurableTurn<CommandData>]) -> impl Iterator<Item = node::ApprovalFact> {
    turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter_map(|output| match output.payload() {
            OutputData::Fact(Fact::Approval(request))
                if request.status == controls_engine::ApprovalStatus::Pending =>
            {
                Some(*request)
            }
            _ => None,
        })
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_before_any_report() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_while_one_of_two_books_has_no_report() {
    let mut stored = Stored::with(second_book).await;
    stored.ready().await;
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("second").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_a_report_whose_cutoff_is_too_old() {
    let mut stored = Stored::new().await;
    stored.connect().await;
    stored.audit(true).await;
    stored.pass_time(1_000_000);
    // The venue observed the account when it was asked, and the end came after the longest age.
    let request = stored.ask("main").await;
    let cutoff = Timestamp::from_unix_nanos(stored.now());
    stored.pass_time(300_000_000_000);
    let answer = report_answer(
        request,
        of_account("main"),
        vec![cash(10_000)],
        cutoff,
        node::Completeness::ALL,
    );
    stored.feed(answer).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Stale), Some(OrdersResult::Agreed))
    );
    stored.bar().await;
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_a_report_that_is_not_complete() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    let complete = node::Completeness {
        positions: false,
        ..node::Completeness::ALL
    };
    let request = stored.report_of("main", vec![cash(10_000)], complete).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Incomplete), Some(OrdersResult::Agreed))
    );
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_a_report_that_lacks_a_row_its_end_names() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    let request = stored.ask("main").await;
    let cutoff = Timestamp::from_unix_nanos(stored.now());
    let rows = vec![cash(10_000), strange_order()];
    let mut answer = report_answer(request, of_account("main"), rows, cutoff, node::Completeness::ALL);
    // The end names two rows, and the order's row never comes.
    answer.inputs.remove(1);
    stored.feed(answer).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Incomplete), Some(OrdersResult::Incomplete))
    );
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_a_report_whose_position_differs() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    let rows = vec![cash(10_000), position(3)];
    let request = stored.report_of("main", rows, node::Completeness::ALL).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Differs), Some(OrdersResult::Agreed))
    );
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_on_an_order_report_with_an_order_the_node_never_placed() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    let rows = vec![cash(10_000), strange_order()];
    let request = stored.report_of("main", rows, node::Completeness::ALL).await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Differs))
    );
    stored.refused(DecisionCode::ReleaseOrderReportNotAgreed).await;

    stored.report("main").await;
    stored.passes().await;
}

/// The order's fill, in these parts, as the connector publishes it.
async fn fill_in_parts(stored: &mut Stored, parts: &[i64]) -> Vec<ReconciliationRow> {
    let mut rows = Vec::new();
    for (number, part) in parts.iter().enumerate() {
        let id = format!("exec-{number}");
        let Event::OrderFilled(mut filled) = fill("USD") else {
            unreachable!()
        };
        filled.execution_id = ExecutionId::new(&id).unwrap();
        filled.quantity = part.to_string();
        let delivery = envelope(&id, "connector", Event::OrderFilled(filled));
        stored
            .node
            .stream
            .admit(&mut stored.driver, "facts.connector", delivery)
            .await;
        rows.push(ReconciliationRow::Execution(orders::Execution {
            scope: of_account("main"),
            instrument: InstrumentId::new("ACME").unwrap(),
            client_order_id: ClientOrderId::new("order-1").unwrap(),
            side: OrderSide::Buy,
            fill: orders::Fill {
                execution_id: ExecutionId::new(&id).unwrap(),
                quantity: Quantity::from_decimal(Decimal::from(*part)).unwrap(),
                price: Price::from_decimal(Decimal::from(10)).unwrap(),
                executed_at: Timestamp::from_unix_nanos(NOW),
            },
            currency: usd(),
        }));
    }
    rows
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_while_the_comparison_of_the_order_report_is_pending() {
    // One row or order to a turn.
    let mut stored =
        Stored::with(|document| document["execution"]["capacity"]["report_step"] = json!(1)).await;
    // An order filled before the restart gives the next report something to compare.
    stored.ready().await;
    stored.report("main").await;
    assert_eq!(stored.release().await, [DecisionCode::HoldReleased]);
    stored.release_findings().await;
    let request = stored.order().await;
    // The turn that commits the command is driven without its dispatch: shadow delivery would
    // close the order as never sent, and no venue could then fill it.
    let decision = granted("approval-fill", request, stored.now() + 60_000_000_000);
    stored
        .node
        .stream
        .admit(&mut stored.driver, "facts.approvals", decision)
        .await;
    let mut rows = fill_in_parts(&mut stored, &[4, 3, 3]).await;

    let mut stored = stored.restart().await;
    stored.ready().await;
    rows.extend([cash(9_900), position(10)]);
    let request = stored.ask("main").await;
    let cutoff = Timestamp::from_unix_nanos(stored.now());
    let mut sources = Sources::default();
    sources.sources.push(report_answer(
        request,
        of_account("main"),
        rows,
        cutoff,
        node::Completeness::ALL,
    ));
    let limit = Duration::from_secs(60);
    tokio::time::timeout(limit, async {
        while !comparing(&stored.driver) {
            stored.driver.step(&mut sources).await.unwrap();
        }
    })
    .await
    .expect("the comparison never began");
    // The node holds the release before its next turn, and takes turns with the comparison.
    let release = operator_until(
        "release-pending",
        release_startup(),
        stored.now() / 1_000_000 + 1_000,
    );
    let before = outcomes(&mut stored.driver).len();
    stored
        .node
        .hand_over(&mut stored.driver, &mut sources, "facts.operators", release)
        .await;
    tokio::time::timeout(limit, async {
        while outcomes(&mut stored.driver).len() == before {
            stored.driver.step(&mut sources).await.unwrap();
        }
    })
    .await
    .expect("the release was never admitted");
    assert!(
        comparing(&stored.driver),
        "the comparison ended before the release"
    );
    assert_eq!(stored.results(request).await, (Some(BooksResult::Agreed), None));
    let id = CommandId::new("release-pending").unwrap();
    assert_eq!(
        stored.decisions(id).await,
        [DecisionCode::ReleaseOrderReportNotAgreed]
    );
    stored.assert_start_up_hold();
    stored.assert_nothing_cleared().await;

    // The rest of the same comparison.
    stored.run().await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Agreed))
    );
    stored.passes().await;
}

fn comparing(driver: &Driver<BuyEachBar, Tapped>) -> bool {
    driver.runner.node().read(|state| {
        let execution = state.get().views().execution;
        let report = execution.get().report();
        report.is_some_and(|report| report.comparison.is_some())
    })
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_with_an_order_of_unknown_outcome() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    stored.report("main").await;
    assert_eq!(stored.release().await, [DecisionCode::HoldReleased]);
    stored.release_findings().await;
    let request = stored.order().await;
    let decision = granted("approval-lost", request, stored.now() + 60_000_000_000);
    stored
        .node
        .stream
        .admit(&mut stored.driver, "facts.approvals", decision)
        .await;

    // The process ends before the place is dispatched, so its outcome is unknown.
    let mut stored = stored.restart().await;
    stored.ready().await;
    let request = stored.report("main").await;
    assert_eq!(
        stored.results(request).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Differs))
    );
    stored.refused(DecisionCode::ReleaseStartupNotReconciled).await;

    let rejected = Event::OrderRejected(contracts::OrderRejected {
        venue: VenueId::new("XNAS").unwrap(),
        account: AccountId::new("main").unwrap(),
        client_order_id: ClientOrderId::new("order-1").unwrap(),
        code: contracts::RejectCode::UnknownOrder,
    });
    let before = outcomes(&mut stored.driver).len();
    let delivery = envelope("rejected-1", "connector", rejected);
    stored.node.stream.publish("facts.connector", delivery).await;
    settle(&mut stored.driver, before + 1).await;
    // The outcome is settled, and the orders still differed in the last report.
    stored.refused(DecisionCode::ReleaseOrderReportNotAgreed).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn the_halves_of_two_reports_release_nothing() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    // The books agree with the first report, and the orders do not.
    let rows = vec![cash(10_000), strange_order()];
    let first = stored.report_of("main", rows, node::Completeness::ALL).await;
    assert_eq!(
        stored.results(first).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Differs))
    );
    // The orders agree with the second one, which says too little for the books.
    let complete = node::Completeness {
        positions: false,
        ..node::Completeness::ALL
    };
    let second = stored.report_of("main", vec![cash(10_000)], complete).await;
    assert_eq!(
        stored.results(second).await,
        (Some(BooksResult::Incomplete), Some(OrdersResult::Agreed))
    );
    stored.refused(DecisionCode::ReleaseOrderReportNotAgreed).await;

    stored.report("main").await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn after_a_failed_turn_only_a_report_asked_for_after_it_counts() {
    // Room for the missed bar's hold and one halt of the operator.
    let mut stored = Stored::with(|document| document["controls"]["capacity"]["holds"] = json!(2)).await;
    stored.ready().await;
    let earlier = stored.ask("main").await;
    let account = OperatorScope::Account(contracts::AccountScope {
        venue: VenueId::new("XNAS").unwrap(),
        account: AccountId::new("main").unwrap(),
    });
    stored.command(OperatorCommand::Halt { scope: account }).await;
    // No room for a second halt: its turn fails.
    let scope = OperatorScope::Strategy(1);
    let halt = stored.command(OperatorCommand::Halt { scope }).await;
    let turns = stored.turns().await;
    let failed = turns
        .iter()
        .find(|turn| matches!(turn.input().payload().0, Input::Operator(input) if input.command_id == halt))
        .unwrap();
    assert_eq!(failed.footer().disposition, journal::Disposition::NotApplied);
    let fault = Reason::Fault(node::Code::CapacityReached as u16);
    assert!(holds(&stored.driver, fault), "{:?}", super::held(&stored.driver));

    // Its cutoff is after the failure, and it was asked for before.
    stored.pass_time(1_000_000);
    let cutoff = Timestamp::from_unix_nanos(stored.now());
    let answer = report_answer(
        earlier,
        of_account("main"),
        vec![cash(10_000)],
        cutoff,
        node::Completeness::ALL,
    );
    stored.feed(answer).await;
    assert_eq!(
        stored.results(earlier).await,
        (Some(BooksResult::Agreed), Some(OrdersResult::Agreed))
    );
    let release_fault = OperatorCommand::ReleaseHold {
        source: HoldSource::Kernel,
        scope: OperatorScope::Node,
        reason: HoldReason::Fault("capacity_reached".into()),
    };
    let release = stored.command(release_fault.clone()).await;
    assert_eq!(
        stored.decisions(release).await,
        [DecisionCode::ReleaseFaultInputsUnresolved]
    );
    assert!(holds(&stored.driver, fault));
    stored.assert_start_up_hold();
    stored.assert_nothing_cleared().await;

    stored.report("main").await;
    let release = stored.command(release_fault).await;
    assert_eq!(stored.decisions(release).await, [DecisionCode::HoldReleased]);
    stored
        .command(OperatorCommand::ReleaseHold {
            source: HoldSource::Controls,
            scope: account,
            reason: HoldReason::Operator,
        })
        .await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_without_a_connected_reading_since_the_start() {
    let mut stored = Stored::new().await;
    stored.audit(true).await;
    stored.bar().await;
    stored.pass_time(1_000_000);
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupSessionUnusable).await;

    stored.connect().await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_without_a_healthy_reading_of_the_audit_log() {
    let mut stored = Stored::new().await;
    stored.connect().await;
    stored.bar().await;
    stored.pass_time(1_000_000);
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupAuditLog).await;
    assert!(holds(&stored.driver, Reason::AuditLog));

    stored.audit(true).await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_without_a_reference_that_is_usable_or_closed() {
    let mut stored = Stored::new().await;
    stored.connect().await;
    stored.audit(true).await;
    stored.pass_time(1_000_000);
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupDataUnusable).await;

    stored.bar().await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn no_release_without_a_required_activation_grant() {
    let mut stored = Stored::with(|document| {
        let policy = document["controls"]["approval_policy"].as_array_mut().unwrap();
        policy.push(
            json!({"scope": {"scope": "account", "venue": "XNAS", "account": "main"},
            "policy": "each_activation"}),
        );
    })
    .await;
    stored.ready().await;
    stored.report("main").await;
    stored.refused(DecisionCode::ReleaseStartupNotApproved).await;

    let turns = stored.turns().await;
    let asked = approval_requests(&turns).last().expect("an activation request");
    stored.approve(asked).await;
    stored.passes().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL with role and schema creation and NATS with JetStream"]
async fn an_audit_reading_that_turns_unhealthy_after_the_release_holds_the_node() {
    let mut stored = Stored::new().await;
    stored.ready().await;
    stored.report("main").await;
    assert_eq!(stored.release().await, [DecisionCode::HoldReleased]);
    stored.release_findings().await;
    let request = stored.order().await;
    let before = stored.turns().await.len();

    stored.audit(false).await;
    assert!(
        holds(&stored.driver, Reason::AuditLog),
        "{:?}",
        super::held(&stored.driver)
    );
    stored.approve(request).await;
    stored.run().await;
    let turns = stored.turns().await;
    let placed = turns[before..]
        .iter()
        .flat_map(|turn| turn.outputs())
        .any(|output| {
            matches!(output.payload(), OutputData::Fact(Fact::Hold(change))
            if change.placed && change.hold.reason == node::Reason::AuditLog)
        });
    assert!(placed, "the journal records no placing of the audit hold");
    // The reading places the hold, which withdraws the request; the approval then finds it gone.
    assert_eq!(
        decisions(&turns[before..]),
        [
            DecisionCode::FindingRaised,
            DecisionCode::ApprovalStale,
            DecisionCode::ApprovalStale,
        ]
    );
    assert!(holds(&stored.driver, Reason::AuditLog));
    stored.assert_nothing_cleared().await;
    stored.close().await;
}

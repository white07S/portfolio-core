//! A restored run of the full profile: what the process before it had not learned is asked
//! again, once, and nothing is sent.

use std::sync::atomic::AtomicUsize;

use node_runtime::{QueryAnswer, VenueQueries};

use super::*;

/// The venue, keeping what it was asked. It gives no more than `parts` of its answers.
struct Recorded {
    venue: SimOrders,
    asked: Arc<Mutex<Vec<Query>>>,
    parts: Arc<AtomicUsize>,
}

impl VenueQueries for Recorded {
    fn ask(&mut self, query: Query) {
        self.asked.lock().unwrap().push(query);
        self.venue.ask(query);
    }

    fn poll_answer(&mut self, context: &mut Context<'_>) -> Poll<QueryAnswer> {
        if self.parts.load(Ordering::SeqCst) == 0 {
            return Poll::Pending;
        }
        let part = self.venue.poll_answer(context);
        if part.is_ready() {
            self.parts.fetch_sub(1, Ordering::SeqCst);
        }
        part
    }

    fn waiting(&self) -> usize {
        self.venue.waiting()
    }
}

/// What one run asked its venue, and how many parts of the answers it may still hear.
struct Watched {
    asked: Arc<Mutex<Vec<Query>>>,
    parts: Arc<AtomicUsize>,
}

impl Watched {
    fn asked(&self) -> Vec<Query> {
        self.asked.lock().unwrap().clone()
    }
}

/// A venue that hears `parts` parts of its answers, holding the order if it received it.
fn watched(received: Option<orders::Command>, parts: usize) -> (Sources, Watched) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let parts = Arc::new(AtomicUsize::new(parts));
    let venue = Recorded {
        venue: simulated(received),
        asked: asked.clone(),
        parts: parts.clone(),
    };
    (
        asking(Queries::new(venue, SourceTag::new(QUERIES))),
        Watched { asked, parts },
    )
}

fn lookup(command_id: &CommandId) -> Query {
    Query::Command {
        scope: orders::Scope::new("XNAS", "main").unwrap(),
        command_id: *command_id,
        client_order_id: ClientOrderId::new("order-1").unwrap(),
    }
}

/// End the process, with a snapshot of what it committed or without one.
async fn end(mut driver: Full, snapshot: bool) {
    if snapshot {
        driver.runner.store_snapshot().await.unwrap();
    }
    driver.runner.into_journal().close().await.unwrap();
}

/// One turn of a delivery or a local source, with no dispatch after it.
async fn turn_only(driver: &mut Full, mut sources: Sources) {
    driver
        .inbound
        .as_mut()
        .unwrap()
        .turn_with(&mut driver.runner, &mut sources)
        .await
        .unwrap();
}

/// The commands the whole journal holds: the node's order and, after a cancel, that.
fn commands(turns: &[DurableTurn<CommandData>]) -> usize {
    turns
        .iter()
        .flat_map(|turn| turn.outputs())
        .filter(|output| matches!(output.payload(), OutputData::Command(_)))
        .count()
}

/// An operator's command that is still current after a restart.
fn current(id: &str, command: OperatorCommand) -> Vec<u8> {
    let event = Event::OperatorCommand(OperatorCommanded {
        command_id: CommandId::new(id).unwrap(),
        principal: 1,
        expires_at_ms: ASKED / 1_000_000 + 60_000,
        command,
    });
    envelope(id, "operators", event)
}

/// Where the process before the one under test ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    /// The command is still owed: the turn that returns it asks, and so would the restore.
    Owed,
    /// The outcome is committed as unknown and the venue was never asked.
    BeforeAsking,
    /// The venue was asked and no part of its answer was heard.
    AfterAsking,
    /// The command was accepted and the venue has not acknowledged the order.
    Unacknowledged,
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_restored_node_asks_each_unanswered_place_once() {
    use Ended::{AfterAsking, BeforeAsking, Owed, Unacknowledged};
    for ended in [Owed, BeforeAsking, AfterAsking, Unacknowledged] {
        for snapshot in [false, true] {
            let case = format!("{ended:?}, snapshot {snapshot}");
            let node = Node::new().await;
            let mut driver = node.trading().await;
            let command: orders::Command = journal(&node, &mut driver)
                .await
                .iter()
                .flat_map(|turn| turn.outputs())
                .find_map(|output| match output.payload() {
                    OutputData::Command(command) => Some(command.clone().into()),
                    _ => None,
                })
                .expect("a committed command");
            let expected = lookup(command.command_id());
            match ended {
                Owed => end(driver, snapshot).await,
                Unacknowledged => {
                    let delivered = Input::Venue(VenueFact::CommandDelivery {
                        command_id: *command.command_id(),
                        client_order_id: ClientOrderId::new("order-1").unwrap(),
                        outcome: orders::CommandOutcome::Success,
                    });
                    let mut sources = Sources::default();
                    sources.sources.push(local(CONNECTOR, [delivered]));
                    turn_only(&mut driver, sources).await;
                    end(driver, snapshot).await;
                }
                BeforeAsking | AfterAsking => {
                    end(driver, false).await;
                    let mut driver = node.start().await;
                    let (mut sources, venue) = watched(Some(command.clone()), 0);
                    if ended == BeforeAsking {
                        sources = Sources::default();
                    }
                    run(&mut driver, &mut sources).await;
                    let asked = if ended == AfterAsking {
                        vec![expected]
                    } else {
                        vec![]
                    };
                    assert_eq!(venue.asked(), asked, "{case}");
                    end(driver, snapshot).await;
                }
            }

            let mut driver = node.start().await;
            let before = journal(&node, &mut driver).await.len();
            let (mut sources, venue) = watched(Some(command), usize::MAX);
            // The replay asked nothing.
            assert_eq!(venue.asked(), [], "{case}");
            let turns = until(&node, &mut driver, &mut sources, |turns| {
                answers(&turns[before..]).len() == 2
            })
            .await;
            assert_eq!(venue.asked(), [expected], "{case}");
            assert_eq!(
                order_status(&driver),
                Some(orders::Status::PartiallyFilled),
                "{case}"
            );
            assert_eq!(commands(&turns), 1, "{case}");
            end(driver, snapshot).await;

            // An answered lookup is not asked again.
            let mut driver = node.start().await;
            let (mut sources, venue) = watched(None, usize::MAX);
            run(&mut driver, &mut sources).await;
            assert_eq!(venue.asked(), [], "{case}");
            assert_eq!(commands(&journal(&node, &mut driver).await), 1, "{case}");
            end(driver, false).await;
            node.db.close().await;
        }
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_restored_node_asks_for_an_unknown_cancel_and_its_place() {
    for snapshot in [false, true] {
        let node = Node::new().await;
        let driver = node.trading().await;
        end(driver, false).await;
        // The place becomes unknown, and its cancel is committed and still owed.
        let mut driver = node.start().await;
        run(&mut driver, &mut Sources::default()).await;
        let cancel = OperatorCommand::Cancel {
            client_order_id: ClientOrderId::new("order-1").unwrap(),
        };
        node.publish("facts.operators", current("cancel-1", cancel));
        turn_only(&mut driver, Sources::default()).await;
        let turns = journal(&node, &mut driver).await;
        let issued: Vec<CommandId> = turns
            .iter()
            .flat_map(|turn| turn.outputs())
            .filter_map(|output| match output.payload() {
                OutputData::Command(command) => {
                    let command: orders::Command = command.clone().into();
                    Some(*command.command_id())
                }
                _ => None,
            })
            .collect();
        let [place, cancel] = issued[..] else {
            panic!("a place and a cancel: {issued:?}");
        };
        end(driver, snapshot).await;

        // The cancel returns in a turn that asks about it, and the place is asked about once.
        for _ in 0..2 {
            let mut driver = node.start().await;
            let (mut sources, venue) = watched(None, 0);
            run(&mut driver, &mut sources).await;
            let asked = venue.asked();
            assert_eq!(asked.len(), 2, "{asked:?}");
            assert!(asked.contains(&lookup(&place)), "{asked:?}");
            assert!(asked.contains(&lookup(&cancel)), "{asked:?}");
            assert_eq!(commands(&journal(&node, &mut driver).await), 2);
            end(driver, snapshot).await;
        }
        node.db.close().await;
    }
}

/// Ask the node, as its operator, to release its startup hold.
async fn release_startup(node: &Node, driver: &mut Full, id: &str) {
    let release = OperatorCommand::ReleaseHold {
        source: HoldSource::Kernel,
        scope: OperatorScope::Node,
        reason: HoldReason::Startup,
    };
    node.publish("facts.operators", current(id, release));
    run(driver, &mut Sources::default()).await;
}

fn account() -> contracts::AccountScope {
    contracts::AccountScope {
        venue: VenueId::new("XNAS").unwrap(),
        account: AccountId::new("main").unwrap(),
    }
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL database with role and schema creation"]
async fn a_report_from_before_the_restart_is_not_continued_and_releases_nothing() {
    // Whether the run before ends midway through a report. Its set-up has a whole one.
    for midway in [true, false] {
        for snapshot in [false, true] {
            let case = format!("midway {midway}, snapshot {snapshot}");
            let mut node = Node::new().await;
            final_absence(&mut node);
            let (command, _) = unsettled(&node).await;
            let mut driver = node.start().await;
            // The venue holds the order only where its report is to have several parts.
            let received = midway.then_some(command);
            let (mut sources, venue) = watched(received.clone(), usize::MAX);
            let turns = until(&node, &mut driver, &mut sources, |turns| {
                answers(turns)
                    .iter()
                    .any(|fact| matches!(fact, VenueFact::Execution(_) | VenueFact::CommandNotFound { .. }))
            })
            .await;
            if midway {
                let before = turns.len();
                venue.parts.store(1, Ordering::SeqCst);
                reconcile(&node, "report-2");
                until(&node, &mut driver, &mut sources, |turns| {
                    !answers(&turns[before..]).is_empty()
                })
                .await;
                assert_eq!(ended(&journal(&node, &mut driver).await[before..]), []);
            }
            end(driver, snapshot).await;

            node.clock.0.store(ASKED + 1_000_000_000, Ordering::SeqCst);
            let mut driver = node.start().await;
            let before = journal(&node, &mut driver).await.len();
            let (mut sources, venue) = watched(received, usize::MAX);
            run(&mut driver, &mut sources).await;
            release_startup(&node, &mut driver, "release-3").await;
            assert!(holds(&driver, Reason::Startup), "{case}");
            assert_eq!(venue.asked(), [], "{case}");
            let turns = journal(&node, &mut driver).await;
            assert_eq!(answers(&turns[before..]), Vec::<&VenueFact>::new(), "{case}");

            // A report asked for after the restart does release it.
            if !midway {
                // The restored run has heard from neither session.
                let mut sources = Sources::default();
                sources.sources.push(local(4, [session("XNAS")]));
                sources.sources.push(local(11, [session("audit-log")]));
                run(&mut driver, &mut sources).await;
                // The reconciliation has to be later than the start-up hold.
                node.clock.0.fetch_add(1_000_000, Ordering::SeqCst);
                let scope = orders::Scope::new("XNAS", "main").unwrap();
                node.publish(
                    "facts.operators",
                    current("report-3", OperatorCommand::Reconcile { scope: account() }),
                );
                run(&mut driver, &mut Sources::default()).await;
                let request_id = CommandId::new("report-3").unwrap();
                let cash = Balance::new(Decimal::from(10_000), Currency::new("USD", 2).unwrap());
                let report = [
                    Input::Venue(VenueFact::ReconciliationRow {
                        request_id,
                        scope,
                        row: ReconciliationRow::Cash(cash),
                    }),
                    Input::Venue(VenueFact::ReconciliationEnd {
                        request_id,
                        scope,
                        rows: 1,
                        cutoff: node.clock.now(),
                        complete: node::Completeness::ALL,
                    }),
                ];
                let mut sources = Sources::default();
                sources.sources.push(local(12, report));
                run(&mut driver, &mut sources).await;
                release_startup(&node, &mut driver, "release-4").await;
                assert!(!holds(&driver, Reason::Startup), "{case}");
            }
            end(driver, false).await;
            node.db.close().await;
        }
    }
}

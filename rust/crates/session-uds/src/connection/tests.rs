#![expect(
    clippy::disallowed_methods,
    reason = "tests await the handle of every task they spawn, and read the paused clock to measure virtual time"
)]

use std::io;
use std::time::Duration;

use session::{Body, Delivered, Heartbeat, LogoutReason, Msg, SeqNum, TestReqId};
use tokio::io::AsyncWriteExt;

use clock::Clock;
use session::Timestamp;

use super::*;
use crate::config::TransportConfig;
use crate::test_support::{
    CLIENT, HB, Note, Notes, SERVER, TestClock, acceptor_config, id, initiator_config, phase, reports,
    shared, until,
};

fn conn_id() -> ConnectionId {
    ConnectionId::following(None).unwrap()
}

fn logon(now: Timestamp) -> Msg<Note> {
    Msg {
        seq: SeqNum::FIRST,
        sent_at: now,
        sender: id(CLIENT),
        target: id(SERVER),
        body: Body::Logon {
            heartbeat: Heartbeat::new(HB).unwrap(),
        },
    }
}

fn line(m: &Msg<Note>) -> String {
    codec::encode(&Notes, m).unwrap()
}

#[tokio::test(start_paused = true)]
async fn fragmented_line_survives_cancel_then_resumes_and_eof_is_checked() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (read, _) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    peer.write_all(b"part").await.unwrap();
    reader.fill_buf().await.unwrap(); // Data ready before deliberately cancelling the read.
    {
        let future = read_line(&mut reader, &mut buf);
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }
    assert_eq!(buf, b"part");
    peer.write_all(b"ial\nnext\n").await.unwrap();
    assert_eq!(read_line(&mut reader, &mut buf).await, Ok(Some("partial".into())));
    assert_eq!(read_line(&mut reader, &mut buf).await, Ok(Some("next".into())));
    peer.write_all(b"unfinished").await.unwrap();
    drop(peer);
    assert_eq!(
        read_line(&mut reader, &mut buf).await,
        Err(ReadError::Garbled(Garbled::Truncated))
    );
}

#[tokio::test(start_paused = true)]
async fn exactly_max_line_bytes_are_read_and_one_more_is_too_long() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (read, _) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    let mut bytes = vec![b'x'; MAX_LINE];
    bytes.push(b'\n');
    peer.write_all(&bytes).await.unwrap();
    let got = read_line(&mut reader, &mut buf).await.unwrap().unwrap();
    assert_eq!(got.len(), MAX_LINE);

    for (bytes, why) in [
        (vec![b'x'; MAX_LINE + 1], Garbled::TooLong),
        (vec![0xff, b'\n'], Garbled::NotUtf8),
    ] {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (read, _) = stream.into_split();
        peer.write_all(&bytes).await.unwrap();
        assert_eq!(
            read_line(&mut BufReader::new(read), &mut Vec::new()).await,
            Err(ReadError::Garbled(why))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_write_is_bounded_and_reported() {
    let (stream, _peer) = UnixStream::pair().unwrap();
    stream.writable().await.unwrap();
    loop {
        match stream.try_write(&[0; 65536]) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("{e}"),
        }
    }
    let (_outgoing, outgoing) = watch::channel(None);
    let (_stop, stop) = watch::channel(false);
    let (reports, mut rx) = reports();
    let shared = shared(initiator_config(), reports);
    let start = Instant::now();
    run_connection(&shared, conn_id(), stream, outgoing, stop).await;
    assert_eq!(start.elapsed(), shared.transport.io_timeout());
    phase(&mut rx, |p| p == Phase::LogonSent).await;
    assert_eq!(
        rx.recv().await.unwrap(),
        Report::StreamFailed {
            connection: conn_id(),
            error: StreamFailure::WriteTimedOut
        }
    );
    phase(&mut rx, |p| p == Phase::Closed).await;
    assert_eq!(
        rx.recv().await.unwrap(),
        Report::Session {
            connection: conn_id(),
            event: Delivered::Lost {
                reason: LogoutReason::Disconnected
            }
        }
    );
}

#[tokio::test(start_paused = true)]
async fn closed_outgoing_channel_does_not_spin_and_eof_is_reported() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (latest, outgoing) = watch::channel(None::<Note>);
    drop(latest);
    let (_stop, stop) = watch::channel(false);
    let (reports, mut rx) = reports();
    let now = Timestamp::from_unix_nanos(1_234_567_890_000_000);
    let task = tokio::spawn(async move {
        let mut shared = shared(acceptor_config(), reports);
        shared.clock = Arc::new(clock::SimulatedClock::new(now));
        run_connection(&shared, conn_id(), stream, outgoing, stop).await
    });
    peer.write_all(line(&logon(now)).as_bytes()).await.unwrap();
    phase(&mut rx, |p| p == Phase::Active).await;
    // Consume the reply before close, so the EOF path cannot be confused with write failure.
    let mut peer = BufReader::new(peer);
    let mut reply = String::new();
    peer.read_line(&mut reply).await.unwrap();
    assert_eq!(codec::decode(&Notes, &reply).unwrap().sent_at, now);
    drop(peer);
    phase(&mut rx, |p| p == Phase::Closed).await;
    assert!(matches!(
        rx.recv().await.unwrap(),
        Report::Session {
            event: Delivered::Lost {
                reason: LogoutReason::Disconnected
            },
            ..
        }
    ));
    assert!(task.await.unwrap(), "the session was established");
}

#[tokio::test(start_paused = true)]
async fn peer_reset_is_reported_as_a_read_failure_and_transport_loss() {
    let (stream, peer) = UnixStream::pair().unwrap();
    // Closing a peer with unread bytes causes ECONNRESET on the other end on Linux.
    stream.writable().await.unwrap();
    stream.try_write(b"unread").unwrap();
    drop(peer);
    let (_outgoing, outgoing) = watch::channel(None);
    let (_stop, stop) = watch::channel(false);
    let (reports, mut rx) = reports();
    let shared = shared(acceptor_config(), reports);
    assert!(!run_connection(&shared, conn_id(), stream, outgoing, stop).await);
    assert!(matches!(
        rx.recv().await.unwrap(),
        Report::StreamFailed {
            error: StreamFailure::Read(IoFailure {
                kind: io::ErrorKind::ConnectionReset,
                ..
            }),
            ..
        }
    ));
    phase(&mut rx, |p| p == Phase::Closed).await;
    assert!(matches!(
        rx.recv().await.unwrap(),
        Report::Session {
            event: Delivered::Lost {
                reason: LogoutReason::Disconnected
            },
            ..
        }
    ));
}

#[tokio::test(start_paused = true)]
async fn saturated_inbound_requests_do_not_starve_outgoing_updates() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (latest, outgoing) = watch::channel(None::<Note>);
    let (_stop, stop) = watch::channel(false);
    let (reports, mut rx) = reports();
    let task = tokio::spawn(async move {
        let shared = shared(acceptor_config(), reports);
        run_connection(&shared, conn_id(), stream, outgoing, stop).await
    });
    let first = logon(TestClock::new().now());
    peer.write_all(line(&first).as_bytes()).await.unwrap();
    phase(&mut rx, |p| p == Phase::Active).await;
    let mut peer = BufReader::new(peer);
    let mut text = String::new();
    peer.read_line(&mut text).await.unwrap();
    let requests: String = (2..66)
        .map(|n| {
            line(&Msg {
                seq: SeqNum::new(n).unwrap(),
                body: Body::TestRequest {
                    id: TestReqId::new(u32::try_from(n).unwrap()),
                },
                ..first.clone()
            })
        })
        .collect();
    // Both branches become ready in one test-task turn, without scheduling the connection
    // between them. Replies expose exact processing order on the wire.
    peer.get_ref().writable().await.unwrap();
    assert_eq!(
        peer.get_ref().try_write(requests.as_bytes()).unwrap(),
        requests.len()
    );
    latest.send(Some(Note::Level(3))).unwrap();
    let preceding_replies = async {
        let mut count = 0;
        loop {
            text.clear();
            peer.read_line(&mut text).await.unwrap();
            match codec::decode(&Notes, &text).unwrap().body {
                Body::App(_) => break count,
                Body::Heartbeat { test_req_id: Some(_) } => count += 1,
                Body::Logon { .. }
                | Body::Heartbeat { test_req_id: None }
                | Body::TestRequest { .. }
                | Body::Reject { .. }
                | Body::Logout { .. } => panic!("unexpected {text}"),
            }
        }
    }
    .await;
    assert!(
        preceding_replies < 64,
        "all inbound work ran before the pending update"
    );
    drop(peer);
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_unencodable_application_message_is_reported_and_the_session_goes_on() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let too_long = Note::Text("x".repeat(MAX_LINE));
    let (latest, outgoing) = watch::channel(Some(too_long));
    let (_stop, stop) = watch::channel(false);
    let (reports, mut rx) = reports();
    let task = tokio::spawn(async move {
        let shared = shared(acceptor_config(), reports);
        run_connection(&shared, conn_id(), stream, outgoing, stop).await
    });
    peer.write_all(line(&logon(TestClock::new().now())).as_bytes())
        .await
        .unwrap();
    let not_sent = until(&mut rx, |r| matches!(r, Report::NotSent { .. })).await;
    assert!(matches!(
        not_sent,
        Report::NotSent {
            error: codec::EncodeError::PayloadTooLong { .. },
            ..
        }
    ));
    latest.send(Some(Note::Level(1))).unwrap();
    let mut peer = BufReader::new(peer);
    let mut text = String::new();
    peer.read_line(&mut text).await.unwrap();
    assert!(matches!(
        codec::decode(&Notes, &text).unwrap().body,
        Body::Logon { .. }
    ));
    text.clear();
    peer.read_line(&mut text).await.unwrap();
    assert_eq!(
        codec::decode(&Notes, &text).unwrap().body,
        Body::App(Note::Level(1))
    );
    drop(peer);
    assert!(task.await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn garbled_input_is_reported_with_its_reason() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (_outgoing, outgoing) = watch::channel(None);
    let (_stop, stop) = watch::channel(false);
    let (reports, mut rx) = reports();
    let shared = shared(acceptor_config(), reports);
    peer.write_all(b"{\"35\":\"0\",\"35\":\"0\"}\n").await.unwrap();
    run_connection(&shared, conn_id(), stream, outgoing, stop).await;
    until(&mut rx, |r| {
        matches!(
            r,
            Report::Session {
                event: Delivered::Refused(session::Refusal::Garbled(Garbled::DuplicateField)),
                ..
            }
        )
    })
    .await;
}

/// Runs an acceptor whose writes after the Logon reply never complete; the peer logs on and
/// sends `then`, and the test stops the connection once `wait_for` is reported. Returns every
/// report of the connection, in order.
async fn forced_during(then: Body<Note>, wait_for: fn(&Report<Note>) -> bool) -> Vec<Report<Note>> {
    let (stream, peer) = UnixStream::pair().unwrap();
    let (_outgoing, outgoing) = watch::channel(None);
    let (stop, stop_rx) = watch::channel(false);
    let (reports, mut rx) = reports();
    let mut shared = shared(acceptor_config(), reports);
    shared.faults.hold_writes_from = Some(1);
    // Longer than the drain budget, so only the drain deadline can end the held write.
    shared.transport = TransportConfig::default()
        .with_io_timeout(Duration::from_secs(60))
        .unwrap();
    let task =
        tokio::spawn(async move { run_connection(&shared, conn_id(), stream, outgoing, stop_rx).await });
    let mut peer = BufReader::new(peer);
    let first = logon(TestClock::new().now());
    peer.get_mut().write_all(line(&first).as_bytes()).await.unwrap();
    let mut reply = String::new();
    peer.read_line(&mut reply).await.unwrap();
    let next = Msg {
        seq: SeqNum::new(2).unwrap(),
        body: then,
        ..first
    };
    peer.get_mut().write_all(line(&next).as_bytes()).await.unwrap();
    let mut all = Vec::new();
    loop {
        let r = rx.recv().await.unwrap();
        let reached = wait_for(&r);
        all.push(r);
        if reached {
            break;
        }
    }
    stop.send(true).unwrap();
    task.await.unwrap();
    drop(peer);
    while let Ok(r) = rx.try_recv() {
        all.push(r);
    }
    all
}

fn is_closed_change(r: &Report<Note>) -> bool {
    matches!(
        r,
        Report::Session {
            event: Delivered::StateChanged {
                to: Phase::Closed,
                ..
            },
            ..
        }
    )
}

/// The reports after `Forced`, checking there is exactly one `Forced` and one change to Closed.
fn after_forced(reports: &[Report<Note>]) -> Vec<Report<Note>> {
    assert_eq!(
        reports.iter().filter(|r| is_closed_change(r)).count(),
        1,
        "{reports:?}"
    );
    let forced: Vec<usize> = (0..reports.len())
        .filter(|&i| {
            reports[i]
                == Report::Forced {
                    connection: conn_id(),
                }
        })
        .collect();
    assert_eq!(forced.len(), 1, "{reports:?}");
    reports.iter().skip(forced[0]).skip(1).cloned().collect()
}

#[tokio::test(start_paused = true)]
async fn forced_while_the_session_is_open_is_followed_by_its_close_and_loss() {
    let probe = Body::TestRequest {
        id: TestReqId::new(9),
    };
    let reports = forced_during(probe, |r| {
        matches!(
            r,
            Report::Session {
                event: Delivered::Alive,
                ..
            }
        )
    })
    .await;
    let rest = after_forced(&reports);
    assert_eq!(rest.len(), 2, "{rest:?}");
    assert!(is_closed_change(&rest[0]));
    assert_eq!(
        rest[1],
        Report::Session {
            connection: conn_id(),
            event: Delivered::Lost {
                reason: LogoutReason::Disconnected
            }
        }
    );
}

#[tokio::test(start_paused = true)]
async fn forced_after_the_session_closed_is_the_last_report_and_closed_comes_once() {
    // The peer's Logout closes the session; the answer to it is the write that never completes.
    let logout = Body::Logout {
        reason: LogoutReason::Shutdown,
    };
    let reports = forced_during(logout, |r| {
        matches!(
            r,
            Report::Session {
                event: Delivered::PeerLoggedOut { .. },
                ..
            }
        )
    })
    .await;
    assert_eq!(after_forced(&reports), [], "Forced is the last report");
    let closed = reports.iter().position(is_closed_change).unwrap();
    assert_eq!(
        reports[closed..][1],
        Report::Session {
            connection: conn_id(),
            event: Delivered::PeerLoggedOut {
                reason: LogoutReason::Shutdown
            }
        }
    );
}

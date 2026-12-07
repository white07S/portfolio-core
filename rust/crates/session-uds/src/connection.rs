//! One connection: reads frames, feeds the session machine, reports its decisions, writes.
//! Time is supplied through `clock::Clock`.

use std::sync::Arc;
use std::time::Duration;

use session::{Action, Config, Event, Garbled, Phase, Session, step};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::OwnedReadHalf;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::codec::{self, AppCodec, MAX_LINE};
use crate::config::TransportConfig;
use crate::report::{ConnectionId, IoFailure, Report, Reports, StreamFailure};
use crate::timer::{deadline_after, until};

/// What every connection of one run shares.
pub(crate) struct Shared<C: AppCodec> {
    pub(crate) codec: C,
    pub(crate) clock: Arc<dyn clock::Clock + Send + Sync>,
    pub(crate) session: Arc<Config>,
    pub(crate) transport: TransportConfig,
    pub(crate) reports: Reports<C::Msg>,
    /// Injected failures for tests; absent from every other build.
    #[cfg(test)]
    pub(crate) faults: crate::test_support::Faults,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReadError {
    Io(IoFailure),
    Garbled(Garbled),
}

/// The next frame, without its newline; `None` at a clean end of stream.
// Partial bytes belong to the connection, not this cancellable future. Only a complete line
// takes the buffer; a tick or an outgoing update can interrupt any fill_buf without losing
// bytes.
pub(crate) async fn read_line(
    reader: &mut BufReader<OwnedReadHalf>,
    buf: &mut Vec<u8>,
) -> Result<Option<String>, ReadError> {
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| ReadError::Io(IoFailure::from(&e)))?;
        if available.is_empty() {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Err(ReadError::Garbled(Garbled::Truncated))
            };
        }
        let end = available.iter().position(|b| *b == b'\n');
        let len = end.unwrap_or(available.len());
        if buf.len().saturating_add(len) > MAX_LINE {
            return Err(ReadError::Garbled(Garbled::TooLong));
        }
        buf.extend(available.iter().take(len));
        reader.consume(end.map_or(len, |i| i.saturating_add(1)));
        if end.is_some() {
            return String::from_utf8(std::mem::take(buf))
                .map(Some)
                .map_err(|_| ReadError::Garbled(Garbled::NotUtf8));
        }
    }
}

fn stop_requested(stop: &watch::Receiver<bool>) -> bool {
    *stop.borrow() || stop.has_changed().is_err()
}

/// How long a connection may take to close once shutdown begins: the logout timeout, plus one
/// tick for the session to notice it. Every write after that point is cut off at the deadline.
pub(crate) fn drain_budget<C: AppCodec>(shared: &Shared<C>) -> Duration {
    shared
        .session
        .timeouts()
        .logout()
        .saturating_add(shared.transport.tick())
}

enum WriteEnd {
    Failed(StreamFailure),
    /// The drain deadline passed during the write.
    Forced,
}

/// Writes one line within `io_timeout`, and within the drain deadline once there is one. A stop
/// that arrives mid-write starts the drain deadline, so a blocked write cannot outlast it.
async fn write_line(
    writing: impl Future<Output = std::io::Result<()>>,
    io_timeout: Duration,
    drain: &mut Option<Instant>,
    budget: Duration,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), WriteEnd> {
    let io_deadline = deadline_after(io_timeout);
    let mut writing = std::pin::pin!(writing);
    loop {
        tokio::select! {
            biased;
            written = &mut writing => {
                return written.map_err(|e| WriteEnd::Failed(StreamFailure::Write(IoFailure::from(&e))));
            }
            () = until(*drain) => return Err(WriteEnd::Forced),
            () = sleep_until(io_deadline) => return Err(WriteEnd::Failed(StreamFailure::WriteTimedOut)),
            _ = stop.wait_for(|s| *s), if drain.is_none() => *drain = Some(deadline_after(budget)),
        }
    }
}

/// Runs one connection until its session closes. Returns whether the session became active.
/// `outgoing` holds the latest application message: it is sent after Logon and on each change.
///
/// Shutdown begins when `stop` turns true or its sender is dropped. From then on the connection
/// closes within [`drain_budget`]: normally through the Logout exchange or the logout timeout;
/// otherwise it is cut off at the deadline and reported as [`Report::Forced`].
pub(crate) async fn run_connection<C: AppCodec>(
    shared: &Shared<C>,
    id: ConnectionId,
    stream: UnixStream,
    mut outgoing: watch::Receiver<Option<C::Msg>>,
    mut stop: watch::Receiver<bool>,
) -> bool {
    let report = |r: Report<C::Msg>| (shared.reports)(r);
    let clock = &shared.clock;
    let budget = drain_budget(shared);
    let mut session = Session::new(Arc::clone(&shared.session), clock.now());
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    let mut tick = tokio::time::interval(shared.transport.tick());
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let initiator = matches!(shared.session.role(), session::Role::Initiator { .. });
    let mut pending = initiator.then(|| Event::Start { now: clock.now() });
    let mut drain: Option<Instant> = None;
    let mut close_sent = false;
    let mut outgoing_open = true;
    let mut established = false;
    #[cfg(test)]
    let mut writes = 0_usize;
    // An application message becomes an event only if it can be encoded; otherwise it is
    // reported and the session goes on.
    let app_event = |msg: C::Msg| match codec::app_payload(&shared.codec, &msg) {
        Ok(_) => Some(Event::Send {
            msg,
            now: clock.now(),
        }),
        Err(error) => {
            report(Report::NotSent {
                connection: id,
                error,
            });
            None
        }
    };
    // The session's last word when the stream is cut: its `Lost` report.
    let disconnect = |session: &Session| {
        let (_, actions) = step::<C::Msg>(session, Event::Disconnected { now: clock.now() });
        for action in actions {
            if let Action::Deliver(event) = action {
                report(Report::Session {
                    connection: id,
                    event,
                });
            }
        }
    };
    loop {
        if drain.is_none() && stop_requested(&stop) {
            drain = Some(deadline_after(budget));
        }
        let event = if drain.is_some() && !close_sent {
            close_sent = true;
            Event::Close { now: clock.now() }
        } else if let Some(e) = pending.take() {
            e
        } else {
            // Random branch order keeps a busy reader from starving outgoing updates.
            tokio::select! {
                _ = stop.wait_for(|s| *s), if drain.is_none() => {
                    drain = Some(deadline_after(budget));
                    continue;
                }
                () = until(drain) => {
                    report(Report::Forced { connection: id });
                    disconnect(&session);
                    return established;
                }
                _ = tick.tick() => Event::Tick { now: clock.now() },
                line = read_line(&mut reader, &mut buf) => match line {
                    Ok(Some(line)) => match codec::decode(&shared.codec, &line) {
                        Ok(msg) => Event::Received { msg, now: clock.now() },
                        Err(reason) => Event::Garbled { reason, now: clock.now() },
                    },
                    Ok(None) => Event::Disconnected { now: clock.now() },
                    Err(ReadError::Garbled(reason)) => Event::Garbled { reason, now: clock.now() },
                    Err(ReadError::Io(error)) => {
                        report(Report::StreamFailed { connection: id, error: StreamFailure::Read(error) });
                        Event::Disconnected { now: clock.now() }
                    }
                },
                changed = outgoing.changed(), if outgoing_open && session.phase() == Phase::Active => {
                    if changed.is_err() {
                        // The sender is gone; the last value stays sent, nothing more comes.
                        outgoing_open = false;
                        continue;
                    }
                    let latest = outgoing.borrow_and_update().clone();
                    match latest.and_then(app_event) {
                        Some(e) => e,
                        None => continue,
                    }
                }
            }
        };
        let was_active = session.phase() == Phase::Active;
        let (next, actions) = step(&session, event);
        session = next;
        // Report the entire decision before attempting any fallible wire effect.
        for action in &actions {
            if let Action::Deliver(event) = action {
                report(Report::Session {
                    connection: id,
                    event: event.clone(),
                });
            }
        }
        let mut failure = None;
        for action in actions {
            let Action::Send(msg) = action else { continue };
            let written = match codec::encode(&shared.codec, &msg) {
                Ok(line) => {
                    let io_timeout = shared.transport.io_timeout();
                    #[cfg(not(test))]
                    let written = write_line(
                        write.write_all(line.as_bytes()),
                        io_timeout,
                        &mut drain,
                        budget,
                        &mut stop,
                    )
                    .await;
                    #[cfg(test)]
                    let written = if shared.faults.hold_writes_from.is_some_and(|n| writes >= n) {
                        write_line(std::future::pending(), io_timeout, &mut drain, budget, &mut stop).await
                    } else {
                        write_line(
                            write.write_all(line.as_bytes()),
                            io_timeout,
                            &mut drain,
                            budget,
                            &mut stop,
                        )
                        .await
                    };
                    #[cfg(test)]
                    {
                        writes = writes.saturating_add(1);
                    }
                    written
                }
                Err(e) => Err(WriteEnd::Failed(StreamFailure::Encode(e))),
            };
            if let Err(end) = written {
                failure = Some(end);
                break;
            }
        }
        if let Some(end) = failure {
            report(match end {
                WriteEnd::Failed(error) => Report::StreamFailed {
                    connection: id,
                    error,
                },
                WriteEnd::Forced => Report::Forced { connection: id },
            });
            disconnect(&session);
            // A partly written message is never resumed or retried on this stream.
            return established;
        }
        if session.phase() == Phase::Closed {
            return established;
        }
        if !was_active && session.phase() == Phase::Active {
            established = true;
            let latest = outgoing.borrow_and_update().clone();
            pending = latest.and_then(app_event);
        }
    }
}

#[cfg(test)]
mod tests;

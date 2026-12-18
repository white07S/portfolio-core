//! A durable JetStream pull consumer as a [`Broker`].

use std::os::unix::fs::PermissionsExt;
use std::task::{Context, Poll};
use std::time::Duration;

use async_nats::jetstream::consumer::{AckPolicy, DeliverPolicy, PullConsumer, pull};
use async_nats::jetstream::{self, Message};
use async_nats::{Client, ConnectOptions, Event, HeaderMap};
use futures_util::StreamExt;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::task::JoinSet;

use crate::inbound::{Broker, Received};
use crate::settings::{ConfigError, InboxPrefix, ReaderSettings, Settings, requires_tls};

/// The wait before the consumer is read again after an error.
const REOPEN_AFTER: Duration = Duration::from_secs(1);

type Cause = Box<dyn std::error::Error + Send + Sync>;

/// Why the consumer could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("the message broker could not be reached")]
    Connect(#[source] Cause),
    #[error("the stream could not be opened")]
    Stream(#[source] Cause),
    #[error("the consumer could not be created or updated")]
    Consumer(#[source] Cause),
}

/// A client under this crate's connection rules, for the consumer and the publisher.
async fn connect(
    urls: &[String],
    user: Option<&str>,
    secret_file: Option<&str>,
    inbox_prefix: Option<&InboxPrefix>,
    on_event: impl Fn(Event) + Send + Sync + 'static,
) -> Result<Client, ConnectError> {
    let secret = secret_file.map(read_secret).transpose()?;
    dial(urls, user, secret, inbox_prefix, on_event).await
}

/// A client under this crate's connection rules (TLS unless loopback, no discovered servers),
/// for a caller that holds the token itself. A connection that fails is an error, not retried.
pub async fn connect_with_token(urls: &[String], token: Option<&str>) -> Result<Client, ConnectError> {
    dial(urls, None, token.map(str::to_owned), None, |_| {}).await
}

async fn dial(
    urls: &[String],
    user: Option<&str>,
    secret: Option<String>,
    inbox_prefix: Option<&InboxPrefix>,
    on_event: impl Fn(Event) + Send + Sync + 'static,
) -> Result<Client, ConnectError> {
    let tls = requires_tls(urls)?;
    let options = match (user, secret) {
        (Some(user), Some(password)) => ConnectOptions::with_user_and_password(user.to_owned(), password),
        (None, Some(token)) => ConnectOptions::with_token(token),
        (Some(_), None) => return Err(ConfigError::UserWithoutSecret.into()),
        (None, None) => ConnectOptions::new(),
    };
    let options = match inbox_prefix {
        Some(prefix) => options.custom_inbox_prefix(prefix.as_str()),
        None => options,
    };
    options
        .require_tls(tls)
        // A server must not send this client, and its secret, to an unchecked address.
        .ignore_discovered_servers()
        .event_callback(move |event| {
            on_event(event);
            std::future::ready(())
        })
        .connect(urls.to_vec())
        .await
        .map_err(|error| ConnectError::Connect(error.into()))
}

/// Publishes to JetStream and waits for the stream to confirm that it stored the message.
#[derive(Debug, Clone)]
pub struct NatsPublisher {
    context: jetstream::Context,
}

impl NatsPublisher {
    /// Connect under the same rules as [`NatsBroker::connect`]: TLS unless loopback, and the
    /// password or token read from a file only its owner can read.
    pub async fn connect(
        urls: &[String],
        user: Option<&str>,
        secret_file: Option<&str>,
    ) -> Result<Self, ConnectError> {
        Self::connect_with_inbox_prefix(urls, user, secret_file, None).await
    }

    /// As [`Self::connect`], with a connection-specific prefix for publish confirmations.
    pub async fn connect_with_inbox_prefix(
        urls: &[String],
        user: Option<&str>,
        secret_file: Option<&str>,
        inbox_prefix: Option<&InboxPrefix>,
    ) -> Result<Self, ConnectError> {
        let client = connect(urls, user, secret_file, inbox_prefix, |_| {}).await?;
        Ok(Self {
            context: jetstream::new(client),
        })
    }

    /// Publish `payload` on `subject` with `id` as the message id, by which the stream drops a
    /// repeat. `Ok` means a stream stored it; after an error it may or may not be stored.
    pub async fn publish(
        &self,
        subject: String,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut headers = HeaderMap::new();
        headers.insert("Nats-Msg-Id", id);
        self.context
            .publish_with_headers(subject, headers, payload.into())
            .await?
            .await?;
        Ok(())
    }
}

/// [`Broker`] over NATS JetStream. It needs a Tokio runtime, on which one task reads the
/// consumer; dropping the value ends it. If that task ends by itself (a panic, or its runtime
/// shutting down) it is told as one loss and [`Broker::has_ended`] is `true`: nothing more is
/// read, and the node places no order until it has been started again with a new broker.
///
/// The consumer delivers one message at a time (`max_ack_pending` 1), so the stream's order
/// holds across redeliveries, and never gives up on one (`max_deliver` unlimited): the bridge
/// parks it.
pub struct NatsBroker {
    reader: Reader<Message>,
}

/// The node's end of the task that reads the consumer.
struct Reader<M> {
    messages: Receiver<M>,
    lost: Receiver<()>,
    task: JoinSet<()>,
    /// The end of the task has been told.
    ended: bool,
}

impl<M> Reader<M> {
    fn poll_message(&mut self, context: &mut Context<'_>) -> Poll<M> {
        match self.messages.poll_recv(context) {
            Poll::Ready(Some(message)) => Poll::Ready(message),
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }

    /// Ready for each interruption, and once, last, when nothing can be read any more.
    fn poll_lost(&mut self, context: &mut Context<'_>) -> Poll<()> {
        if self.ended {
            return Poll::Pending;
        }
        let lost = self.lost.poll_recv(context);
        self.ended = self.task.poll_join_next(context).is_ready()
            || self.messages.is_closed()
            || matches!(lost, Poll::Ready(None));
        if self.ended || lost.is_ready() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// The secret of a file that only its owner can read.
fn read_secret(path: &str) -> Result<String, ConfigError> {
    let mode = std::fs::metadata(path)
        .map_err(|_| ConfigError::BadSecret)?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(ConfigError::BadSecret);
    }
    let text = std::fs::read_to_string(path).map_err(|_| ConfigError::BadSecret)?;
    let secret = text.trim();
    if secret.is_empty() {
        return Err(ConfigError::BadSecret);
    }
    Ok(secret.to_owned())
}

impl ReaderSettings {
    /// Connect the durable consumer with this reader's reply permissions.
    pub async fn connect(&self) -> Result<NatsBroker, ConnectError> {
        NatsBroker::connect_with_inbox_prefix(&self.settings, self.inbox_prefix.as_ref()).await
    }
}

impl NatsBroker {
    /// Check the settings, connect, and create or update the durable consumer. The stream must
    /// exist.
    pub async fn connect(settings: &Settings) -> Result<Self, ConnectError> {
        Self::connect_with_inbox_prefix(settings, None).await
    }

    async fn connect_with_inbox_prefix(
        settings: &Settings,
        inbox_prefix: Option<&InboxPrefix>,
    ) -> Result<Self, ConnectError> {
        settings.validate()?;
        let (lost_to, lost) = channel(1);
        let disconnected = lost_to.clone();
        let client = connect(
            &settings.urls,
            settings.user.as_deref(),
            settings.secret_file.as_deref(),
            inbox_prefix,
            move |event| {
                if matches!(event, Event::Disconnected) {
                    // A full channel already holds a loss that has not been read.
                    let _ = disconnected.try_send(());
                }
            },
        )
        .await?;

        let stream = jetstream::new(client)
            .get_stream(&settings.stream)
            .await
            .map_err(|error| ConnectError::Stream(error.into()))?;
        let consumer: PullConsumer = stream
            .create_consumer(pull::Config {
                durable_name: Some(settings.consumer.clone()),
                // Every subject: an unlisted publisher is parked, not passed over.
                deliver_policy: DeliverPolicy::All,
                ack_policy: AckPolicy::Explicit,
                ack_wait: settings.ack_wait(),
                max_ack_pending: 1,
                max_deliver: -1,
                ..pull::Config::default()
            })
            .await
            .map_err(|error| ConnectError::Consumer(error.into()))?;

        let (messages_to, messages) = channel(1);
        let mut task = JoinSet::new();
        task.spawn(read(consumer, messages_to, lost_to));
        Ok(Self {
            reader: Reader {
                messages,
                lost,
                task,
                ended: false,
            },
        })
    }
}

/// Pass the consumer's messages on, and report each interruption.
async fn read(consumer: PullConsumer, messages: Sender<Message>, lost: Sender<()>) {
    loop {
        if let Ok(mut stream) = consumer.stream().max_messages_per_batch(1).messages().await {
            while let Some(Ok(message)) = stream.next().await {
                if messages.send(message).await.is_err() {
                    return;
                }
            }
        }
        let _ = lost.try_send(());
        tokio::time::sleep(REOPEN_AFTER).await;
    }
}

/// The message with its place in the stream, if it came from a consumer.
fn received(message: Message) -> Option<Received<Message>> {
    let info = message.info().ok()?;
    let (sequence, delivered) = (info.stream_sequence, u64::try_from(info.delivered).ok()?);
    let published_ns = u64::try_from(info.published.unix_timestamp_nanos()).ok()?;
    Some(Received {
        subject: message.subject.to_string(),
        payload: message.payload.to_vec(),
        sequence,
        published_ns,
        delivered,
        handle: message,
    })
}

impl Broker for NatsBroker {
    type Handle = Message;
    type Error = Cause;

    fn poll_delivery(&mut self, context: &mut Context<'_>) -> Poll<Received<Message>> {
        while let Poll::Ready(message) = self.reader.poll_message(context) {
            // Left unacknowledged without its position, it holds the consumer back: nothing is
            // applied or dropped unseen.
            if let Some(received) = received(message) {
                return Poll::Ready(received);
            }
        }
        Poll::Pending
    }

    fn poll_lost(&mut self, context: &mut Context<'_>) -> Poll<()> {
        self.reader.poll_lost(context)
    }

    fn has_ended(&self) -> bool {
        self.reader.ended
    }

    async fn acknowledge(&mut self, message: Message) -> Result<(), Cause> {
        message.double_ack().await
    }
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::future::{pending, poll_fn};
    use std::os::unix::fs::PermissionsExt;
    use std::task::Poll;

    use tokio::sync::mpsc::{Sender, channel};
    use tokio::sync::oneshot;
    use tokio::task::JoinSet;

    use super::{ConfigError, Reader, read_secret};

    fn reader<F>(task: impl FnOnce(Sender<u32>, Sender<()>) -> F) -> Reader<u32>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (messages_to, messages) = channel(1);
        let (lost_to, lost) = channel(1);
        let mut set = JoinSet::new();
        set.spawn(task(messages_to, lost_to));
        Reader {
            messages,
            lost,
            task: set,
            ended: false,
        }
    }

    /// Polled as the runner polls: the gap first, then a message.
    async fn gap_once_and_nothing_more(reader: &mut Reader<u32>) {
        poll_fn(|context| {
            let lost = reader.poll_lost(context);
            assert!(reader.poll_message(context).is_pending());
            lost
        })
        .await;
        assert!(reader.ended);
        for _ in 0..3 {
            tokio::task::yield_now().await;
            poll_fn(|context| {
                assert!(reader.poll_lost(context).is_pending());
                assert!(reader.poll_message(context).is_pending());
                Poll::Ready(())
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_reader_that_panics_after_a_message_is_a_gap_once() {
        let (fail, failed) = oneshot::channel::<()>();
        let mut reader = reader(|messages, _lost| async move {
            messages.send(1).await.unwrap();
            failed.await.unwrap();
            panic!("made up");
        });
        assert_eq!(poll_fn(|context| reader.poll_message(context)).await, 1);
        fail.send(()).unwrap();
        gap_once_and_nothing_more(&mut reader).await;
    }

    #[tokio::test]
    async fn a_channel_closed_for_good_is_a_gap_once() {
        for close_messages in [true, false] {
            let mut reader = reader(|messages, lost| async move {
                messages.send(1).await.unwrap();
                let _kept = if close_messages {
                    drop(messages);
                    (None, Some(lost))
                } else {
                    drop(lost);
                    (Some(messages), None)
                };
                pending::<()>().await;
            });
            assert_eq!(poll_fn(|context| reader.poll_message(context)).await, 1);
            gap_once_and_nothing_more(&mut reader).await;
        }
    }

    #[tokio::test]
    async fn an_interruption_is_not_the_end_of_the_reader() {
        let mut reader = reader(|messages, lost| async move {
            let _kept = messages;
            lost.send(()).await.unwrap();
            pending::<()>().await;
        });
        poll_fn(|context| reader.poll_lost(context)).await;
        assert!(!reader.ended);
    }

    #[test]
    fn a_secret_is_read_only_from_a_file_of_its_owner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("secret");
        let name = path.to_str().unwrap();
        assert_eq!(read_secret(name), Err(ConfigError::BadSecret));
        let mode = |mode| std::fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
        std::fs::write(&path, " made-up-secret\n").unwrap();
        mode(0o644);
        assert_eq!(read_secret(name), Err(ConfigError::BadSecret));
        mode(0o600);
        assert_eq!(read_secret(name), Ok("made-up-secret".to_owned()));
        std::fs::write(&path, "\n").unwrap();
        assert_eq!(read_secret(name), Err(ConfigError::BadSecret));
    }
}

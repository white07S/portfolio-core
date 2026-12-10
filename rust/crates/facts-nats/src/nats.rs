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
use crate::settings::{ConfigError, Settings, requires_tls};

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
    on_event: impl Fn(Event) + Send + Sync + 'static,
) -> Result<Client, ConnectError> {
    let tls = requires_tls(urls)?;
    let secret = secret_file.map(read_secret).transpose()?;
    let options = match (user, secret) {
        (Some(user), Some(password)) => ConnectOptions::with_user_and_password(user.to_owned(), password),
        (None, Some(token)) => ConnectOptions::with_token(token),
        (Some(_), None) => return Err(ConfigError::UserWithoutSecret.into()),
        (None, None) => ConnectOptions::new(),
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
        let client = connect(urls, user, secret_file, |_| {}).await?;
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
/// consumer; dropping the value ends it.
///
/// The consumer delivers one message at a time (`max_ack_pending` 1), so the stream's order
/// holds across redeliveries, and never gives up on one (`max_deliver` unlimited): the bridge
/// parks it.
pub struct NatsBroker {
    messages: Receiver<Message>,
    lost: Receiver<()>,
    _reader: JoinSet<()>,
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

impl NatsBroker {
    /// Check the settings, connect, and create or update the durable consumer. The stream must
    /// exist.
    pub async fn connect(settings: &Settings) -> Result<Self, ConnectError> {
        settings.validate()?;
        let (lost_to, lost) = channel(1);
        let disconnected = lost_to.clone();
        let client = connect(
            &settings.urls,
            settings.user.as_deref(),
            settings.secret_file.as_deref(),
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
        let mut reader = JoinSet::new();
        reader.spawn(read(consumer, messages_to, lost_to));
        Ok(Self {
            messages,
            lost,
            _reader: reader,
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
        while let Poll::Ready(Some(message)) = self.messages.poll_recv(context) {
            // Left unacknowledged without its position, it holds the consumer back: nothing is
            // applied or dropped unseen.
            if let Some(received) = received(message) {
                return Poll::Ready(received);
            }
        }
        Poll::Pending
    }

    fn poll_lost(&mut self, context: &mut Context<'_>) -> Poll<()> {
        match self.lost.poll_recv(context) {
            Poll::Ready(Some(())) => Poll::Ready(()),
            Poll::Ready(None) | Poll::Pending => Poll::Pending,
        }
    }

    async fn acknowledge(&mut self, message: Message) -> Result<(), Cause> {
        message.double_ack().await
    }
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use super::{ConfigError, read_secret};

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

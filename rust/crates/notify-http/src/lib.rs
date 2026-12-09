//! The notifier: one destination of the journal's delivery projection that posts one JSON
//! document per notice to a configured URL. See the README for the contract.

mod payload;
mod settings;

use std::time::Duration;

use journal::{RecordSeq, StreamId};
use node::{Notice, Severity};

pub use payload::notice_id;
pub use settings::{MinSeverity, Settings};

/// Where a notice sits in the journal: the source of its stable id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeAt {
    pub stream: StreamId,
    pub seq: RecordSeq,
}

/// What became of a notice that was handed to the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Posted {
    /// The receiver answered with a success status.
    Delivered,
    /// The notice is below `notify.min_severity`; nothing was sent. The caller settles its
    /// obligation as suppressed or acknowledged, as its delivery rules say.
    BelowMinimum,
}

/// Why the notifier could not be built.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("notify.url is not an http or https URL")]
    BadUrl,
    #[error("notify.url must use https unless it names a loopback address")]
    PlaintextNotLoopback,
    #[error("notify.timeout must be above zero")]
    ZeroTimeout,
    #[error("the HTTP client could not be built")]
    Client,
}

/// Why a notice was not delivered. Nothing here carries a body, a header or the URL.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PostError {
    /// The receiver answered with a status other than success. Redirects are not followed.
    #[error("the receiver answered with status {0}")]
    Status(u16),
    /// No answer within `notify.timeout`. The notice may or may not have arrived; posting it
    /// again is safe because the receiver deduplicates by id.
    #[error("no answer within the timeout")]
    Timeout,
    /// The connection or the exchange failed.
    #[error("the post failed before an answer")]
    Transport,
}

/// The destination. It holds no state about what was delivered: progress belongs to the journal.
#[derive(Debug, Clone)]
pub struct Notifier {
    client: reqwest::Client,
    url: reqwest::Url,
    min_severity: MinSeverity,
}

impl Notifier {
    /// Checks the settings: an http or https URL, https unless the host is loopback, and a
    /// positive timeout.
    pub fn new(settings: &Settings) -> Result<Self, ConfigError> {
        let url = settings.checked_url()?;
        if settings.timeout == 0 {
            return Err(ConfigError::ZeroTimeout);
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(settings.timeout))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| ConfigError::Client)?;
        Ok(Self {
            client,
            url,
            min_severity: settings.min_severity,
        })
    }

    /// Posts the notice once. The body is the allow-listed document of [`notice_id`]'s id and
    /// the notice; the same id also goes in the `Idempotency-Key` header. A failure is returned,
    /// never retried here: the delivery projection keeps the obligation and the caller tries
    /// again, with the same id.
    pub async fn post(&self, at: NoticeAt, notice: &Notice) -> Result<Posted, PostError> {
        if !self.min_severity.admits(notice.severity) {
            return Ok(Posted::BelowMinimum);
        }
        let id = notice_id(at.stream, at.seq);
        let body = payload::document(&id, notice);
        let response = self
            .client
            .post(self.url.clone())
            .header("Content-Type", "application/json")
            .header("Idempotency-Key", id)
            .body(body)
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    PostError::Timeout
                } else {
                    PostError::Transport
                }
            })?;
        let status = response.status();
        if status.is_success() {
            Ok(Posted::Delivered)
        } else {
            Err(PostError::Status(status.as_u16()))
        }
    }
}

impl MinSeverity {
    fn admits(self, severity: Severity) -> bool {
        let rank = |s: Severity| match s {
            Severity::Info => 0,
            Severity::Warning => 1,
            Severity::Critical => 2,
        };
        let floor = match self {
            Self::Info => 0,
            Self::Warning => 1,
            Self::Critical => 2,
        };
        rank(severity) >= floor
    }
}

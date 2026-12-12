//! The position is a wake-up only. The journal owns the pending notice queue.

use std::sync::Arc;
use std::time::Duration;

use journal::{Codec, Deliveries, Destination, Obligation, Progress, RecordSeq, StoreError};
use journal_postgres::PostgresJournal;
use node::{CommandData, Notice, OutputData, decode_turn};
use notify_http::{NoticeAt, Notifier, PostError, Posted};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::sleep;

pub(crate) const NOTICES: Destination = Destination(2);

pub(crate) type Commits = watch::Receiver<RecordSeq>;

/// One bounded attempt. Use `notify_http::notice_id(at.stream, at.seq)` as the
/// receiver's idempotency key, including after a timeout or restart. Return only
/// a coded error on failure. The delivery loop owns retries and the writer
/// records progress only for `Delivered` and `BelowMinimum`.
pub trait NoticePoster: Send + Sync + 'static {
    fn post(&self, at: NoticeAt, notice: &Notice) -> impl Future<Output = Result<Posted, PostError>> + Send;
}

impl NoticePoster for Notifier {
    async fn post(&self, at: NoticeAt, notice: &Notice) -> Result<Posted, PostError> {
        Notifier::post(self, at, notice).await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("notice task ended unexpectedly")]
    TaskEnded,
    #[error("commit channel closed")]
    WriterEnded,
}

/// Call `step` at startup and between turns, and select on `wait` when idle.
/// Dropping the set aborts the post without settling its obligation.
pub(crate) struct Notices<P> {
    codec: Codec,
    commits: Commits,
    poster: Arc<P>,
    report: Arc<dyn Fn(PostError) + Send + Sync>,
    posting: JoinSet<RecordSeq>,
    ready: Option<RecordSeq>,
}

impl<P: NoticePoster> Notices<P> {
    pub(crate) fn new(
        codec: Codec,
        commits: Commits,
        poster: P,
        report: impl Fn(PostError) + Send + Sync + 'static,
    ) -> Self {
        Self {
            codec,
            commits,
            poster: Arc::new(poster),
            report: Arc::new(report),
            posting: JoinSet::new(),
            ready: None,
        }
    }

    /// Return true only when the journal has no outstanding notices. Never
    /// wait for the destination while borrowing the writer.
    pub(crate) async fn step(&mut self, writer: &mut PostgresJournal) -> Result<bool, Error> {
        if let Some(result) = self.posting.try_join_next() {
            self.ready = Some(result.map_err(|_| Error::TaskEnded)?);
        }
        if !self.posting.is_empty() {
            return Ok(false);
        }
        if let Some(seq) = self.ready {
            let owed = Obligation {
                seq,
                destination: NOTICES,
            };
            writer.settle(owed, Progress::Acknowledged).await?;
            self.ready = None;
        }

        // A one-position page always starts at the oldest unsettled output.
        // Advancing by acknowledgement needs no volatile cursor on restart.
        self.commits.borrow_and_update();
        let mut page = [RecordSeq::BEFORE_FIRST];
        if writer
            .pending(NOTICES, RecordSeq::BEFORE_FIRST, &mut page)
            .await?
            == 0
        {
            return Ok(true);
        }
        let [seq] = page;
        let document = writer.turn_for_output(seq).await?;
        let (at, notice) = selected(self.codec, &document, seq)?;
        self.start_post(at, notice);
        Ok(false)
    }

    fn start_post(&mut self, at: NoticeAt, notice: Notice) {
        let poster = Arc::clone(&self.poster);
        let report = self.report.clone();
        self.posting.spawn(async move {
            let mut delay = Duration::from_secs(1);
            loop {
                match poster.post(at, &notice).await {
                    Ok(Posted::Delivered | Posted::BelowMinimum) => return at.seq,
                    Err(error) => report(error),
                }
                sleep(delay).await;
                delay = delay.saturating_mul(2).min(Duration::from_secs(30));
            }
        });
    }

    pub(crate) async fn stop(&mut self) {
        self.posting.shutdown().await;
    }

    /// Cancel-safe. Keep a completed result until the writer can acknowledge it.
    pub(crate) async fn wait(&mut self) -> Result<(), Error> {
        if self.ready.is_some() {
            return Ok(());
        }
        if let Some(result) = self.posting.join_next().await {
            self.ready = Some(result.map_err(|_| Error::TaskEnded)?);
            return Ok(());
        }
        tokio::select! {
            changed = self.commits.changed() => changed.map_err(|_| Error::WriterEnded),
            () = sleep(Duration::from_millis(500)) => Ok(()),
        }
    }
}

fn selected(codec: Codec, document: &[u8], seq: RecordSeq) -> Result<(NoticeAt, Notice), StoreError> {
    let mut scratch = vec![0; document.len()];
    let turn = decode_turn::<CommandData>(codec, document, &mut scratch).map_err(|_| StoreError::Corrupt)?;
    let record = turn
        .outputs()
        .iter()
        .find(|r| r.seq() == seq)
        .ok_or(StoreError::Corrupt)?;
    let OutputData::Notice(notice) = record.payload() else {
        return Err(StoreError::Corrupt);
    };
    Ok((
        NoticeAt {
            stream: record.stream_id(),
            seq,
        },
        *notice,
    ))
}

#[cfg(test)]
mod tests;

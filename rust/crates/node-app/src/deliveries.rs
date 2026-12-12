//! The writer owns settlement. Posting runs independently, including while
//! the runner is waiting for input or committing Stop.

use journal::Codec;
use journal_postgres::PostgresJournal;
use tokio::sync::watch;

use crate::Status;
use crate::notices::{Commits, Error, NoticePoster, Notices};

pub(crate) fn start<P: NoticePoster>(
    codec: Codec,
    commits: Commits,
    poster: P,
    status: watch::Sender<Status>,
) -> Notices<P> {
    Notices::new(codec, commits, poster, move |error| {
        status.send_modify(|s| s.last_post_error = Some(error));
    })
}

pub(crate) async fn drain(
    notices: &mut Notices<impl NoticePoster>,
    writer: &mut PostgresJournal,
) -> Result<(), Error> {
    while !notices.step(writer).await? {
        notices.wait().await?;
    }
    Ok(())
}

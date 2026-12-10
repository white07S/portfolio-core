//! A journal kept in one file, as [JSON Lines](https://jsonlines.org): the manifest document on
//! the first line, then one turn document on each line, as the journal's codec encodes them.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use journal::{Append, Appended, Codec, CodecError, Frame, Journal, Limits, Page, RecordSeq, StoreError};
use node::{CommandData, RestoreError, decode_turn};
use serde::Serialize;

/// Why a journal file was not written or read. A line is counted from 1.
#[derive(Debug, thiserror::Error)]
pub(crate) enum JournalFileError {
    #[error("cannot read or write the journal file")]
    Io(#[from] std::io::Error),
    #[error("the journal failed")]
    Store(#[from] StoreError),
    #[error("line 1 is not a manifest within the limits")]
    Manifest(#[source] Option<CodecError>),
    #[error("line {line} is not a turn within the limits")]
    Turn {
        line: usize,
        #[source]
        source: Option<RestoreError>,
    },
}

/// Writes the manifest and every committed turn of `journal` to `path`, replacing the file.
///
/// # Errors
/// A journal that cannot be read, or a file that cannot be written.
pub(crate) async fn write_journal<J: Journal>(
    journal: &mut J,
    limits: Limits,
    path: &Path,
) -> Result<(), JournalFileError> {
    let mut out = BufWriter::new(File::create(path)?);
    let mut bytes = vec![0; limits.manifest_bytes().max(limits.turn_bytes())];
    let len = journal.manifest(&mut bytes).await?;
    line(&mut out, bytes.get(..len).ok_or(StoreError::Corrupt)?)?;
    let mut frames = [Frame::default(); 32];
    let mut after = RecordSeq::BEFORE_FIRST;
    loop {
        let page = journal.read(after, &mut bytes, &mut frames).await?;
        let mut rest = bytes.as_slice();
        for frame in frames.iter().take(page.turns) {
            let (document, tail) = rest.split_at_checked(frame.len).ok_or(StoreError::Corrupt)?;
            rest = tail;
            line(&mut out, document)?;
            after = frame.end;
        }
        if page.turns == 0 {
            break;
        }
    }
    Ok(out.flush()?)
}

fn line(out: &mut impl Write, document: &[u8]) -> std::io::Result<()> {
    out.write_all(document)?;
    out.write_all(b"\n")
}

/// A journal read from a file that [`write_journal`] made. It is read only: an append is
/// refused as [`StoreError::Unavailable`].
#[derive(Debug)]
pub(crate) struct JournalFile {
    manifest: Vec<u8>,
    /// Each turn's end position and document.
    turns: Vec<(RecordSeq, Vec<u8>)>,
}

impl JournalFile {
    /// Reads and checks the whole file, whose documents must be within `limits`.
    ///
    /// # Errors
    /// A file that cannot be read, or a line that is not the canonical document it should be.
    pub(crate) fn open(path: &Path, limits: Limits) -> Result<Self, JournalFileError> {
        let codec = Codec::new(limits);
        let mut lines = BufReader::new(File::open(path)?).split(b'\n');
        let manifest = lines.next().ok_or(JournalFileError::Manifest(None))??;
        if manifest.len() > limits.manifest_bytes() {
            return Err(JournalFileError::Manifest(None));
        }
        let mut scratch = vec![0; limits.turn_bytes()];
        let mut turns = Vec::new();
        for (number, document) in (2..).zip(lines) {
            let document = document?;
            let turn = decode_turn::<CommandData>(codec, &document, &mut scratch).map_err(|source| {
                JournalFileError::Turn {
                    line: number,
                    source: Some(source),
                }
            })?;
            let end = turn.footer().end;
            if turns.last().is_some_and(|(last, _)| *last >= end) {
                return Err(JournalFileError::Turn {
                    line: number,
                    source: None,
                });
            }
            turns.push((end, document));
        }
        Ok(Self { manifest, turns })
    }
}

impl Journal for JournalFile {
    async fn manifest(&mut self, out: &mut [u8]) -> Result<usize, StoreError> {
        let required = self.manifest.len();
        out.get_mut(..required)
            .ok_or(StoreError::BufferTooSmall { required })?
            .copy_from_slice(&self.manifest);
        Ok(required)
    }

    async fn append<I, O>(&mut self, _: Append<'_, I, O>) -> Result<Appended, StoreError>
    where
        I: Serialize + Sync,
        O: Serialize + Sync,
    {
        Err(StoreError::Unavailable)
    }

    async fn read(
        &mut self,
        after: RecordSeq,
        bytes: &mut [u8],
        frames: &mut [Frame],
    ) -> Result<Page, StoreError> {
        let start = if after == RecordSeq::BEFORE_FIRST {
            0
        } else {
            self.turns
                .binary_search_by_key(&after, |(end, _)| *end)
                .map_err(|_| StoreError::NotATurnEnd)?
                .saturating_add(1)
        };
        let mut rest = bytes;
        let mut count = 0_usize;
        for ((end, document), frame) in self.turns.iter().skip(start).zip(frames) {
            let len = document.len();
            let Some((into, tail)) = std::mem::take(&mut rest).split_at_mut_checked(len) else {
                // A page that already holds a turn ends before one that does not fit.
                if count > 0 {
                    break;
                }
                return Err(StoreError::BufferTooSmall { required: len });
            };
            into.copy_from_slice(document);
            rest = tail;
            *frame = Frame { end: *end, len };
            count = count.saturating_add(1);
        }
        Ok(Page {
            turns: count,
            committed_end: self.turns.last().map_or(RecordSeq::BEFORE_FIRST, |(end, _)| *end),
        })
    }
}

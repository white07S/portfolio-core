-- Apply once, atomically after 0001_journal.sql. Retain all published snapshots.
CREATE TABLE journal_snapshot (
    stream_id bytea NOT NULL,
    at_seq bigint NOT NULL CHECK (at_seq > 0),
    document bytea NOT NULL,
    PRIMARY KEY (stream_id, at_seq),
    FOREIGN KEY (stream_id, at_seq) REFERENCES journal_turn (stream_id, end_seq)
);

ALTER TABLE journal_snapshot ENABLE ROW LEVEL SECURITY;
ALTER TABLE journal_snapshot FORCE ROW LEVEL SECURITY;
CREATE POLICY journal_snapshot_read ON journal_snapshot FOR SELECT
    USING (current_setting('journal.writer', true) = 'on');
CREATE POLICY journal_snapshot_insert ON journal_snapshot FOR INSERT
    WITH CHECK (current_setting('journal.writer', true) = 'on');

UPDATE journal_schema SET version = 2;

-- Runtime role: grant SELECT, INSERT on journal_snapshot. No UPDATE or DELETE.
-- Existing turns, receipts and snapshots are never rewritten or pruned.

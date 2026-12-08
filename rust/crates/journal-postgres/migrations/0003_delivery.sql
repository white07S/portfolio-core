-- Apply once, atomically after 0002_snapshots.sql.
-- The publication destination of a stream: NULL until the next open fixes it, -1 for none.
ALTER TABLE journal_stream ADD COLUMN publication integer CHECK (publication BETWEEN -1 AND 65535);

CREATE TABLE journal_obligation (
    stream_id bytea NOT NULL REFERENCES journal_stream (stream_id),
    seq bigint NOT NULL CHECK (seq > 0),
    destination integer NOT NULL CHECK (destination BETWEEN 0 AND 65535),
    -- Projected into the outbox with its turn; the outbox row holds its progress.
    projected boolean NOT NULL,
    acknowledged boolean NOT NULL DEFAULT false,
    suppressed_by bigint,
    PRIMARY KEY (stream_id, seq, destination),
    FOREIGN KEY (stream_id, suppressed_by) REFERENCES journal_turn (stream_id, first_seq),
    CHECK (suppressed_by IS NULL OR (suppressed_by > seq AND NOT acknowledged)),
    CHECK (NOT projected OR (suppressed_by IS NULL AND NOT acknowledged))
);
CREATE INDEX journal_obligation_pending ON journal_obligation (stream_id, destination, seq)
    WHERE NOT projected AND NOT acknowledged AND suppressed_by IS NULL;

ALTER TABLE journal_obligation ENABLE ROW LEVEL SECURITY;
ALTER TABLE journal_obligation FORCE ROW LEVEL SECURITY;
CREATE POLICY journal_obligation_read ON journal_obligation FOR SELECT
    USING (current_setting('journal.writer', true) = 'on');
CREATE POLICY journal_obligation_insert ON journal_obligation FOR INSERT
    WITH CHECK (current_setting('journal.writer', true) = 'on');
CREATE POLICY journal_obligation_settle ON journal_obligation FOR UPDATE
    USING (current_setting('journal.writer', true) = 'on')
    WITH CHECK (current_setting('journal.writer', true) = 'on');

UPDATE journal_schema SET version = 3;

-- Runtime role: grant SELECT, INSERT on journal_obligation; UPDATE(acknowledged, suppressed_by)
-- on journal_obligation; UPDATE(publication) on journal_stream; and, when it publishes, INSERT
-- on outbox. No DELETE.

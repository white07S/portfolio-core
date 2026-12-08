-- Apply once, atomically, after inbox::MIGRATION. No delivery projection in this version.
CREATE TABLE journal_schema (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    version integer NOT NULL
);
INSERT INTO journal_schema (version) VALUES (1);

CREATE TABLE journal_stream (
    stream_id bytea PRIMARY KEY CHECK (octet_length(stream_id) = 16),
    writer_key integer GENERATED ALWAYS AS IDENTITY UNIQUE,
    manifest bytea NOT NULL,
    committed_end bigint NOT NULL DEFAULT 0 CHECK (committed_end >= 0)
);
CREATE TABLE journal_turn (
    stream_id bytea NOT NULL REFERENCES journal_stream (stream_id),
    first_seq bigint NOT NULL CHECK (first_seq > 0),
    end_seq bigint NOT NULL CHECK (end_seq >= first_seq),
    document bytea NOT NULL,
    receipt_ref bytea UNIQUE REFERENCES inbox_receipt (reference),
    PRIMARY KEY (stream_id, first_seq),
    UNIQUE (stream_id, end_seq)
);

ALTER TABLE journal_schema ENABLE ROW LEVEL SECURITY;
ALTER TABLE journal_schema FORCE ROW LEVEL SECURITY;
ALTER TABLE journal_stream ENABLE ROW LEVEL SECURITY;
ALTER TABLE journal_stream FORCE ROW LEVEL SECURITY;
ALTER TABLE journal_turn ENABLE ROW LEVEL SECURITY;
ALTER TABLE journal_turn FORCE ROW LEVEL SECURITY;
CREATE POLICY journal_schema_read ON journal_schema FOR SELECT USING (true);
CREATE POLICY journal_stream_read ON journal_stream FOR SELECT
    USING (current_setting('journal.writer', true) = 'on');
CREATE POLICY journal_stream_insert ON journal_stream FOR INSERT
    WITH CHECK (current_setting('journal.writer', true) = 'on');
CREATE POLICY journal_stream_advance ON journal_stream FOR UPDATE
    USING (current_setting('journal.writer', true) = 'on')
    WITH CHECK (current_setting('journal.writer', true) = 'on');
CREATE POLICY journal_turn_read ON journal_turn FOR SELECT
    USING (current_setting('journal.writer', true) = 'on');
CREATE POLICY journal_turn_insert ON journal_turn FOR INSERT
    WITH CHECK (current_setting('journal.writer', true) = 'on');

-- Runtime grants (separate non-owner, non-superuser, non-BYPASSRLS role):
-- SELECT on all journal tables; INSERT on journal_stream and journal_turn;
-- UPDATE(committed_end) on journal_stream; USAGE on journal_stream_writer_key_seq.
-- Inbox grants are documented in inbox::MIGRATION. No UPDATE/DELETE on historical rows.
-- The transaction-local markers guard accidental access, not authorization.

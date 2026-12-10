-- Apply once, atomically, after 0002_fees.sql. Schema version 3.

-- The audit log: one row per control-relevant journal record, chained per stream. `position`
-- counts the rows of a stream from 1; `hash` covers `prev_hash` and every other column.
CREATE TABLE projection_audit (
    stream_id bytea NOT NULL CHECK (octet_length(stream_id) = 16),
    position bigint NOT NULL CHECK (position > 0),
    seq bigint NOT NULL,
    -- The input of the record's turn, for an output record.
    cause_seq bigint,
    kind text NOT NULL,
    at_ns bigint NOT NULL,
    source integer NOT NULL,
    principal integer,
    scope text,
    -- The journal record's payload as JSON; for `manifest`, the manifest id.
    detail text NOT NULL,
    prev_hash bytea NOT NULL CHECK (octet_length(prev_hash) = 32),
    hash bytea NOT NULL CHECK (octet_length(hash) = 32),
    PRIMARY KEY (stream_id, position)
);

-- Where each stream's chain ends, and how far the journal is applied to it.
CREATE TABLE projection_audit_head (
    stream_id bytea PRIMARY KEY CHECK (octet_length(stream_id) = 16),
    applied_end bigint NOT NULL CHECK (applied_end >= 0),
    entries bigint NOT NULL CHECK (entries >= 0),
    hash bytea NOT NULL CHECK (octet_length(hash) = 32),
    manifest text,
    -- Set when the chain check fails: the first bad position. The log is not written then.
    broken_at bigint
);

-- Runtime grants: SELECT and INSERT on projection_audit; SELECT, INSERT and UPDATE on
-- projection_audit_head. A rebuild of the audit log also needs DELETE on both.

UPDATE projection_schema SET version = 3;

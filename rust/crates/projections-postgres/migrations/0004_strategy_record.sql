-- Apply once, atomically, after 0003_audit.sql. Schema version 4.
-- The current projector needs SELECT and INSERT. A rebuild also needs DELETE.
CREATE TABLE projection_strategy_record (
    stream_id bytea NOT NULL CHECK (octet_length(stream_id) = 16),
    seq bigint NOT NULL,
    at_ns bigint NOT NULL,
    strategy_tag integer NOT NULL,
    code integer NOT NULL,
    client_order_id text,
    instrument text,
    value_1 bigint,
    value_2 bigint,
    value_3 bigint,
    value_4 bigint,
    PRIMARY KEY (stream_id, seq)
);

-- Replay current projections from the start to pick up earlier decisions.
-- The audit projector has its own cursor in projection_audit_head.
DELETE FROM projection_cursor;

UPDATE projection_schema SET version = 4;

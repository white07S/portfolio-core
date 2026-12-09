-- Apply once, atomically, after the journal migrations, in the same schema.
-- Every table is derived from the journal and may be emptied and rebuilt at any time.
CREATE TABLE projection_schema (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    version integer NOT NULL
);
INSERT INTO projection_schema (version) VALUES (1);

-- The last journal position applied for each stream. Written in the same transaction as the rows.
CREATE TABLE projection_cursor (
    stream_id bytea PRIMARY KEY CHECK (octet_length(stream_id) = 16),
    applied_end bigint NOT NULL CHECK (applied_end >= 0)
);

-- Every row below carries `seq`, the journal position of the record that last set it.

-- The signed position after the latest booked execution.
CREATE TABLE projection_position (
    stream_id bytea NOT NULL,
    venue text NOT NULL,
    account text NOT NULL,
    instrument text NOT NULL,
    quantity numeric NOT NULL,
    seq bigint NOT NULL,
    PRIMARY KEY (stream_id, venue, account, instrument)
);

-- The latest status of each order; the working ones are those with a status that is not final.
CREATE TABLE projection_order (
    stream_id bytea NOT NULL,
    client_order_id text NOT NULL,
    status text NOT NULL CHECK (status IN (
        'waiting_for_approval', 'pending_new', 'working', 'partially_filled',
        'filled', 'cancelled', 'rejected', 'never_sent')),
    filled numeric NOT NULL,
    seq bigint NOT NULL,
    PRIMARY KEY (stream_id, client_order_id)
);

-- One row per execution the node booked.
CREATE TABLE projection_execution (
    stream_id bytea NOT NULL,
    venue text NOT NULL,
    account text NOT NULL,
    execution_id text NOT NULL,
    instrument text NOT NULL,
    client_order_id text NOT NULL,
    side text NOT NULL CHECK (side IN ('buy', 'sell')),
    quantity numeric NOT NULL,
    price numeric NOT NULL,
    executed_at_ns bigint NOT NULL,
    seq bigint NOT NULL,
    PRIMARY KEY (stream_id, venue, account, execution_id)
);

-- The latest change of each hold, identified by source, scope and reason; the current holds are
-- those with `placed`.
CREATE TABLE projection_hold (
    stream_id bytea NOT NULL,
    source text NOT NULL,
    scope text NOT NULL,
    placed boolean NOT NULL,
    reason text NOT NULL,
    restriction text NOT NULL,
    state text NOT NULL,
    seq bigint NOT NULL,
    PRIMARY KEY (stream_id, source, scope, reason)
);

-- Runtime grants (a non-owner, non-superuser role of its own): SELECT, INSERT, UPDATE and DELETE
-- on the projection_* tables; SELECT on journal_stream and journal_turn. No schema rights.

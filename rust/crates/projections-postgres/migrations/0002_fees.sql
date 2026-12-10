-- Apply once, atomically, after 0001_projections.sql. Schema version 2.
-- The runtime role also needs SELECT, INSERT, UPDATE and DELETE on projection_fee.

-- The latest change of each fee. An amount is in its currency; the fee is posted to cash only
-- once it is `applied`.
CREATE TABLE projection_fee (
    stream_id bytea NOT NULL,
    venue text NOT NULL,
    account text NOT NULL,
    fee_id text NOT NULL,
    execution_id text NOT NULL,
    currency text NOT NULL,
    amount numeric NOT NULL,
    status text NOT NULL CHECK (status IN ('applied', 'waiting', 'overdue')),
    -- Set while the fee waits for its execution.
    deadline_ns bigint,
    evidence text NOT NULL,
    seq bigint NOT NULL,
    PRIMARY KEY (stream_id, venue, account, fee_id)
);

-- Records applied before this table existed may hold fees: apply every stream again from the
-- start. The rows already there keep the record of the highest position, so they do not change.
DELETE FROM projection_cursor;

UPDATE projection_schema SET version = 2;

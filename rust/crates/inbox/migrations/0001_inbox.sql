-- Copy into the consuming service's migrations and apply in one transaction.
-- One inbox per consuming service; do not share its key space between independent consumers.
-- The receipt, journal decision and outbox rows MUST commit in the same transaction, with
-- synchronous_commit = on. Never prune receipts while a delivery can be replayed.
CREATE TABLE inbox_receipt (
    reference   bytea PRIMARY KEY CHECK (octet_length(reference) = 16),
    source      text COLLATE "C" NOT NULL,
    delivery_id text COLLATE "C" NOT NULL,
    payload     bytea NOT NULL,
    -- Adapter-owned versioned result/reference, including the original disposition.
    result      bytea NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (source, delivery_id)
);

-- Poison inputs never enter a turn. Keep every distinct payload, including conflicting
-- deliveries; adapters serialize retries and compare exact bytes before inserting a new row.
CREATE TABLE inbox_poison (
    id            bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    source        text COLLATE "C" NOT NULL,
    delivery_id   text COLLATE "C" NOT NULL,
    payload       bytea NOT NULL,
    reason        text NOT NULL CHECK (reason IN
                      ('undecodable', 'unknown_type', 'unknown_version', 'max_deliveries',
                       'conflicting_duplicate')),
    created_at    timestamptz NOT NULL DEFAULT now(),
    -- A pending alert/fault obligation survives death between parking and the hook.
    alerted_at    timestamptz
);
CREATE INDEX inbox_poison_identity ON inbox_poison (source, delivery_id);
CREATE INDEX inbox_poison_pending ON inbox_poison (id) WHERE alerted_at IS NULL;

ALTER TABLE inbox_receipt ENABLE ROW LEVEL SECURITY;
ALTER TABLE inbox_receipt FORCE ROW LEVEL SECURITY;
ALTER TABLE inbox_poison ENABLE ROW LEVEL SECURITY;
ALTER TABLE inbox_poison FORCE ROW LEVEL SECURITY;

-- SET LOCAL inbox.consumer = 'on' in the caller's transaction. Like the outbox marker this
-- is an accidental-access guard, NOT authorization: roles able to SET can choose the marker.
-- Use a non-superuser/non-BYPASSRLS runtime role and grants: SELECT/INSERT on receipts,
-- SELECT/INSERT plus UPDATE(alerted_at) on poison, and USAGE on the poison identity sequence.
-- Keep migration ownership separate. Never grant receipt UPDATE/DELETE to the runtime role.
CREATE POLICY inbox_receipt_read ON inbox_receipt FOR SELECT
    USING (current_setting('inbox.consumer', true) = 'on');
CREATE POLICY inbox_receipt_insert ON inbox_receipt FOR INSERT
    WITH CHECK (current_setting('inbox.consumer', true) = 'on');
CREATE POLICY inbox_poison_read ON inbox_poison FOR SELECT
    USING (current_setting('inbox.consumer', true) = 'on');
CREATE POLICY inbox_poison_insert ON inbox_poison FOR INSERT
    WITH CHECK (current_setting('inbox.consumer', true) = 'on' AND alerted_at IS NULL);
CREATE POLICY inbox_poison_alert ON inbox_poison FOR UPDATE
    USING (current_setting('inbox.consumer', true) = 'on')
    WITH CHECK (current_setting('inbox.consumer', true) = 'on');

-- Receipt insertion: INSERT ... ON CONFLICT (source, delivery_id) DO NOTHING RETURNING ... .
-- If no row returns, SELECT the original in a NEW statement (READ COMMITTED snapshot).
-- A same-statement CTE can miss a concurrent winner. Under REPEATABLE READ/SERIALIZABLE,
-- retry the whole transaction on serialization failure. A reference PK collision is an error.
-- Feed the original payload/result to inbox::record; never DO UPDATE on a duplicate.

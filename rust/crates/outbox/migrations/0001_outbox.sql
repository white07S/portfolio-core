-- The outbox table. Copy this file into your service's migrations; it uses unqualified names, so
-- it lands in the first schema of the migrating role's search_path.
--
-- A service inserts a row in the same transaction as its state (`outbox::insert`); the relay
-- publishes the rows in `seq` order and sets `sent_at`.
--
-- Row-level security: any role may insert; only a transaction that has run
-- `SET LOCAL outbox.relay = 'on'` (the relay does) may read, update or delete rows. This is a
-- guard against a service reading or rewriting events by accident, not a security boundary
-- against a role that can run SET. Pair it with grants: give service roles INSERT only, and the
-- relay's role SELECT and UPDATE (and DELETE, if you prune sent rows).

CREATE TABLE outbox (
    seq             bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    -- The envelope's id; also the broker's message id (Nats-Msg-Id).
    id              text        NOT NULL UNIQUE,
    subject         text        NOT NULL,
    -- The encoded envelope, exactly as it is published.
    payload         text        NOT NULL,
    created_at      timestamptz NOT NULL DEFAULT now(),
    sent_at         timestamptz,
    attempts        integer     NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    last_error      text,
    -- Set when the operator-alert hook has been called for this row.
    alerted_at      timestamptz
);

-- The relay's read: unsent rows in order.
CREATE INDEX outbox_unsent ON outbox (seq) WHERE sent_at IS NULL;

ALTER TABLE outbox ENABLE ROW LEVEL SECURITY;
ALTER TABLE outbox FORCE ROW LEVEL SECURITY;

CREATE POLICY outbox_insert ON outbox FOR INSERT
    WITH CHECK (sent_at IS NULL AND attempts = 0 AND alerted_at IS NULL AND last_error IS NULL);
CREATE POLICY outbox_relay_read ON outbox FOR SELECT
    USING (current_setting('outbox.relay', true) = 'on');
CREATE POLICY outbox_relay_update ON outbox FOR UPDATE
    USING (current_setting('outbox.relay', true) = 'on')
    WITH CHECK (current_setting('outbox.relay', true) = 'on');
CREATE POLICY outbox_relay_delete ON outbox FOR DELETE
    USING (current_setting('outbox.relay', true) = 'on');

-- Sent rows stay (their ids are what makes a retry harmless). To prune, run as the relay's role:
--   SET LOCAL outbox.relay = 'on';
--   DELETE FROM outbox WHERE sent_at < now() - interval '7 days';

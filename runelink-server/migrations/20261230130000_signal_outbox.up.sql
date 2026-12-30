-- Set once Signal sent something to another account than the contact's, so that
-- nothing more goes there.
ALTER TABLE signal_conversations
    ADD COLUMN is_stopped BOOLEAN NOT NULL DEFAULT FALSE;

-- Whether what this host stores of a message has more than Signal does, such as
-- what the person calls others, so that it must not be sent there.
ALTER TABLE signal_messages
    ADD COLUMN is_rewritten BOOLEAN NOT NULL DEFAULT FALSE;

-- What the person did here that Signal hasn't been told yet. A row is stored
-- along with the change to the message, and is gone once Signal answered.
CREATE TABLE signal_outbox (
    id UUID PRIMARY KEY,
    -- The order to send in
    position BIGINT NOT NULL GENERATED ALWAYS AS IDENTITY,
    message_id UUID NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('send', 'edit', 'delete')),
    -- The text to send, unless it is a deletion
    body TEXT CHECK ((body IS NULL) = (kind = 'delete')),
    -- Set before signal-cli is asked to send it. If it is still there after
    -- that was interrupted, nobody knows whether it was sent.
    is_sending BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX signal_outbox_position ON signal_outbox (position);
CREATE INDEX signal_outbox_message_id ON signal_outbox (message_id);

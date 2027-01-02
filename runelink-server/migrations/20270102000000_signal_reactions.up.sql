ALTER TABLE signal_outbox DROP CONSTRAINT signal_outbox_kind_check;
ALTER TABLE signal_outbox ADD CONSTRAINT signal_outbox_kind_check
    CHECK (kind IN ('send', 'edit', 'delete', 'react', 'unreact'));

COMMENT ON COLUMN signal_outbox.body IS
    'The text to send, or the emoji of a reaction, unless it is a deletion';

-- In Unix milliseconds, when the person last changed their reaction to the
-- message, here or on their phone, so that an earlier one that arrives later
-- doesn't replace it
ALTER TABLE signal_messages ADD COLUMN reacted_at BIGINT;

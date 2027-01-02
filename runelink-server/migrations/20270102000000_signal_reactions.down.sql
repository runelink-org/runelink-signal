ALTER TABLE signal_messages DROP COLUMN reacted_at;

COMMENT ON COLUMN signal_outbox.body IS NULL;

DELETE FROM signal_outbox WHERE kind IN ('react', 'unreact');
ALTER TABLE signal_outbox DROP CONSTRAINT signal_outbox_kind_check;
ALTER TABLE signal_outbox ADD CONSTRAINT signal_outbox_kind_check
    CHECK (kind IN ('send', 'edit', 'delete'));

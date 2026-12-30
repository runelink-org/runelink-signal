DROP TABLE signal_outbox;
ALTER TABLE signal_conversations DROP COLUMN is_stopped;
ALTER TABLE signal_messages DROP COLUMN is_rewritten;

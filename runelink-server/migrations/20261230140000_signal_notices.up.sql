-- Set once the person was told that signal-cli lacks the account, and the DM
-- channel in which they are told such things.
ALTER TABLE signal_account
    ADD COLUMN lost_at TIMESTAMPTZ,
    ADD COLUMN notices_dm_channel_id UUID;

-- New keys, and so new safety numbers, of contacts that signal-cli doesn't
-- trust, since they may not be who the person thinks. The person is told in a
-- message, and trusts one by replying to that.
CREATE TABLE signal_new_keys (
    aci UUID PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    message_id UUID NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    is_confirmed BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE INDEX signal_new_keys_message_id ON signal_new_keys (message_id);

-- The messages that Signal has too. Signal names one by its author and the time
-- it was sent, in Unix milliseconds, and every edit gives it another time that
-- names it as well.
CREATE TABLE signal_messages (
    dm_channel_id UUID NOT NULL
        REFERENCES signal_conversations (dm_channel_id) ON DELETE CASCADE,
    author_aci UUID NOT NULL,
    sent_at BIGINT NOT NULL,
    -- NULL if it was deleted before it arrived
    message_id UUID REFERENCES messages (id) ON DELETE CASCADE,
    PRIMARY KEY (author_aci, sent_at, dm_channel_id)
);

CREATE INDEX signal_messages_message_id ON signal_messages (message_id);

-- When disappearing messages do.
CREATE TABLE signal_expirations (
    message_id UUID PRIMARY KEY REFERENCES messages (id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX signal_expirations_expires_at ON signal_expirations (expires_at);

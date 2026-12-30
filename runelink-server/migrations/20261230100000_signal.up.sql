-- The Signal account that this host is linked to. A host only ever serves one,
-- so that two accounts' conversations are never mixed.
CREATE TABLE signal_account (
    id BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    aci UUID NOT NULL,
    -- The person whose account it is
    user_name TEXT NOT NULL,
    user_host TEXT NOT NULL,
    -- When the person's account on their home host was created, once it is
    -- known, since someone else can later register their name
    user_created_at TIMESTAMPTZ,
    -- Where to continue in signal-cli's events
    last_event_id TEXT,
    -- When the person was told that signal-cli lacks the account, until it is
    -- back
    lost_at TIMESTAMPTZ,
    -- Where the person is told such things
    notices_dm_channel_id UUID,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- The DM channels of Signal's chats: one with a contact, or a group's.
CREATE TABLE signal_conversations (
    -- Chosen and stored before the DM channel is created, so that trying again
    -- after an interruption doesn't create a second one
    dm_channel_id UUID PRIMARY KEY,
    contact_aci UUID UNIQUE,
    group_id TEXT UNIQUE,
    -- Why Signal wouldn't take messages here, if so, in words for the person
    refusal TEXT,
    -- Set once Signal sent something to another account than the contact's, so
    -- that nothing more goes there
    is_stopped BOOLEAN NOT NULL DEFAULT FALSE,
    -- After how many seconds messages disappear, or 0 if they don't
    expires_in INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (num_nonnulls(contact_aci, group_id) = 1)
);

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
    -- Whether what this host stores of it has more than Signal does, such as
    -- what the person calls others, so that it must not be sent there
    is_rewritten BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (author_aci, sent_at, dm_channel_id)
);

CREATE INDEX signal_messages_message_id ON signal_messages (message_id);

-- When disappearing messages do.
CREATE TABLE signal_expirations (
    message_id UUID PRIMARY KEY REFERENCES messages (id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX signal_expirations_expires_at ON signal_expirations (expires_at);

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

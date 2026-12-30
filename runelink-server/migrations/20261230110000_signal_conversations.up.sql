-- When the person's account on their home host was created, once it is known,
-- since someone else can later register their name
ALTER TABLE signal_account ADD COLUMN user_created_at TIMESTAMPTZ;

-- The DM channels of Signal's chats: one with a contact, or a group's.
CREATE TABLE signal_conversations (
    -- Chosen and stored before the DM channel is created, so that trying again
    -- after an interruption doesn't create a second one
    dm_channel_id UUID PRIMARY KEY,
    contact_aci UUID UNIQUE,
    group_id TEXT UNIQUE,
    -- Why Signal wouldn't take messages here, if so, in words for the person
    refusal TEXT,
    -- After how many seconds messages disappear, or 0 if they don't
    expires_in INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK (num_nonnulls(contact_aci, group_id) = 1)
);

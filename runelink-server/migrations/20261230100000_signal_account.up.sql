-- The Signal account that this host is linked to. A host only ever serves one,
-- so that two accounts' conversations are never mixed.
CREATE TABLE signal_account (
    id BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id),
    aci UUID NOT NULL,
    -- The person whose account it is
    user_name TEXT NOT NULL,
    user_host TEXT NOT NULL,
    -- Where to continue in signal-cli's events
    last_event_id TEXT,
    -- When signal-cli was first seen without the account, until it is back
    missing_since TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

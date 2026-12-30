DROP TABLE signal_new_keys;
ALTER TABLE signal_account
    DROP COLUMN lost_at,
    DROP COLUMN notices_dm_channel_id;

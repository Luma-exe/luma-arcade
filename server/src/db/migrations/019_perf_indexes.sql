-- Indexes for queries that run constantly: the open-game lookup, a person's
-- play sessions (usage limits, history) and the guest-link list per account.
CREATE INDEX IF NOT EXISTS game_plays_open ON game_plays (started_at DESC) WHERE ended_at IS NULL;
CREATE INDEX IF NOT EXISTS play_sessions_user_ended ON play_sessions (user_id, ended_at);
CREATE INDEX IF NOT EXISTS guest_links_user_live ON guest_links (user_id, created_at DESC) WHERE account_deleted_at IS NULL;

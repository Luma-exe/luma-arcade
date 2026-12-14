-- Indexes for the play history lists (a user's sessions by date) and for
-- finding sessions that are still open.
CREATE INDEX IF NOT EXISTS play_sessions_user_started ON play_sessions (user_id, started_at);
CREATE INDEX IF NOT EXISTS play_sessions_open ON play_sessions (ended_at) WHERE ended_at IS NULL;

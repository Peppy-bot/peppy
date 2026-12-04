-- The read-only API of the users: the tokens that open it, and what the
-- service needs to find the set of a pull request.

-- The time of the newest report of a set: a round, or a review that did not
-- complete. The set of a pull request is the set whose newest report names it
-- and arrived last. `updated_at` is not that time, because a mark, a reopen or
-- an applied suggestion also changes it. SQLite adds a NOT NULL column only
-- with a default. The newest report of a completed set is its newest round, so
-- `last_round_at` is that time exactly; for a failed set, `updated_at` is the
-- best value that the store holds.
ALTER TABLE sets ADD COLUMN last_report_at TEXT NOT NULL DEFAULT '';
UPDATE sets SET last_report_at = CASE
  WHEN status = 'completed' THEN COALESCE(last_round_at, updated_at)
  ELSE updated_at
END;

-- Finds the sets of a pull request with no scan of the table.
CREATE INDEX set_pull_requests_by_pull ON set_pull_requests (repository, number);

-- The read-only API tokens of the users. The service keeps the SHA-256 hash
-- of a token, never the token.
CREATE TABLE api_tokens (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  -- The GitHub user who made the token. The service checks the teams of this
  -- user, by the identifier, on each request of the token.
  user_id INTEGER NOT NULL,
  login TEXT NOT NULL,
  name TEXT NOT NULL,
  -- The SHA-256 hash of the token, in hexadecimal.
  token_hash TEXT NOT NULL UNIQUE,
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  -- NULL while no request used the token.
  last_used_at TEXT,
  -- NULL while the user did not revoke the token.
  revoked_at TEXT
) STRICT;

CREATE INDEX api_tokens_by_user ON api_tokens (user_id);
-- The daily work deletes the expired tokens by this index.
CREATE INDEX api_tokens_by_expiry ON api_tokens (expires_at);

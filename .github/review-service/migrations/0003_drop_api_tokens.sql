-- The read-only API takes the GitHub token of its user (src/read-api.ts),
-- so the service keeps no token of its own. Dropping the table also drops
-- its indexes.
DROP TABLE api_tokens;

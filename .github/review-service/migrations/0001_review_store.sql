-- The store of the review service: sets, their pull requests, their rounds,
-- their findings and the events of their findings. A delete of a set deletes
-- each row that refers to it.

CREATE TABLE sets (
  key TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('set', 'pull')),
  -- The branch of a set. NULL for a pull request alone.
  branch TEXT,
  -- The number of the newest round. 0 while the set has no round.
  latest_round_number INTEGER NOT NULL,
  -- The result of the newest report: a round, or a review that did not complete.
  -- The newest report is the one that arrived last.
  status TEXT NOT NULL CHECK (status IN ('completed', 'failed')),
  -- The error of the newest report. NULL when the newest report is a round.
  last_error TEXT,
  -- The URL of the run of the newest report.
  last_run_url TEXT NOT NULL,
  -- The run of the newest failed report. NULL while the set has none. A
  -- failed report of the same run is that report sent again.
  failed_run_id INTEGER,
  failed_run_attempt INTEGER,
  -- The number of the reports that the set holds. A report writes the set
  -- only when this number is the one that it read.
  report_revision INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  last_round_at TEXT
) STRICT;

CREATE INDEX sets_by_update ON sets (updated_at);

CREATE TABLE set_pull_requests (
  set_key TEXT NOT NULL REFERENCES sets (key) ON DELETE CASCADE,
  repository TEXT NOT NULL,
  number INTEGER NOT NULL,
  -- 1 while the pull request is one of the pull requests of the newest round.
  in_set INTEGER NOT NULL CHECK (in_set IN (0, 1)),
  -- 1 while the pull request is one of the pull requests of the newest failed
  -- report.
  in_failed_report INTEGER NOT NULL DEFAULT 0 CHECK (in_failed_report IN (0, 1)),
  -- What the newest round that read the pull request gave. NULL while no
  -- round read it.
  head_sha TEXT,
  base_branch TEXT,
  draft INTEGER CHECK (draft IN (0, 1)),
  reviewed INTEGER CHECK (reviewed IN (0, 1)),
  status_state TEXT CHECK (status_state IN ('success', 'failure')),
  status_description TEXT,
  -- What GitHub gave when the service last read the pull request.
  github_state TEXT NOT NULL CHECK (github_state IN ('open', 'closed', 'merged')),
  head_branch TEXT,
  head_is_fork INTEGER CHECK (head_is_fork IN (0, 1)),
  approvable INTEGER NOT NULL DEFAULT 0 CHECK (approvable IN (0, 1)),
  state_checked_at TEXT,
  -- What the App wrote on the pull request.
  summary_comment_id INTEGER,
  approved_sha TEXT,
  approved_review_id INTEGER,
  PRIMARY KEY (set_key, repository, number)
) STRICT;

CREATE INDEX set_pull_requests_by_state_check ON set_pull_requests (github_state, state_checked_at);

CREATE TABLE rounds (
  set_key TEXT NOT NULL REFERENCES sets (key) ON DELETE CASCADE,
  round_number INTEGER NOT NULL,
  run_id INTEGER NOT NULL,
  run_attempt INTEGER NOT NULL,
  run_url TEXT NOT NULL,
  kept_from_round INTEGER,
  -- JSON: the pull requests that the round read, each with its head, its
  -- base branch, its status and whether the review read a file of it.
  heads_json TEXT NOT NULL,
  -- JSON: the warnings of the round, each with its pull request.
  warnings_json TEXT NOT NULL,
  model TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (set_key, round_number)
) STRICT;

-- A run gives one round of a set at most. A round report of the run of a
-- round that the set holds is that round sent again.
CREATE UNIQUE INDEX rounds_by_run ON rounds (set_key, run_id, run_attempt);

CREATE TABLE findings (
  id TEXT PRIMARY KEY,
  set_key TEXT NOT NULL REFERENCES sets (key) ON DELETE CASCADE,
  repository TEXT NOT NULL,
  pr_number INTEGER NOT NULL,
  first_round INTEGER NOT NULL,
  last_round INTEGER NOT NULL,
  path TEXT NOT NULL,
  start_line INTEGER NOT NULL,
  end_line INTEGER NOT NULL,
  original_commit TEXT NOT NULL,
  severity TEXT NOT NULL CHECK (severity IN ('critical', 'high', 'medium', 'low')),
  category TEXT NOT NULL,
  title TEXT NOT NULL,
  body TEXT NOT NULL,
  suggestion_json TEXT,
  excerpt_json TEXT,
  state TEXT NOT NULL CHECK (state IN ('open', 'will_not_fix', 'addressed', 'out_of_set')),
  addressed_in_round INTEGER,
  marked_by TEXT,
  marked_at TEXT,
  mark_reason TEXT
) STRICT;

CREATE INDEX findings_by_set ON findings (set_key, state);

CREATE TABLE finding_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  finding_id TEXT NOT NULL REFERENCES findings (id) ON DELETE CASCADE,
  set_key TEXT NOT NULL REFERENCES sets (key) ON DELETE CASCADE,
  event_type TEXT NOT NULL CHECK (
    event_type IN ('addressed', 'will_not_fix', 'reopened', 'out_of_set', 'rejoined', 'suggestion_applied')
  ),
  -- The GitHub login of the user. NULL for an event of a round.
  actor TEXT,
  round_number INTEGER,
  reason TEXT,
  commit_sha TEXT,
  created_at TEXT NOT NULL
) STRICT;

CREATE INDEX finding_events_by_set ON finding_events (set_key, finding_id);
-- The delete of a finding finds its events by this index, not by a scan of the table.
CREATE INDEX finding_events_by_finding ON finding_events (finding_id);

// The D1 store of the service. Each write that has more than one statement is
// one `db.batch`, which D1 runs as one transaction. D1 has no transaction
// that stays open between two calls, so each batch holds its own guards.
//
// An `open` finding always belongs to a pull request that is `in_set`: a
// round moves the `open` findings of a pull request that left the set to
// `out_of_set`, and a reopen gives `out_of_set` to a finding of such a pull
// request. The count of the `open` findings of a set is thus the count of the
// open findings of its `in_set` pull requests.

import { SEVERITIES, type Category, type FindingState, type RepositoryName, type Severity } from "./constants";
import type { SetKey } from "./keys";
import type {
  Excerpt,
  FailedReport,
  PullStatusState,
  ReportedPull,
  RoundReport,
  RunReference,
  Suggestion,
  Warning,
} from "./reports";

export type ReportStatus = "completed" | "failed";
export type GitHubPullState = "open" | "closed" | "merged";
export type EventType = "addressed" | "will_not_fix" | "reopened" | "out_of_set" | "rejoined" | "suggestion_applied";

export interface SetRow {
  key: SetKey;
  kind: "set" | "pull";
  branch: string | null;
  latest_round_number: number;
  status: ReportStatus;
  last_error: string | null;
  last_run_url: string;
  failed_run_id: number | null;
  failed_run_attempt: number | null;
  report_revision: number;
  created_at: string;
  updated_at: string;
  // The time of the newest report: a round, or a review that did not
  // complete. A change of a finding moves `updated_at` alone.
  last_report_at: string;
  last_round_at: string | null;
}

export interface PullRow {
  set_key: SetKey;
  repository: RepositoryName;
  number: number;
  in_set: boolean;
  in_failed_report: boolean;
  head_sha: string | null;
  base_branch: string | null;
  draft: boolean | null;
  reviewed: boolean | null;
  status_state: PullStatusState | null;
  status_description: string | null;
  github_state: GitHubPullState;
  head_branch: string | null;
  head_is_fork: boolean | null;
  state_checked_at: string | null;
  summary_comment_id: number | null;
  approved_sha: string | null;
  approved_review_id: number | null;
}

export interface Finding {
  id: string;
  set_key: SetKey;
  repository: RepositoryName;
  pr_number: number;
  first_round: number;
  last_round: number;
  path: string;
  start_line: number;
  end_line: number;
  original_commit: string;
  severity: Severity;
  category: Category;
  title: string;
  body: string;
  suggestion: Suggestion | null;
  excerpt: Excerpt | null;
  state: FindingState;
  addressed_in_round: number | null;
  marked_by: string | null;
  marked_at: string | null;
  mark_reason: string | null;
}

export interface FindingEvent {
  id: number;
  finding_id: string;
  event_type: EventType;
  actor: string | null;
  round_number: number | null;
  reason: string | null;
  commit_sha: string | null;
  created_at: string;
}

export type RoundHead = Omit<ReportedPull, "warnings">;
export type RoundWarning = Warning & { repository: RepositoryName; number: number };

export interface Round {
  set_key: SetKey;
  round_number: number;
  run: RunReference;
  kept_from_round: number | null;
  heads: RoundHead[];
  warnings: RoundWarning[];
  model: string;
  created_at: string;
}

export interface RoundListEntry {
  round_number: number;
  kept_from_round: number | null;
  created_at: string;
}

export type SeverityCounts = Record<Severity, number>;

// The count of the open findings of one pull request that have one severity
// and one category.
export interface KindCount {
  severity: Severity;
  category: Category;
  count: number;
}

// A batch that a constraint of the store refused. Another write changed the
// set after the caller read it, so the caller must read the set again.
export class StoreConflict extends Error {
  constructor() {
    super("Another write changed the set at the same time.");
    this.name = "StoreConflict";
  }
}

type Flag = 0 | 1;

function flag(value: boolean): Flag {
  return value ? 1 : 0;
}

function truth(value: Flag | null): boolean | null {
  return value === null ? null : value === 1;
}

type StoredPullRow = Omit<PullRow, "in_set" | "in_failed_report" | "draft" | "reviewed" | "head_is_fork"> & {
  in_set: Flag;
  in_failed_report: Flag;
  draft: Flag | null;
  reviewed: Flag | null;
  head_is_fork: Flag | null;
};

function decodePullRow(row: StoredPullRow): PullRow {
  return {
    ...row,
    in_set: row.in_set === 1,
    in_failed_report: row.in_failed_report === 1,
    draft: truth(row.draft),
    reviewed: truth(row.reviewed),
    head_is_fork: truth(row.head_is_fork),
  };
}

type StoredFinding = Omit<Finding, "suggestion" | "excerpt"> & {
  suggestion_json: string | null;
  excerpt_json: string | null;
};

function decodeFinding(row: StoredFinding): Finding {
  const { suggestion_json: suggestionJson, excerpt_json: excerptJson, ...rest } = row;
  return {
    ...rest,
    suggestion: suggestionJson === null ? null : (JSON.parse(suggestionJson) as Suggestion),
    excerpt: excerptJson === null ? null : (JSON.parse(excerptJson) as Excerpt),
  };
}

interface StoredRound {
  set_key: SetKey;
  round_number: number;
  run_id: number;
  run_attempt: number;
  run_url: string;
  kept_from_round: number | null;
  heads_json: string;
  warnings_json: string;
  model: string;
  created_at: string;
}

function decodeRound(row: StoredRound): Round {
  return {
    set_key: row.set_key,
    round_number: row.round_number,
    run: { id: row.run_id, attempt: row.run_attempt, url: row.run_url },
    kept_from_round: row.kept_from_round,
    heads: JSON.parse(row.heads_json) as RoundHead[],
    warnings: JSON.parse(row.warnings_json) as RoundWarning[],
    model: row.model,
    created_at: row.created_at,
  };
}

function emptySeverityCounts(): SeverityCounts {
  return { critical: 0, high: 0, medium: 0, low: 0 };
}

function totalOf(counts: SeverityCounts): number {
  return SEVERITIES.reduce((sum, severity) => sum + counts[severity], 0);
}

export async function readSet(db: D1Database, key: SetKey): Promise<SetRow | null> {
  return db.prepare(SELECT_SET).bind(key).first<SetRow>();
}

const SELECT_SET = "SELECT * FROM sets WHERE key = ?1";
const SELECT_PULLS = "SELECT * FROM set_pull_requests WHERE set_key = ?1 ORDER BY repository, number";
const SEVERITY_ORDER = "CASE severity WHEN 'critical' THEN 0 WHEN 'high' THEN 1 WHEN 'medium' THEN 2 ELSE 3 END";
const SELECT_FINDINGS = `SELECT * FROM findings WHERE set_key = ?1
  ORDER BY repository, pr_number, ${SEVERITY_ORDER}, path, start_line, rowid`;

export async function readPulls(db: D1Database, key: SetKey): Promise<PullRow[]> {
  const { results } = await db.prepare(SELECT_PULLS).bind(key).all<StoredPullRow>();
  return results.map(decodePullRow);
}

export async function readFindings(db: D1Database, key: SetKey): Promise<Finding[]> {
  const { results } = await db.prepare(SELECT_FINDINGS).bind(key).all<StoredFinding>();
  return results.map(decodeFinding);
}

// The whole of one set, as one report left it.
export interface SetView {
  set: SetRow;
  pulls: PullRow[];
  findings: Finding[];
  // The newest round, or null while the set has no round.
  newestRound: Round | null;
}

// Reads the set, its pull requests, its findings and its newest round in one
// batch, which D1 runs as one transaction: a report that arrives at the same
// time is in each part or in none. Null when the store holds no such set.
export async function readSetView(db: D1Database, key: SetKey): Promise<SetView | null> {
  const [sets, pulls, findings, rounds] = await db.batch([
    db.prepare(SELECT_SET).bind(key),
    db.prepare(SELECT_PULLS).bind(key),
    db.prepare(SELECT_FINDINGS).bind(key),
    db
      .prepare(
        `SELECT r.* FROM rounds r JOIN sets s ON s.key = r.set_key AND s.latest_round_number = r.round_number
         WHERE r.set_key = ?1`,
      )
      .bind(key),
  ]);
  const [set] = (sets?.results ?? []) as SetRow[];
  if (set === undefined) {
    return null;
  }
  const [newestRound] = (rounds?.results ?? []) as StoredRound[];
  return {
    set,
    pulls: ((pulls?.results ?? []) as StoredPullRow[]).map(decodePullRow),
    findings: ((findings?.results ?? []) as StoredFinding[]).map(decodeFinding),
    newestRound: newestRound === undefined ? null : decodeRound(newestRound),
  };
}

// The findings that a reader of a set asks for: the open findings, or each
// finding whatever its state.
export const FINDING_SELECTIONS = ["open", "all"] as const;
export type FindingSelection = (typeof FINDING_SELECTIONS)[number];

export function selectFindings(findings: readonly Finding[], selection: FindingSelection): Finding[] {
  return selection === "all" ? [...findings] : findings.filter((finding) => finding.state === "open");
}

export async function readFinding(db: D1Database, key: SetKey, findingId: string): Promise<Finding | null> {
  const row = await db
    .prepare("SELECT * FROM findings WHERE id = ?1 AND set_key = ?2")
    .bind(findingId, key)
    .first<StoredFinding>();
  return row === null ? null : decodeFinding(row);
}

export async function readEvents(db: D1Database, key: SetKey): Promise<FindingEvent[]> {
  const { results } = await db
    .prepare(
      `SELECT id, finding_id, event_type, actor, round_number, reason, commit_sha, created_at
       FROM finding_events WHERE set_key = ?1 ORDER BY id`,
    )
    .bind(key)
    .all<FindingEvent>();
  return results;
}

export async function readRound(db: D1Database, key: SetKey, roundNumber: number): Promise<Round | null> {
  const row = await db
    .prepare("SELECT * FROM rounds WHERE set_key = ?1 AND round_number = ?2")
    .bind(key, roundNumber)
    .first<StoredRound>();
  return row === null ? null : decodeRound(row);
}

// The number of the round that the run gave the set, or null when the set
// holds no round of the run.
export async function readRoundNumberOfRun(
  db: D1Database,
  key: SetKey,
  run: Pick<RunReference, "id" | "attempt">,
): Promise<number | null> {
  const row = await db
    .prepare("SELECT round_number FROM rounds WHERE set_key = ?1 AND run_id = ?2 AND run_attempt = ?3")
    .bind(key, run.id, run.attempt)
    .first<{ round_number: number }>();
  return row?.round_number ?? null;
}

export async function readRoundList(db: D1Database, key: SetKey): Promise<RoundListEntry[]> {
  const { results } = await db
    .prepare(
      "SELECT round_number, kept_from_round, created_at FROM rounds WHERE set_key = ?1 ORDER BY round_number DESC",
    )
    .bind(key)
    .all<RoundListEntry>();
  return results;
}

type PullCounts = Map<string, KindCount[]>;

function pullCountKey(repository: string, number: number): string {
  return `${repository}#${number}`;
}

// The open findings of the sets of `keys`, counted for each set, pull request,
// severity and category.
async function readOpenCountsOfSets(db: D1Database, keys: readonly SetKey[]): Promise<Map<SetKey, PullCounts>> {
  const counts = new Map<SetKey, PullCounts>();
  if (keys.length === 0) {
    return counts;
  }
  const { results } = await db
    .prepare(
      `SELECT set_key, repository, pr_number, severity, category, COUNT(*) AS count FROM findings
       WHERE state = 'open' AND set_key IN (SELECT value FROM json_each(?1))
       GROUP BY set_key, repository, pr_number, severity, category`,
    )
    .bind(JSON.stringify(keys))
    .all<{ set_key: SetKey; repository: string; pr_number: number } & KindCount>();
  for (const { set_key: key, repository, pr_number: number, severity, category, count } of results) {
    const ofSet = counts.get(key) ?? new Map<string, KindCount[]>();
    const ofPull = ofSet.get(pullCountKey(repository, number)) ?? [];
    ofPull.push({ severity, category, count });
    ofSet.set(pullCountKey(repository, number), ofPull);
    counts.set(key, ofSet);
  }
  return counts;
}

// The open findings of one set: for each of its pull requests, and in total.
export class OpenCounts {
  constructor(private readonly counts: ReadonlyMap<string, readonly KindCount[]>) {}

  // The counts of the open findings of the pull request, one for each pair
  // of a severity and a category that its open findings have, in no order.
  ofPull(repository: string, number: number): readonly KindCount[] {
    return this.counts.get(pullCountKey(repository, number)) ?? [];
  }

  bySeverity(): SeverityCounts {
    const sum = emptySeverityCounts();
    for (const kinds of this.counts.values()) {
      for (const kind of kinds) {
        sum[kind.severity] += kind.count;
      }
    }
    return sum;
  }

  total(): number {
    return totalOf(this.bySeverity());
  }
}

export async function readOpenCounts(db: D1Database, key: SetKey): Promise<OpenCounts> {
  const counts = await readOpenCountsOfSets(db, [key]);
  return new OpenCounts(counts.get(key) ?? new Map());
}

async function runBatch(db: D1Database, statements: D1PreparedStatement[]): Promise<D1Result[]> {
  try {
    return await db.batch(statements);
  } catch (error) {
    if (error instanceof Error && error.message.includes("SQLITE_CONSTRAINT")) {
      throw new StoreConflict();
    }
    throw error;
  }
}

interface ReportWrite {
  key: SetKey;
  kind: "set" | "pull";
  branch: string | null;
  run_url: string;
  // The run of a failed report. null for a round, which keeps the run of the
  // newest failed report.
  failed_run: RunReference | null;
  status: ReportStatus;
  last_error: string | null;
  latest_round_number: number;
  last_round_at: string | null;
  now: string;
}

// The first statement of the batch of a report. It creates the set, or it
// writes the set that `snapshot` shows. When another report wrote the set
// after the snapshot, `report_revision` differs: the statement then gives it
// NULL, the NOT NULL constraint refuses the statement, and D1 rolls the whole
// batch back. When the snapshot shows no set and another report created it,
// the primary key refuses the INSERT, with the same result.
function writeSetOfReport(db: D1Database, snapshot: SetRow | null, write: ReportWrite): D1PreparedStatement {
  if (snapshot === null) {
    return db
      .prepare(
        `INSERT INTO sets (key, kind, branch, latest_round_number, status, last_error, last_run_url, failed_run_id,
           failed_run_attempt, report_revision, created_at, updated_at, last_report_at, last_round_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?10, ?10, ?11)`,
      )
      .bind(
        write.key,
        write.kind,
        write.branch,
        write.latest_round_number,
        write.status,
        write.last_error,
        write.run_url,
        write.failed_run?.id ?? null,
        write.failed_run?.attempt ?? null,
        write.now,
        write.last_round_at,
      );
  }
  return db
    .prepare(
      `UPDATE sets SET
         report_revision = CASE WHEN report_revision = ?2 THEN ?2 + 1 ELSE NULL END,
         latest_round_number = ?3, status = ?4, last_error = ?5, last_run_url = ?6,
         failed_run_id = COALESCE(?7, failed_run_id), failed_run_attempt = COALESCE(?8, failed_run_attempt),
         updated_at = ?9, last_report_at = ?9, last_round_at = ?10
       WHERE key = ?1`,
    )
    .bind(
      write.key,
      snapshot.report_revision,
      write.latest_round_number,
      write.status,
      write.last_error,
      write.run_url,
      write.failed_run?.id ?? null,
      write.failed_run?.attempt ?? null,
      write.now,
      write.last_round_at,
    );
}

const PULL_IS_IN_SET = `EXISTS (
  SELECT 1 FROM set_pull_requests p
  WHERE p.set_key = findings.set_key AND p.repository = findings.repository
    AND p.number = findings.pr_number AND p.in_set = 1
)`;

// Moves the findings of the set from `from` to `to` where the condition on
// their pull request is true, and records one event for each of them. The
// event is written first, because it selects the findings by their state.
function moveFindingsWithPullRequest(
  db: D1Database,
  move: { key: SetKey; from: FindingState; to: FindingState; event: EventType; condition: string },
  roundNumber: number,
  now: string,
): D1PreparedStatement[] {
  const selection = `set_key = ?1 AND state = '${move.from}' AND ${move.condition}`;
  return [
    db
      .prepare(
        `INSERT INTO finding_events (finding_id, set_key, event_type, round_number, created_at)
         SELECT id, set_key, '${move.event}', ?2, ?3 FROM findings WHERE ${selection}`,
      )
      .bind(move.key, roundNumber, now),
    db.prepare(`UPDATE findings SET state = '${move.to}' WHERE ${selection}`).bind(move.key),
  ];
}

function writeMembership(db: D1Database, report: RoundReport, roundNumber: number, now: string): D1PreparedStatement[] {
  const leave = db.prepare("UPDATE set_pull_requests SET in_set = 0 WHERE set_key = ?1").bind(report.key);
  const join = report.pulls.map((pull) =>
    db
      .prepare(
        `INSERT INTO set_pull_requests (set_key, repository, number, in_set, head_sha, base_branch, draft, reviewed,
           status_state, status_description, github_state)
         VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, ?8, ?9, 'open')
         ON CONFLICT (set_key, repository, number) DO UPDATE SET
           in_set = 1, head_sha = excluded.head_sha, base_branch = excluded.base_branch, draft = excluded.draft,
           reviewed = excluded.reviewed, status_state = excluded.status_state,
           status_description = excluded.status_description`,
      )
      .bind(
        report.key,
        pull.repository,
        pull.number,
        pull.head,
        pull.base_branch,
        flag(pull.draft),
        flag(pull.reviewed),
        pull.status.state,
        pull.status.description,
      ),
  );
  return [
    leave,
    ...join,
    ...moveFindingsWithPullRequest(
      db,
      { key: report.key, from: "open", to: "out_of_set", event: "out_of_set", condition: `NOT ${PULL_IS_IN_SET}` },
      roundNumber,
      now,
    ),
    ...moveFindingsWithPullRequest(
      db,
      { key: report.key, from: "out_of_set", to: "open", event: "rejoined", condition: PULL_IS_IN_SET },
      roundNumber,
      now,
    ),
  ];
}

// A verdict `addressed` changes a finding that is `open` or `will_not_fix`.
// A verdict `open` records the round and keeps the state, so a `will_not_fix`
// mark that a user made while the review ran stays.
function writeVerdicts(db: D1Database, report: RoundReport, roundNumber: number, now: string): D1PreparedStatement[] {
  const idsWithVerdict = (verdict: "addressed" | "open"): string =>
    JSON.stringify(report.verdicts.filter((entry) => entry.verdict === verdict).map((entry) => entry.id));
  const addressed = "set_key = ?1 AND state IN ('open', 'will_not_fix') AND id IN (SELECT value FROM json_each(?2))";
  return [
    db
      .prepare(
        `INSERT INTO finding_events (finding_id, set_key, event_type, round_number, created_at)
         SELECT id, set_key, 'addressed', ?3, ?4 FROM findings WHERE ${addressed}`,
      )
      .bind(report.key, idsWithVerdict("addressed"), roundNumber, now),
    db
      .prepare(
        `UPDATE findings SET state = 'addressed', addressed_in_round = ?3, last_round = ?3 WHERE ${addressed}`,
      )
      .bind(report.key, idsWithVerdict("addressed"), roundNumber),
    db
      .prepare(
        `UPDATE findings SET last_round = ?3
         WHERE set_key = ?1 AND state != 'addressed' AND id IN (SELECT value FROM json_each(?2))`,
      )
      .bind(report.key, idsWithVerdict("open"), roundNumber),
  ];
}

function writeNewFindings(
  db: D1Database,
  report: RoundReport,
  newFindingId: () => string,
  roundNumber: number,
): D1PreparedStatement[] {
  const headOf = new Map(report.pulls.map((pull) => [pull.repository, pull.head]));
  return report.findings.map((finding) =>
    db
      .prepare(
        `INSERT INTO findings (id, set_key, repository, pr_number, first_round, last_round, path, start_line, end_line,
           original_commit, severity, category, title, body, suggestion_json, excerpt_json, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 'open')`,
      )
      .bind(
        newFindingId(),
        report.key,
        finding.repository,
        finding.number,
        roundNumber,
        finding.path,
        finding.start_line,
        finding.end_line,
        headOf.get(finding.repository),
        finding.severity,
        finding.category,
        finding.title,
        finding.body,
        finding.suggestion === null ? null : JSON.stringify(finding.suggestion),
        finding.excerpt === null ? null : JSON.stringify(finding.excerpt),
      ),
  );
}

function writeRound(db: D1Database, report: RoundReport, roundNumber: number, now: string): D1PreparedStatement {
  const heads: RoundHead[] = report.pulls.map(({ warnings: _warnings, ...head }) => head);
  const warnings: RoundWarning[] = report.pulls.flatMap((pull) =>
    pull.warnings.map((warning) => ({ ...warning, repository: pull.repository, number: pull.number })),
  );
  return db
    .prepare(
      `INSERT INTO rounds (set_key, round_number, run_id, run_attempt, run_url, kept_from_round, heads_json,
         warnings_json, model, created_at)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)`,
    )
    .bind(
      report.key,
      roundNumber,
      report.run.id,
      report.run.attempt,
      report.run.url,
      report.kept_from_round,
      JSON.stringify(heads),
      JSON.stringify(warnings),
      report.model,
      now,
    );
}

// Stores a round as the round after the newest round of `snapshot`, and gives
// its number. `newFindingId` gives the identifier of each new finding. Throws
// StoreConflict, with no change, when another report wrote the set after the
// snapshot, or when the set holds a round of the same run.
export async function storeRound(
  db: D1Database,
  input: { report: RoundReport; snapshot: SetRow | null; newFindingId: () => string; now: string },
): Promise<number> {
  const { report, snapshot, newFindingId, now } = input;
  const roundNumber = (snapshot?.latest_round_number ?? 0) + 1;
  await runBatch(db, [
    writeSetOfReport(db, snapshot, {
      key: report.key,
      kind: report.kind,
      branch: report.branch,
      run_url: report.run.url,
      failed_run: null,
      status: "completed",
      last_error: null,
      latest_round_number: roundNumber,
      last_round_at: now,
      now,
    }),
    writeRound(db, report, roundNumber, now),
    ...writeMembership(db, report, roundNumber, now),
    ...writeVerdicts(db, report, roundNumber, now),
    ...writeNewFindings(db, report, newFindingId, roundNumber),
  ]);
  return roundNumber;
}

// Stores a review that did not complete. It changes no round, no finding and
// no `in_set`. It records the run and the pull requests of the report, so
// that the service knows the report when it is sent again and can do its
// GitHub updates again. A pull request of the report that the set does not
// hold gets a row, so that the service can keep the identifier of its
// summary comment.
export async function storeFailedReport(
  db: D1Database,
  input: { report: FailedReport; snapshot: SetRow | null; now: string },
): Promise<void> {
  const { report, snapshot, now } = input;
  await runBatch(db, [
    writeSetOfReport(db, snapshot, {
      key: report.key,
      kind: report.kind,
      branch: report.branch,
      run_url: report.run.url,
      failed_run: report.run,
      status: "failed",
      last_error: report.error,
      latest_round_number: snapshot?.latest_round_number ?? 0,
      last_round_at: snapshot?.last_round_at ?? null,
      now,
    }),
    db.prepare("UPDATE set_pull_requests SET in_failed_report = 0 WHERE set_key = ?1").bind(report.key),
    ...report.pulls.map((pull) =>
      db
        .prepare(
          `INSERT INTO set_pull_requests (set_key, repository, number, in_set, in_failed_report, github_state)
           VALUES (?1, ?2, ?3, 0, 1, 'open')
           ON CONFLICT (set_key, repository, number) DO UPDATE SET in_failed_report = 1`,
        )
        .bind(report.key, pull.repository, pull.number),
    ),
  ]);
}

interface FindingChange {
  key: SetKey;
  findingId: string;
  actor: string;
  reason: string | null;
  now: string;
}

// Changes one finding that is in the state `from`, records the event, and
// moves the update time of the set. Each statement selects the finding by
// that state, and the update of the finding is the last one. `update` is the
// SET clause of that update, and `updateValues` are its parameters from ?3
// on. Gives false, with no change, when the finding is not in that state.
async function changeFindingState(
  db: D1Database,
  change: FindingChange,
  transition: { from: FindingState; event: EventType; update: string; updateValues: readonly (string | null)[] },
): Promise<boolean> {
  const selection = `id = ?1 AND set_key = ?2 AND state = '${transition.from}'`;
  const results = await runBatch(db, [
    db
      .prepare(`UPDATE sets SET updated_at = ?3 WHERE key = ?2 AND EXISTS (SELECT 1 FROM findings WHERE ${selection})`)
      .bind(change.findingId, change.key, change.now),
    db
      .prepare(
        `INSERT INTO finding_events (finding_id, set_key, event_type, actor, reason, created_at)
         SELECT id, set_key, '${transition.event}', ?3, ?4, ?5 FROM findings WHERE ${selection}`,
      )
      .bind(change.findingId, change.key, change.actor, change.reason, change.now),
    db
      .prepare(`UPDATE findings SET ${transition.update} WHERE ${selection}`)
      .bind(change.findingId, change.key, ...transition.updateValues),
  ]);
  return results.at(-1)?.meta.changes === 1;
}

export async function markFindingWillNotFix(db: D1Database, change: FindingChange): Promise<boolean> {
  return changeFindingState(db, change, {
    from: "open",
    event: "will_not_fix",
    update: "state = 'will_not_fix', marked_by = ?3, mark_reason = ?4, marked_at = ?5",
    updateValues: [change.actor, change.reason, change.now],
  });
}

// A reopened finding is `open` when its pull request is `in_set`, else it is
// `out_of_set`, as the other findings of a pull request that left the set.
export async function reopenFinding(db: D1Database, change: FindingChange): Promise<boolean> {
  return changeFindingState(db, change, {
    from: "will_not_fix",
    event: "reopened",
    update: `state = CASE WHEN ${PULL_IS_IN_SET} THEN 'open' ELSE 'out_of_set' END,
             marked_by = NULL, mark_reason = NULL, marked_at = NULL`,
    updateValues: [],
  });
}

export async function recordSuggestionsApplied(
  db: D1Database,
  input: { key: SetKey; findingIds: readonly string[]; actor: string; commitSha: string; now: string },
): Promise<void> {
  await runBatch(db, [
    db.prepare("UPDATE sets SET updated_at = ?2 WHERE key = ?1").bind(input.key, input.now),
    db
      .prepare(
        `INSERT INTO finding_events (finding_id, set_key, event_type, actor, commit_sha, created_at)
         SELECT id, set_key, 'suggestion_applied', ?3, ?4, ?5 FROM findings
         WHERE set_key = ?1 AND id IN (SELECT value FROM json_each(?2))`,
      )
      .bind(input.key, JSON.stringify(input.findingIds), input.actor, input.commitSha, input.now),
  ]);
}

// The sync of a round, an event of the App and the daily work each read the
// state of a pull request from GitHub and write it, and they run at the same
// time. Each one gives as `state_checked_at` the time before its read, and a
// write changes the state only when this condition holds: no write of a read
// that started later came first. So the stored state is the state of the
// newest read, and not the state of the last write. The parameter is the SQL
// parameter that holds the time of the write.
function isNotOlderRead(parameter: string): string {
  return `(state_checked_at IS NULL OR state_checked_at <= ${parameter})`;
}

export interface PullObservation {
  github_state: GitHubPullState;
  head_branch: string;
  head_is_fork: boolean;
  // The time before the read of the pull request from GitHub.
  checked_at: string;
}

// Records the branch of the pull request, and its state as `isNotOlderRead`
// allows.
export async function recordPullObservation(
  db: D1Database,
  pull: { set_key: SetKey; repository: string; number: number },
  observation: PullObservation,
): Promise<void> {
  await db
    .prepare(
      `UPDATE set_pull_requests SET
         github_state = CASE WHEN ${isNotOlderRead("?7")} THEN ?4 ELSE github_state END,
         state_checked_at = CASE WHEN ${isNotOlderRead("?7")} THEN ?7 ELSE state_checked_at END,
         head_branch = ?5, head_is_fork = ?6
       WHERE set_key = ?1 AND repository = ?2 AND number = ?3`,
    )
    .bind(
      pull.set_key,
      pull.repository,
      pull.number,
      observation.github_state,
      observation.head_branch,
      flag(observation.head_is_fork),
      observation.checked_at,
    )
    .run();
}

// The summary comment of a pull request that a row of another set holds, or
// null. A pull request gets another key when its base branch or the name of
// its branch changes, and it keeps its one comment.
export async function readSummaryCommentOfPull(
  db: D1Database,
  repository: string,
  number: number,
): Promise<number | null> {
  const row = await db
    .prepare(
      `SELECT MAX(summary_comment_id) AS comment_id FROM set_pull_requests
       WHERE repository = ?1 AND number = ?2 AND summary_comment_id IS NOT NULL`,
    )
    .bind(repository, number)
    .first<{ comment_id: number | null }>();
  return row?.comment_id ?? null;
}

// The key of the set of a pull request, or null when no set holds it. A set
// holds the pull request when its newest round holds it (`in_set`), or when
// its newest report is a failed report that names it. Of these sets, the set
// of the pull request is the one whose newest report arrived last: a pull
// request that joins a set stays `in_set` in the set that it was in before.
export async function readSetKeyOfPull(db: D1Database, repository: RepositoryName, number: number): Promise<SetKey | null> {
  const row = await db
    .prepare(
      `SELECT s.key FROM set_pull_requests p JOIN sets s ON s.key = p.set_key
       WHERE p.repository = ?1 AND p.number = ?2
         AND (p.in_set = 1 OR (s.status = 'failed' AND p.in_failed_report = 1))
       ORDER BY s.last_report_at DESC, s.key
       LIMIT 1`,
    )
    .bind(repository, number)
    .first<{ key: SetKey }>();
  return row?.key ?? null;
}

export async function recordSummaryComment(
  db: D1Database,
  pull: { set_key: SetKey; repository: string; number: number },
  commentId: number,
): Promise<void> {
  await db
    .prepare("UPDATE set_pull_requests SET summary_comment_id = ?4 WHERE set_key = ?1 AND repository = ?2 AND number = ?3")
    .bind(pull.set_key, pull.repository, pull.number, commentId)
    .run();
}

// Records the approval of the App that stands on the pull request, or null
// when no approval of the App stands.
export async function recordApproval(
  db: D1Database,
  pull: { set_key: SetKey; repository: string; number: number },
  approval: { sha: string; review_id: number } | null,
): Promise<void> {
  await db
    .prepare(
      `UPDATE set_pull_requests SET approved_sha = ?4, approved_review_id = ?5
       WHERE set_key = ?1 AND repository = ?2 AND number = ?3`,
    )
    .bind(pull.set_key, pull.repository, pull.number, approval?.sha ?? null, approval?.review_id ?? null)
    .run();
}

// Deletes each set whose last round is before `cutoff`, with its pull
// requests, rounds, findings and events. A set with no round counts from its
// last report. Gives the number of the deleted sets.
export async function deleteExpiredSets(db: D1Database, cutoff: string): Promise<number> {
  const result = await db
    .prepare("DELETE FROM sets WHERE COALESCE(last_round_at, updated_at) < ?1")
    .bind(cutoff)
    .run();
  return result.meta.changes;
}

// The pull requests that the service shows for a set: the pull requests of
// its newest round, or the pull requests of its reports while it has no
// round. The condition needs the aliases `p` and `s`.
const IS_SHOWN_PULL = "(p.in_set = 1 OR s.latest_round_number = 0)";

export interface PullToRefresh {
  set_key: SetKey;
  repository: RepositoryName;
  number: number;
}

// The pull requests that the service shows for a set (see IS_SHOWN_PULL) and
// holds as open, the least recently checked first. A pull request that was
// never checked comes first.
export async function listPullsToRefresh(db: D1Database, limit: number): Promise<PullToRefresh[]> {
  const { results } = await db
    .prepare(
      `SELECT p.set_key, p.repository, p.number FROM set_pull_requests p JOIN sets s ON s.key = p.set_key
       WHERE p.github_state = 'open' AND ${IS_SHOWN_PULL}
       ORDER BY p.state_checked_at IS NOT NULL, p.state_checked_at, p.set_key, p.repository, p.number
       LIMIT ?1`,
    )
    .bind(limit)
    .all<PullToRefresh>();
  return results;
}

export interface PullStateCheck {
  pull: PullToRefresh;
  // The state that GitHub gave. null when GitHub gave no answer: the stored
  // state stays.
  state: GitHubPullState | null;
}

// Records the checks of the states of pull requests in one batch, with the
// time before the reads, as `isNotOlderRead` allows.
export async function recordPullStateChecks(
  db: D1Database,
  checks: readonly PullStateCheck[],
  checkedAt: string,
): Promise<void> {
  if (checks.length === 0) {
    return;
  }
  await db.batch(
    checks.map((check) =>
      db
        .prepare(
          `UPDATE set_pull_requests SET github_state = COALESCE(?4, github_state), state_checked_at = ?5
           WHERE set_key = ?1 AND repository = ?2 AND number = ?3 AND ${isNotOlderRead("?5")}`,
        )
        .bind(check.pull.set_key, check.pull.repository, check.pull.number, check.state, checkedAt),
    ),
  );
}

// True when a set holds a row of the pull request.
export async function holdsPull(db: D1Database, repository: RepositoryName, number: number): Promise<boolean> {
  const row = await db
    .prepare("SELECT 1 AS held FROM set_pull_requests WHERE repository = ?1 AND number = ?2 LIMIT 1")
    .bind(repository, number)
    .first<{ held: number }>();
  return row !== null;
}

// Records the state that GitHub gave for the pull request, with the time
// before the read, in each set that holds a row of it, as `isNotOlderRead`
// allows. Gives the number of the sets whose row it changed.
export async function recordPullState(
  db: D1Database,
  pull: { repository: RepositoryName; number: number },
  state: GitHubPullState,
  checkedAt: string,
): Promise<number> {
  const result = await db
    .prepare(
      `UPDATE set_pull_requests SET github_state = ?3, state_checked_at = ?4
       WHERE repository = ?1 AND number = ?2 AND ${isNotOlderRead("?4")}`,
    )
    .bind(pull.repository, pull.number, state, checkedAt)
    .run();
  return result.meta.changes;
}

export const DASHBOARD_STATES = ["active", "open-findings", "no-open-findings", "failed", "inactive", "all"] as const;
export type DashboardState = (typeof DASHBOARD_STATES)[number];
export const DASHBOARD_PAGE_SIZE = 50;

export interface DashboardFilter {
  repository: RepositoryName | null;
  state: DashboardState;
  page: number;
}

export interface DashboardEntry {
  set: SetRow;
  pulls: PullRow[];
  open: SeverityCounts;
}

const IS_ACTIVE = `EXISTS (
  SELECT 1 FROM set_pull_requests p WHERE p.set_key = s.key AND p.github_state = 'open' AND ${IS_SHOWN_PULL}
)`;
const HAS_OPEN_FINDINGS = "EXISTS (SELECT 1 FROM findings f WHERE f.set_key = s.key AND f.state = 'open')";

const DASHBOARD_CONDITIONS: Record<DashboardState, string> = {
  active: IS_ACTIVE,
  "open-findings": `${IS_ACTIVE} AND ${HAS_OPEN_FINDINGS}`,
  "no-open-findings": `${IS_ACTIVE} AND NOT ${HAS_OPEN_FINDINGS}`,
  failed: `${IS_ACTIVE} AND s.status = 'failed'`,
  inactive: `NOT ${IS_ACTIVE}`,
  all: "1 = 1",
};

// One page of the sets of the dashboard, the most recently updated first.
export async function listDashboard(
  db: D1Database,
  filter: DashboardFilter,
): Promise<{ entries: DashboardEntry[]; hasNextPage: boolean }> {
  const { results } = await db
    .prepare(
      `SELECT s.* FROM sets s
       WHERE ${DASHBOARD_CONDITIONS[filter.state]}
         AND (?1 IS NULL OR EXISTS (
           SELECT 1 FROM set_pull_requests p WHERE p.set_key = s.key AND p.repository = ?1 AND ${IS_SHOWN_PULL}
         ))
       ORDER BY s.updated_at DESC, s.key
       LIMIT ?2 OFFSET ?3`,
    )
    .bind(filter.repository, DASHBOARD_PAGE_SIZE + 1, (filter.page - 1) * DASHBOARD_PAGE_SIZE)
    .all<SetRow>();
  const sets = results.slice(0, DASHBOARD_PAGE_SIZE);
  const keys = sets.map((set) => set.key);
  const [pulls, openCounts] = await Promise.all([readShownPullsOfSets(db, keys), readOpenCountsOfSets(db, keys)]);
  const entries = sets.map((set) => ({
    set,
    pulls: pulls.filter((pull) => pull.set_key === set.key),
    open: new OpenCounts(openCounts.get(set.key) ?? new Map()).bySeverity(),
  }));
  return { entries, hasNextPage: results.length > DASHBOARD_PAGE_SIZE };
}

async function readShownPullsOfSets(db: D1Database, keys: readonly SetKey[]): Promise<PullRow[]> {
  if (keys.length === 0) {
    return [];
  }
  const { results } = await db
    .prepare(
      `SELECT p.* FROM set_pull_requests p JOIN sets s ON s.key = p.set_key
       WHERE p.set_key IN (SELECT value FROM json_each(?1)) AND ${IS_SHOWN_PULL}
       ORDER BY p.repository, p.number`,
    )
    .bind(JSON.stringify(keys))
    .all<StoredPullRow>();
  return results.map(decodePullRow);
}

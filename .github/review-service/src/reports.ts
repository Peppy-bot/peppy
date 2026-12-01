// The bodies of the two report endpoints, parsed into typed reports.

import { utf8ByteLength } from "./codec";
import {
  CATEGORIES,
  MAX_STORED_FINDING_BYTES,
  MAX_STORED_WARNINGS_BYTES,
  REPOSITORY_NAMES,
  RUN_URL_PREFIX,
  SEVERITIES,
  isSetRepository,
  type RepositoryName,
} from "./constants";
import { keyOfBranch, keyOfPull, parseSetKey, type SetKey } from "./keys";
import {
  ParseError,
  anyText,
  boolean,
  integer,
  list,
  nullable,
  oneOf,
  pattern,
  refined,
  strictObject,
  text,
  type Parsed,
} from "./parse";

const MAX_PULLS = 12;
const MAX_FINDINGS = 500;
const MAX_VERDICTS = 10_000;
const MAX_WARNINGS_PER_PULL = 200;
const MAX_EXCERPT_LINES = 80;
const MAX_SUGGESTION_LINES = 100_000;

const commitSha = pattern(/^[0-9a-f]{40}$/, "a commit of 40 hexadecimal characters");
const repositoryName = oneOf(REPOSITORY_NAMES);
const pullNumber = integer({ min: 1 });
const branchName = pattern(/^[^\u0000-\u001f\u007f]{1,255}$/u, "a branch name of 1 to 255 characters");

// The URL of a run: the prefix, the number of the run, and path segments of
// letters, digits, "_" and "-" after it, as in `<run>/attempts/2`. A dot, a
// query or a fragment is refused, so the URL cannot name another page of
// GitHub.
const escapedRunUrlPrefix = RUN_URL_PREFIX.replace(/[.\\/]/g, "\\$&");
const runUrl = pattern(
  new RegExp(`^${escapedRunUrlPrefix}[0-9]{1,20}(?:/[0-9A-Za-z_-]{1,50}){0,4}$`),
  `a URL of a run: ${RUN_URL_PREFIX}<number>`,
);

const run = strictObject({
  id: integer({ min: 1 }),
  attempt: integer({ min: 1 }),
  url: runUrl,
});
export type RunReference = Parsed<typeof run>;

const warning = strictObject({
  place: text({ min: 0, max: 2000 }),
  kind: text({ min: 0, max: 2000 }),
  message: text({ min: 0, max: 2000 }),
});
export type Warning = Parsed<typeof warning>;

const pullStatus = strictObject({
  state: oneOf(["success", "failure"]),
  description: text({ min: 1, max: 140 }),
});
export type PullStatusState = Parsed<typeof pullStatus>["state"];

const reportedPull = strictObject({
  repository: repositoryName,
  number: pullNumber,
  head: commitSha,
  base_branch: branchName,
  draft: boolean,
  status: pullStatus,
  reviewed: boolean,
  warnings: list(warning, { min: 0, max: MAX_WARNINGS_PER_PULL }),
});
export type ReportedPull = Parsed<typeof reportedPull>;

const verdict = strictObject({
  id: text({ min: 1, max: 100 }),
  verdict: oneOf(["addressed", "open"]),
});

const relativePath = refined(text({ min: 1, max: 1024 }), (path, place) => {
  if (path.startsWith("/") || path.split("/").includes("..")) {
    throw new ParseError(`${place} must be a relative path with no ".." segment`);
  }
  return path;
});

const suggestionLine = refined(anyText, (line, place) => {
  if (line.includes("\n")) {
    throw new ParseError(`${place} must hold no line feed`);
  }
  return line;
});

const suggestion = strictObject({
  lines: list(suggestionLine, { min: 1, max: MAX_SUGGESTION_LINES }),
});
export type Suggestion = Parsed<typeof suggestion>;

const excerpt = strictObject({
  start_line: integer({ min: 1 }),
  lines: list(text({ min: 0, max: 1000 }), { min: 0, max: MAX_EXCERPT_LINES }),
});
export type Excerpt = Parsed<typeof excerpt>;

const reportedFinding = refined(
  strictObject({
    repository: repositoryName,
    number: pullNumber,
    path: relativePath,
    start_line: integer({ min: 0 }),
    end_line: integer({ min: 0 }),
    severity: oneOf(SEVERITIES),
    category: oneOf(CATEGORIES),
    title: text({ min: 1, max: 200 }),
    body: text({ min: 1, max: 20_000 }),
    suggestion: nullable(suggestion),
    excerpt: nullable(excerpt),
  }),
  (finding, place) => {
    const isWholeFile = finding.start_line === 0 && finding.end_line === 0;
    const isLineSpan = finding.start_line >= 1 && finding.start_line <= finding.end_line;
    if (!isWholeFile && !isLineSpan) {
      throw new ParseError(`${place} must have start_line and end_line both 0, or 1 <= start_line <= end_line`);
    }
    if (finding.suggestion !== null && isWholeFile) {
      throw new ParseError(`${place}.suggestion needs a finding with start_line >= 1`);
    }
    if (storedFindingBytes(finding) > MAX_STORED_FINDING_BYTES) {
      throw new ParseError(`${place} must be ${MAX_STORED_FINDING_BYTES} bytes at most in its stored form`);
    }
    return finding;
  },
);

function storedFindingBytes(finding: {
  path: string;
  title: string;
  body: string;
  suggestion: Suggestion | null;
  excerpt: Excerpt | null;
}): number {
  return (
    utf8ByteLength(finding.path) +
    utf8ByteLength(finding.title) +
    utf8ByteLength(finding.body) +
    utf8ByteLength(JSON.stringify(finding.suggestion)) +
    utf8ByteLength(JSON.stringify(finding.excerpt))
  );
}

const reportHead = {
  key: anyText,
  kind: oneOf(["set", "pull"]),
  branch: nullable(branchName),
  run,
};

const roundReportBody = strictObject({
  ...reportHead,
  model: text({ min: 1, max: 100 }),
  kept_from_round: nullable(integer({ min: 1 })),
  pulls: list(reportedPull, { min: 1, max: MAX_PULLS }),
  verdicts: list(verdict, { min: 0, max: MAX_VERDICTS }),
  findings: list(reportedFinding, { min: 0, max: MAX_FINDINGS }),
});

const failedReportBody = strictObject({
  ...reportHead,
  status: oneOf(["failed", "cancelled"]),
  error: text({ min: 1, max: 2000 }),
  pulls: list(strictObject({ repository: repositoryName, number: pullNumber }), { min: 1, max: MAX_PULLS }),
});

export type RoundReport = Omit<Parsed<typeof roundReportBody>, "key"> & { key: SetKey };
export type FailedReport = Omit<Parsed<typeof failedReportBody>, "key"> & { key: SetKey };
export type PullReference = { repository: RepositoryName; number: number };

// Checks that the key, the kind, the branch and the pull requests of a report
// agree, and gives the key as a canonical key.
async function parseMembership(report: {
  key: string;
  kind: "set" | "pull";
  branch: string | null;
  pulls: readonly PullReference[];
}): Promise<SetKey> {
  const repositories = report.pulls.map((pull) => pull.repository);
  if (new Set(repositories).size !== repositories.length) {
    throw new ParseError("body.pulls must have one pull request per repository at most");
  }
  if (report.kind === "pull") {
    const [pull] = report.pulls;
    if (report.branch !== null || pull === undefined || report.pulls.length !== 1) {
      throw new ParseError('body with the kind "pull" must have the branch null and exactly one pull request');
    }
    return parseCanonicalKey(report.key, keyOfPull(pull.repository, pull.number));
  }
  if (report.branch === null) {
    throw new ParseError('body with the kind "set" must have a branch');
  }
  const outsider = repositories.find((repository) => !isSetRepository(repository));
  if (outsider !== undefined) {
    throw new ParseError(`body.pulls of the kind "set" must not hold the repository ${outsider}`);
  }
  return parseCanonicalKey(report.key, await keyOfBranch(report.branch));
}

function parseCanonicalKey(key: string, expected: SetKey): SetKey {
  if (parseSetKey(key) !== expected) {
    throw new ParseError("body.key must be the canonical key of the branch or of the pull request");
  }
  return expected;
}

export async function parseRoundReport(value: unknown): Promise<RoundReport> {
  const body = roundReportBody(value, "body");
  const key = await parseMembership(body);
  const isKeptRound = body.kept_from_round !== null;
  if (isKeptRound && (body.verdicts.length > 0 || body.findings.length > 0)) {
    throw new ParseError("body of a kept round must have empty verdicts and findings");
  }
  const verdictIds = body.verdicts.map((entry) => entry.id);
  if (new Set(verdictIds).size !== verdictIds.length) {
    throw new ParseError("body.verdicts must name each finding one time at most");
  }
  const strayFinding = body.findings.findIndex(
    (finding) =>
      !body.pulls.some((pull) => pull.repository === finding.repository && pull.number === finding.number),
  );
  if (strayFinding !== -1) {
    throw new ParseError(`body.findings[${strayFinding}] must name a pull request of body.pulls`);
  }
  const warnings = body.pulls.map((pull) => pull.warnings);
  if (utf8ByteLength(JSON.stringify(warnings)) > MAX_STORED_WARNINGS_BYTES) {
    throw new ParseError(`body.pulls must hold ${MAX_STORED_WARNINGS_BYTES} bytes of warnings at most`);
  }
  return { ...body, key };
}

export async function parseFailedReport(value: unknown): Promise<FailedReport> {
  const body = failedReportBody(value, "body");
  const key = await parseMembership(body);
  return { ...body, key };
}

// The CI endpoints: the context of a set for the review job, and the two
// reports of the report job. Each one takes a bearer token.
//
// The service takes the reports of a set in the order in which they arrive.
// A report of the run of a round that the set holds is that round sent
// again, and a failed report of the run of the newest failed report is that
// report sent again: the first answer was lost. The service then stores
// nothing, does the GitHub updates of the newest report again, and answers
// 200. A failed report of the run of a round thus changes nothing: the run
// already gave its round.

import { MAX_REPORT_BYTES, roundUrl, setUrl } from "./constants";
import { newFindingId, secretsAreEqual } from "./crypto";
import type { Context } from "./env";
import { jsonResponse, mediaTypeOf, readBodyText } from "./http";
import { parseSetKey, type SetKey } from "./keys";
import { ParseError } from "./parse";
import { parseFailedReport, parseRoundReport, type FailedReport, type RoundReport, type RunReference } from "./reports";
import {
  StoreConflict,
  readFindings,
  readOpenCounts,
  readPulls,
  readRoundNumberOfRun,
  readSet,
  storeFailedReport,
  storeRound,
  type SetRow,
} from "./store";
import { syncGitHub } from "./sync";

// A report reads the set, decides, and writes in one batch. When another
// report writes the set between the read and the batch, the batch changes
// nothing and the report starts again, this number of times at most.
const STORE_ATTEMPTS = 3;

const CONTEXT_ROUTE = /^\/api\/sets\/([^/]+)\/context$/;

function errorResponse(status: number, error: string): Response {
  return jsonResponse(status, { error });
}

async function hasToken(request: Request, expectedToken: string): Promise<boolean> {
  const givenToken = /^Bearer (.+)$/.exec(request.headers.get("Authorization") ?? "")?.[1];
  return givenToken !== undefined && (await secretsAreEqual(givenToken, expectedToken));
}

function unauthorized(): Response {
  return new Response(null, { status: 401, headers: { "WWW-Authenticate": "Bearer" } });
}

type JsonBody = { outcome: "parsed"; value: unknown } | { outcome: "refused"; response: Response };

async function readJsonBody(request: Request): Promise<JsonBody> {
  const refused = (response: Response): JsonBody => ({ outcome: "refused", response });
  if (mediaTypeOf(request) !== "application/json") {
    return refused(errorResponse(415, "the body must be application/json"));
  }
  const body = await readBodyText(request, MAX_REPORT_BYTES);
  if (body.outcome === "too_large") {
    return refused(errorResponse(413, `the body must be ${MAX_REPORT_BYTES} bytes at most`));
  }
  if (body.outcome === "not_utf8") {
    return refused(errorResponse(400, "the body is not UTF-8"));
  }
  try {
    return { outcome: "parsed", value: JSON.parse(body.text) as unknown };
  } catch {
    return refused(errorResponse(400, "the body is not JSON"));
  }
}

// Reads and parses the body of a report. A body that is not a report gives
// the response that tells the fault.
async function readReport<T>(request: Request, parse: (value: unknown) => Promise<T>): Promise<T | Response> {
  const body = await readJsonBody(request);
  if (body.outcome === "refused") {
    return body.response;
  }
  try {
    return await parse(body.value);
  } catch (error) {
    if (error instanceof ParseError) {
      return errorResponse(400, error.message);
    }
    throw error;
  }
}

// Reads the set, and then the number of the round that the run gave the set.
// The order is necessary: when another report stores a round of the run
// after the read of the set, the set changes, and the batch of this report
// changes nothing and starts again.
async function readSetAndRoundOfRun(
  context: Context,
  key: SetKey,
  run: RunReference,
): Promise<{ set: SetRow | null; roundOfRun: number | null }> {
  const set = await readSet(context.db, key);
  const roundOfRun = await readRoundNumberOfRun(context.db, key, run);
  return { set, roundOfRun };
}

// True when the run is the run of the newest failed report of the set.
function isRunOfNewestFailedReport(set: SetRow | null, run: RunReference): boolean {
  return set !== null && set.failed_run_id === run.id && set.failed_run_attempt === run.attempt;
}

function contendedResponse(): Response {
  return errorResponse(503, "other reports changed the set at the same time; send the report again");
}

async function contextOf(context: Context, key: SetKey): Promise<Response> {
  const [set, pulls, findings] = await Promise.all([
    readSet(context.db, key),
    readPulls(context.db, key),
    readFindings(context.db, key),
  ]);
  return jsonResponse(200, {
    key,
    round: set?.latest_round_number ?? 0,
    status: set?.status ?? null,
    pulls: pulls
      .filter((pull) => pull.in_set)
      .map((pull) => ({
        repository: pull.repository,
        number: pull.number,
        head: pull.head_sha,
        base_branch: pull.base_branch,
        status: pull.status_state,
        reviewed: pull.reviewed,
      })),
    findings: findings
      .filter((finding) => finding.state !== "addressed")
      .map((finding) => ({
        id: finding.id,
        state: finding.state,
        repository: finding.repository,
        number: finding.pr_number,
        path: finding.path,
        start_line: finding.start_line,
        end_line: finding.end_line,
        severity: finding.severity,
        category: finding.category,
        title: finding.title,
        body: finding.body,
        original_commit: finding.original_commit,
        mark_reason: finding.mark_reason,
      })),
  });
}

// Does the GitHub updates of the newest report of the set and gives the
// answer of a round report.
async function answerRound(context: Context, key: SetKey, roundNumber: number, status: 200 | 201): Promise<Response> {
  const githubErrors = await syncGitHub(context, key, "report");
  const openCounts = await readOpenCounts(context.db, key);
  return jsonResponse(status, {
    key,
    round: roundNumber,
    url: roundUrl(key, roundNumber),
    open: openCounts.total(),
    github_errors: githubErrors,
  });
}

// Does the GitHub updates of the newest report of the set and gives the
// answer of a failed report. `roundNumber` is the newest round of the set.
async function answerFailedReport(
  context: Context,
  key: SetKey,
  roundNumber: number,
  status: 200 | 201,
): Promise<Response> {
  const githubErrors = await syncGitHub(context, key, "report");
  return jsonResponse(status, { key, round: roundNumber, url: setUrl(key), github_errors: githubErrors });
}

async function receiveRound(context: Context, report: RoundReport): Promise<Response> {
  const { now, randomBytes } = context.dependencies;
  for (let attempt = 0; attempt < STORE_ATTEMPTS; attempt += 1) {
    const { set, roundOfRun } = await readSetAndRoundOfRun(context, report.key, report.run);
    if (roundOfRun !== null) {
      return answerRound(context, report.key, roundOfRun, 200);
    }
    if (report.kept_from_round !== null && report.kept_from_round !== (set?.latest_round_number ?? 0)) {
      return errorResponse(409, "the kept round is not the newest round of the set");
    }
    let roundNumber: number;
    try {
      roundNumber = await storeRound(context.db, {
        report,
        snapshot: set,
        newFindingId: () => newFindingId(randomBytes),
        now: now().toISOString(),
      });
    } catch (error) {
      if (error instanceof StoreConflict) {
        continue;
      }
      throw error;
    }
    return answerRound(context, report.key, roundNumber, 201);
  }
  return contendedResponse();
}

async function receiveFailedReport(context: Context, report: FailedReport): Promise<Response> {
  for (let attempt = 0; attempt < STORE_ATTEMPTS; attempt += 1) {
    const { set, roundOfRun } = await readSetAndRoundOfRun(context, report.key, report.run);
    if (roundOfRun !== null) {
      return answerRound(context, report.key, roundOfRun, 200);
    }
    const newestRound = set?.latest_round_number ?? 0;
    if (isRunOfNewestFailedReport(set, report.run)) {
      return answerFailedReport(context, report.key, newestRound, 200);
    }
    try {
      await storeFailedReport(context.db, { report, snapshot: set, now: context.dependencies.now().toISOString() });
    } catch (error) {
      if (error instanceof StoreConflict) {
        continue;
      }
      throw error;
    }
    return answerFailedReport(context, report.key, newestRound, 201);
  }
  return contendedResponse();
}

export async function handleApi(context: Context, request: Request, url: URL): Promise<Response> {
  const contextKey = CONTEXT_ROUTE.exec(url.pathname)?.[1];
  if (contextKey !== undefined && request.method === "GET") {
    if (!(await hasToken(request, context.config.readToken))) {
      return unauthorized();
    }
    const key = parseSetKey(contextKey);
    return key === null ? errorResponse(400, "the key is not a canonical key") : contextOf(context, key);
  }
  const isRoundReport = url.pathname === "/api/rounds";
  const isFailedReport = url.pathname === "/api/rounds/failed";
  if ((!isRoundReport && !isFailedReport) || request.method !== "POST") {
    return errorResponse(404, "the service has no such endpoint");
  }
  if (!(await hasToken(request, context.config.writeToken))) {
    return unauthorized();
  }
  if (isRoundReport) {
    const report = await readReport(request, parseRoundReport);
    return report instanceof Response ? report : receiveRound(context, report);
  }
  const report = await readReport(request, parseFailedReport);
  return report instanceof Response ? report : receiveFailedReport(context, report);
}

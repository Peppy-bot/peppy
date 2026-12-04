// The read-only API of the users, at /api/v1/. Each request has the header
// `Authorization: Bearer <token>`, with an API token that the user made on
// the page /tokens. The API changes nothing: a "Will not fix" mark can make
// the App approve a pull request, so it stays an action of a person on the
// set page.
//
// The service refuses a token that is not valid, revoked or expired with
// HTTP 401, and the token of a user who is no longer a member of an allowed
// team with HTTP 403. It reads the teams from GitHub on each request, so a
// person whom an owner removes from the teams loses the access at once.
//
// An answer is JSON, or the Markdown of src/markdown.ts when the request has
// `Accept: text/markdown`. The query `findings=open` selects the open
// findings, and `findings=all`, which is the default, selects each finding.

import { isMemberOfAllowedTeam } from "./auth";
import { findingUrl, isRepositoryName, setUrl } from "./constants";
import type { Context } from "./env";
import { GitHubError } from "./github";
import { bearerTokenOf, errorResponse, jsonResponse, markdownResponse, unauthorized } from "./http";
import { parseSetKey, type SetKey } from "./keys";
import { setMarkdown } from "./markdown";
import {
  FINDING_SELECTIONS,
  readSetKeyOfPull,
  readSetView,
  selectFindings,
  type Finding,
  type FindingSelection,
  type PullRow,
  type SetView,
} from "./store";
import { parseApiToken, readActiveTokenOwner, recordApiTokenUse, type TokenOwner } from "./tokens";

export const READ_API_PREFIX = "/api/v1/";

const PULL_ROUTE = /^\/api\/v1\/pulls\/([^/]+)\/([1-9][0-9]{0,8})$/;
const SET_ROUTE = /^\/api\/v1\/sets\/([^/]+)$/;
const MARKDOWN_MEDIA_TYPE = "text/markdown";

type Route = { kind: "pull"; repository: string; number: number } | { kind: "set"; key: string };

function parseRoute(pathname: string): Route | null {
  const pull = PULL_ROUTE.exec(pathname);
  if (pull?.[1] !== undefined && pull[2] !== undefined) {
    return { kind: "pull", repository: pull[1], number: Number(pull[2]) };
  }
  const set = SET_ROUTE.exec(pathname)?.[1];
  return set === undefined ? null : { kind: "set", key: set };
}

interface ReadOptions {
  format: "json" | "markdown";
  findings: FindingSelection;
}

// The options of the request, or the text of the fault.
function parseReadOptions(request: Request, url: URL): ReadOptions | string {
  const findings = url.searchParams.get("findings") ?? "all";
  const selection = FINDING_SELECTIONS.find((candidate) => candidate === findings);
  if (selection === undefined) {
    return `the query findings must be ${FINDING_SELECTIONS.join(" or ")}`;
  }
  const accepted = (request.headers.get("Accept") ?? "").split(",").map((part) => part.split(";")[0]?.trim().toLowerCase());
  return { format: accepted.includes(MARKDOWN_MEDIA_TYPE) ? "markdown" : "json", findings: selection };
}

function forbidden(): Response {
  return errorResponse(403, "the owner of the token is not a member of the teams that can read the reviews");
}

// The owner of the token of the request, or the response that refuses it. The
// service records the use of the token when it accepts it.
async function authenticate(context: Context, request: Request): Promise<TokenOwner | Response> {
  const token = parseApiToken(bearerTokenOf(request));
  if (token === null) {
    return unauthorized();
  }
  const now = context.dependencies.now();
  const owner = await readActiveTokenOwner(context.db, token, now);
  if (owner === null) {
    return unauthorized();
  }
  try {
    if (!(await isMemberOfAllowedTeam(context, owner.user_id))) {
      return forbidden();
    }
  } catch (error) {
    if (error instanceof GitHubError) {
      return errorResponse(502, "GitHub did not answer the check of the teams of the owner of the token");
    }
    throw error;
  }
  await recordApiTokenUse(context.db, owner.token_id, now);
  return owner;
}

function pullPayload(pull: PullRow): Record<string, unknown> {
  return {
    repository: pull.repository,
    number: pull.number,
    in_set: pull.in_set,
    head_sha: pull.head_sha,
    base_branch: pull.base_branch,
    reviewed: pull.reviewed,
    status_state: pull.status_state,
    status_description: pull.status_description,
    github_state: pull.github_state,
    approved_sha: pull.approved_sha,
  };
}

function findingPayload(finding: Finding): Record<string, unknown> {
  return {
    id: finding.id,
    url: findingUrl(finding.set_key, finding.id),
    state: finding.state,
    repository: finding.repository,
    pr_number: finding.pr_number,
    path: finding.path,
    start_line: finding.start_line,
    end_line: finding.end_line,
    original_commit: finding.original_commit,
    severity: finding.severity,
    category: finding.category,
    title: finding.title,
    body: finding.body,
    suggestion: finding.suggestion,
    excerpt: finding.excerpt,
    first_round: finding.first_round,
    last_round: finding.last_round,
    marked_by: finding.marked_by,
    mark_reason: finding.mark_reason,
  };
}

function setPayload(view: SetView, selection: FindingSelection): Record<string, unknown> {
  const { set } = view;
  return {
    key: set.key,
    kind: set.kind,
    branch: set.branch,
    url: setUrl(set.key),
    round: set.latest_round_number,
    status: set.status,
    last_error: set.last_error,
    last_run_url: set.last_run_url,
    open_findings: selectFindings(view.findings, "open").length,
    pulls: view.pulls.map(pullPayload),
    warnings: view.newestRound?.warnings ?? [],
    findings: selectFindings(view.findings, selection).map(findingPayload),
  };
}

// The key of the set that the route names, or the response that refuses it.
async function setKeyOfRoute(context: Context, route: Route): Promise<SetKey | Response> {
  if (route.kind === "set") {
    return parseSetKey(route.key) ?? errorResponse(400, "the key is not a canonical key");
  }
  if (!isRepositoryName(route.repository)) {
    return errorResponse(404, "the service reviews no repository of this name");
  }
  const key = await readSetKeyOfPull(context.db, route.repository, route.number);
  return key ?? errorResponse(404, "the service holds no review of this pull request");
}

export async function handleReadApi(context: Context, request: Request, url: URL): Promise<Response> {
  const route = parseRoute(url.pathname);
  if (route === null) {
    return errorResponse(404, "the service has no such endpoint");
  }
  if (request.method !== "GET") {
    const refusal = errorResponse(405, "the read-only API takes GET requests only");
    refusal.headers.set("Allow", "GET");
    return refusal;
  }
  const owner = await authenticate(context, request);
  if (owner instanceof Response) {
    return owner;
  }
  const options = parseReadOptions(request, url);
  if (typeof options === "string") {
    return errorResponse(400, options);
  }
  const key = await setKeyOfRoute(context, route);
  if (key instanceof Response) {
    return key;
  }
  const view = await readSetView(context.db, key);
  if (view === null) {
    return errorResponse(404, "the service holds no such set");
  }
  return options.format === "markdown"
    ? markdownResponse(200, setMarkdown(view, options.findings))
    : jsonResponse(200, setPayload(view, options.findings));
}

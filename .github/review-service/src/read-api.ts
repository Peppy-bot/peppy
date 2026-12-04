// The read-only API of the users, at /api/v1/. Each request has the header
// `Authorization: Bearer <token>`, with a GitHub token that acts for the
// user: `scripts/ocr.py` sends the token of `gh auth token`. On each request,
// the service reads the user and the teams of the user from GitHub with that
// token, as the sign-in of the site does, so a person whom an owner removes
// from the teams loses the access at once. The service sends the token to
// GitHub alone, and never stores it or writes it to a log. The API changes
// nothing: a "Will not fix" mark can make the App approve a pull request, so
// it stays an action of a person on the set page.
//
// The service refuses with HTTP 401 a request with no GitHub token of a user,
// and a token that GitHub does not accept. It refuses with HTTP 403 the token
// of a user who is not a member of an allowed team, and a token that cannot
// read the teams of its user.
//
// An answer is JSON, or the Markdown of src/markdown.ts when the request has
// `Accept: text/markdown`. The query `findings=open` selects the open
// findings, and `findings=all`, which is the default, selects each finding.

import { allowedTeams } from "./auth";
import { TEAM_SLUGS, findingUrl, isRepositoryName, setUrl } from "./constants";
import type { Context } from "./env";
import { GitHubClient, GitHubError, type GitHubUser } from "./github";
import { bearerTokenOf, errorResponse, jsonResponse, markdownResponse } from "./http";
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

export const READ_API_PREFIX = "/api/v1/";

const PULL_ROUTE = /^\/api\/v1\/pulls\/([^/]+)\/([1-9][0-9]{0,8})$/;
const SET_ROUTE = /^\/api\/v1\/sets\/([^/]+)$/;
const MARKDOWN_MEDIA_TYPE = "text/markdown";

// The GitHub tokens that act for a user: a classic personal access token, a
// fine-grained one, an OAuth token (the login of `gh`) and a user token of a
// GitHub App. GitHub makes a token 255 characters long at most. The service
// sends no other text to GitHub, so a secret of another kind never leaves it.
const USER_TOKEN_PATTERN = /^(?:ghp_|github_pat_|gho_|ghu_)[A-Za-z0-9_]+$/;
const MAX_TOKEN_CHARACTERS = 255;

type UserToken = string & { readonly __brand: "UserToken" };

function parseUserToken(text: string | null): UserToken | null {
  if (text === null || text.length > MAX_TOKEN_CHARACTERS || !USER_TOKEN_PATTERN.test(text)) {
    return null;
  }
  return text as UserToken;
}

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

const TOKEN_NOT_ACCEPTED = "GitHub does not accept the token as the token of a user";

function refusedToken(reason: string): Response {
  const response = errorResponse(401, reason);
  response.headers.set("WWW-Authenticate", "Bearer");
  return response;
}

// What GitHub gives, or the response of the API when GitHub refuses the token
// (HTTP 401 or 403) or does not answer.
async function readFromGitHub<T>(
  read: () => Promise<T>,
  refusal: (status: 401 | 403) => Response,
  subject: string,
): Promise<T | Response> {
  try {
    return await read();
  } catch (error) {
    if (!(error instanceof GitHubError)) {
      throw error;
    }
    if (error.status === 401 || error.status === 403) {
      return refusal(error.status);
    }
    return errorResponse(502, `GitHub did not give ${subject}`);
  }
}

// The user of the token of the request, or the response that refuses it.
async function authenticate(context: Context, request: Request): Promise<GitHubUser | Response> {
  const token = parseUserToken(bearerTokenOf(request));
  if (token === null) {
    return refusedToken("the request needs the header Authorization: Bearer <a GitHub token of a user>");
  }
  const github = new GitHubClient(context.dependencies.fetch, token);
  const user = await readFromGitHub(
    () => github.getAuthenticatedUser(),
    () => refusedToken(TOKEN_NOT_ACCEPTED),
    "the user of the token",
  );
  if (user instanceof Response) {
    return user;
  }
  const teams = await readFromGitHub(
    () => github.listTeamsOfAuthenticatedUser(),
    (status) =>
      status === 401
        ? refusedToken(TOKEN_NOT_ACCEPTED)
        : errorResponse(403, "the token cannot read the teams of its user: a classic token needs the scope read:org"),
    "the teams of the user of the token",
  );
  if (teams instanceof Response) {
    return teams;
  }
  if (allowedTeams(teams).length === 0) {
    return errorResponse(403, `the user of the token is not a member of ${TEAM_SLUGS.join(" or ")}`);
  }
  return user;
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
  const user = await authenticate(context, request);
  if (user instanceof Response) {
    return user;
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

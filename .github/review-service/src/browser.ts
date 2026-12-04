// The routes of the site for a browser. Each route but the two routes of the
// sign-in needs a session, and a browser with no session goes to the sign-in.
// Each route that changes something also needs the `Origin` of the site and
// write access of the user to the repository that it changes, the user who
// opened the pull request of a finding too for a "Will not fix" mark: the
// page of the set keeps the user and the reason of each mark.

import {
  clearedSessionCookie,
  finishLogin,
  loginUrl,
  readSession,
  startLogin,
  type Session,
} from "./auth";
import {
  MAX_API_TOKENS_PER_USER,
  MAX_FORM_BYTES,
  ORIGIN,
  TOKENS_PATH,
  findingAnchor,
  isRepositoryName,
  type RepositoryName,
} from "./constants";
import { FINDING_ID_PATTERN } from "./crypto";
import type { Context } from "./env";
import { parseApplyForm, parseMarkForm, parseReopenForm, parseTokenForm } from "./forms";
import { GitHubError, installationClient, type GitHubClient, type TokenScope } from "./github";
import { htmlResponse, mediaTypeOf, readBodyText, seeOther } from "./http";
import { parseSetKey, type SetKey } from "./keys";
import { renderDashboard } from "./pages/dashboard";
import { commitLink, pullLabel } from "./pages/format";
import { html, type HtmlValue } from "./pages/html";
import { SCRIPT_PATH, STYLESHEET_PATH, renderMessagePage, renderPage, renderPublicPage } from "./pages/layout";
import { renderRoundPage } from "./pages/round";
import { SCRIPT } from "./pages/script";
import { renderSetPage } from "./pages/set";
import { STYLESHEET } from "./pages/stylesheet";
import { renderNewTokenPage, renderTokensPage } from "./pages/tokens";
import { ParseError } from "./parse";
import {
  DASHBOARD_STATES,
  listDashboard,
  markFindingWillNotFix,
  readEvents,
  readFinding,
  readFindings,
  readPulls,
  readRound,
  readRoundList,
  readSet,
  reopenFinding,
  type DashboardFilter,
  type Finding,
} from "./store";
import { REFUSAL_TEXTS, applySuggestions, type ApplyOutcome, type Refusal } from "./suggestions";
import { syncGitHub } from "./sync";
import { apiTokenExpiry, listApiTokens, newApiToken, revokeApiToken, storeApiToken } from "./tokens";

const SET_PAGE = /^\/sets\/([^/]+)\/$/;
const ROUND_PAGE = /^\/sets\/([^/]+)\/rounds\/([1-9][0-9]{0,8})\/$/;
const PAGE_WITHOUT_SLASH = /^\/sets\/[^/]+(?:\/rounds\/[0-9]+)?$/;
const FINDING_ACTION = /^\/sets\/([^/]+)\/findings\/([^/]+)\/(mark|reopen)$/;
const APPLY_ACTION = /^\/sets\/([^/]+)\/pulls\/([^/]+)\/([1-9][0-9]{0,8})\/apply-suggestions$/;
const SET_PATH_PREFIX = /^\/sets\/[^/]+\//;
const TOKEN_REVOKE_ACTION = /^\/tokens\/([1-9][0-9]{0,14})\/revoke$/;
const MAX_DASHBOARD_PAGE = 10_000;
const STATIC_CACHE = "private, max-age=300";

function messageResponse(session: Session, status: number, title: string, content: HtmlValue): Response {
  return htmlResponse(status, renderMessagePage({ title, login: session.login, content }));
}

function notFound(session: Session): Response {
  return messageResponse(session, 404, "Page not found", html`<p>The service holds no such page.</p>`);
}

function backToSet(key: SetKey): HtmlValue {
  return html`<p><a href="/sets/${key}/">Go back to the set</a></p>`;
}

// The page that shows the result of an action: the set of the action, or
// the page of the tokens.
function pageOfAction(url: URL): string {
  if (url.pathname === TOKENS_PATH || TOKEN_REVOKE_ACTION.test(url.pathname)) {
    return TOKENS_PATH;
  }
  return SET_PATH_PREFIX.exec(url.pathname)?.[0] ?? "/";
}

// A browser with no session goes to the sign-in, and comes back to the page
// that it asked for, or to the page of the action that it sent.
function redirectToLogin(request: Request, url: URL): Response {
  const returnTo = request.method === "GET" ? `${url.pathname}${url.search}` : pageOfAction(url);
  return new Response(null, {
    status: request.method === "GET" ? 302 : 303,
    headers: { Location: loginUrl(returnTo) },
  });
}

async function completeLogin(context: Context, request: Request, url: URL): Promise<Response> {
  const result = await finishLogin(context, request, url);
  if (result.outcome === "signed_in") {
    return result.response;
  }
  const page = renderPublicPage({
    title: "Sign-in refused",
    content: html`<p>${result.reason}</p><p><a href="/auth/login">Sign in with GitHub</a></p>`,
  });
  return htmlResponse(result.status, page, { "Set-Cookie": result.clearLoginCookie });
}

function logout(): Response {
  const page = renderPublicPage({
    title: "Signed out",
    content: html`<p>You are signed out.</p><p><a href="/auth/login">Sign in with GitHub</a></p>`,
  });
  return htmlResponse(200, page, { "Set-Cookie": clearedSessionCookie() });
}

function parseDashboardFilter(url: URL): DashboardFilter {
  const repository = url.searchParams.get("repository") ?? "";
  const state = url.searchParams.get("state");
  const page = Number(url.searchParams.get("page") ?? "1");
  return {
    repository: isRepositoryName(repository) ? repository : null,
    state: DASHBOARD_STATES.find((candidate) => candidate === state) ?? "active",
    page: Number.isSafeInteger(page) && page >= 1 && page <= MAX_DASHBOARD_PAGE ? page : 1,
  };
}

async function showDashboard(context: Context, url: URL, session: Session): Promise<Response> {
  const filter = parseDashboardFilter(url);
  const { entries, hasNextPage } = await listDashboard(context.db, filter);
  return htmlResponse(200, renderPage(renderDashboard({ filter, entries, hasNextPage, login: session.login })));
}

async function showSet(context: Context, key: SetKey, session: Session): Promise<Response> {
  const set = await readSet(context.db, key);
  if (set === null) {
    return notFound(session);
  }
  const [pulls, findings, events, rounds, newestRound] = await Promise.all([
    readPulls(context.db, key),
    readFindings(context.db, key),
    readEvents(context.db, key),
    readRoundList(context.db, key),
    readRound(context.db, key, set.latest_round_number),
  ]);
  const page = renderSetPage({ set, pulls, findings, events, rounds, newestRound, login: session.login });
  return htmlResponse(200, renderPage(page));
}

async function showRound(context: Context, key: SetKey, roundNumber: number, session: Session): Promise<Response> {
  const [set, round] = await Promise.all([readSet(context.db, key), readRound(context.db, key, roundNumber)]);
  if (set === null || round === null) {
    return notFound(session);
  }
  const [pulls, findings, events] = await Promise.all([
    readPulls(context.db, key),
    readFindings(context.db, key),
    readEvents(context.db, key),
  ]);
  return htmlResponse(200, renderPage(renderRoundPage({ set, pulls, round, findings, events, login: session.login })));
}

async function showTokens(context: Context, session: Session): Promise<Response> {
  const tokens = await listApiTokens(context.db, session.user_id);
  const page = renderTokensPage({ login: session.login, tokens, now: context.dependencies.now() });
  return htmlResponse(200, renderPage(page));
}

function backToTokens(): HtmlValue {
  return html`<p><a href="${TOKENS_PATH}">Go back to the API tokens</a></p>`;
}

// Makes a token for the user and shows it one time. The store keeps its hash.
async function createToken(context: Context, request: Request, session: Session): Promise<Response> {
  const body = await readForm(request, session);
  if (body.outcome === "refused") {
    return body.response;
  }
  let name: string;
  try {
    name = parseTokenForm(body.form).name;
  } catch (error) {
    if (error instanceof ParseError) {
      return messageResponse(session, 400, "Form refused", html`<p>${error.message}</p>${backToTokens()}`);
    }
    throw error;
  }
  const { now, randomBytes } = context.dependencies;
  const createdAt = now();
  const token = newApiToken(randomBytes);
  const user = { id: session.user_id, login: session.login };
  if (!(await storeApiToken(context.db, { user, name, token, now: createdAt }))) {
    const text = `You have ${MAX_API_TOKENS_PER_USER} tokens that are not revoked and not expired. Revoke one, then create the new token.`;
    return messageResponse(session, 409, "Too many tokens", html`<p>${text}</p>${backToTokens()}`);
  }
  const page = renderNewTokenPage({ login: session.login, name, token, expiresAt: apiTokenExpiry(createdAt) });
  return htmlResponse(201, renderPage(page));
}

async function revokeToken(context: Context, session: Session, tokenId: number): Promise<Response> {
  const isRevoked = await revokeApiToken(context.db, {
    userId: session.user_id,
    tokenId,
    now: context.dependencies.now(),
  });
  if (!isRevoked) {
    const text = "You have no token with this number that is not revoked.";
    return messageResponse(session, 404, "No such token", html`<p>${text}</p>${backToTokens()}`);
  }
  return seeOther(TOKENS_PATH);
}

type FormBody = { outcome: "read"; form: URLSearchParams } | { outcome: "refused"; response: Response };

async function readForm(request: Request, session: Session): Promise<FormBody> {
  const refused = (status: number, text: string): FormBody => ({
    outcome: "refused",
    response: messageResponse(session, status, "Form refused", html`<p>${text}</p>`),
  });
  if (mediaTypeOf(request) !== "application/x-www-form-urlencoded") {
    return refused(415, "The form must be URL-encoded.");
  }
  const body = await readBodyText(request, MAX_FORM_BYTES);
  if (body.outcome !== "read") {
    return refused(body.outcome === "too_large" ? 413 : 400, "The form is too large or it is not text.");
  }
  return { outcome: "read", form: new URLSearchParams(body.text) };
}

// What a user does to a finding on the set page.
type FindingAction = "mark" | "reopen";

// A client of the App for one repository alone, with a token that GitHub
// makes at this time.
async function repositoryClient(
  context: Context,
  repository: RepositoryName,
  permissions: TokenScope["permissions"],
): Promise<GitHubClient> {
  const { fetch, now } = context.dependencies;
  return installationClient(fetch, context.config.app, now(), { repositories: [repository], permissions });
}

// True when the user has write access to the repository, as GitHub answers
// at this time.
async function userCanWrite(context: Context, repository: RepositoryName, session: Session): Promise<boolean> {
  const client = await repositoryClient(context, repository, { metadata: "read" });
  return client.userCanWrite(repository, session.login);
}

function noWriteAccess(session: Session, repository: RepositoryName, key: SetKey): Response {
  return messageResponse(
    session,
    403,
    "No write access",
    html`<p>You need write access to the repository ${repository} for this action.</p>${backToSet(key)}`,
  );
}

async function changeFinding(
  context: Context,
  request: Request,
  session: Session,
  target: { key: SetKey; findingId: string; action: FindingAction },
): Promise<Response> {
  const { key, findingId, action } = target;
  const body = await readForm(request, session);
  if (body.outcome === "refused") {
    return body.response;
  }
  let reason: string | null;
  try {
    reason = action === "mark" ? parseMarkForm(body.form).reason : parseReopenForm(body.form).reason;
  } catch (error) {
    if (error instanceof ParseError) {
      return messageResponse(session, 400, "Form refused", html`<p>${error.message}</p>${backToSet(key)}`);
    }
    throw error;
  }
  const finding = await readFinding(context.db, key, findingId);
  if (finding === null) {
    return notFound(session);
  }
  // Each user with write access to the repository of the finding marks it
  // "Will not fix" or opens it again, the user who opened its pull request
  // too: the page of the set keeps the user and the reason of each mark.
  if (!(await userCanWrite(context, finding.repository, session))) {
    return noWriteAccess(session, finding.repository, key);
  }
  const change = { key, findingId, actor: session.login, reason, now: context.dependencies.now().toISOString() };
  const isChanged =
    action === "mark" ? await markFindingWillNotFix(context.db, change) : await reopenFinding(context.db, change);
  if (!isChanged) {
    const expected = action === "mark" ? "open" : 'marked "Will not fix"';
    return messageResponse(
      session,
      409,
      "No change",
      html`<p>The finding is not ${expected} at this time.</p>${backToSet(key)}`,
    );
  }
  const faults = await syncGitHub(context, key, "finding_change");
  if (faults.length > 0) {
    const list = html`<ul class="plain-list">${faults.map((fault) => html`<li>${fault}</li>`)}</ul>`;
    return messageResponse(
      session,
      502,
      "GitHub updates failed",
      html`<p>The change of the finding is stored. These updates of GitHub failed:</p>${list}${backToSet(key)}`,
    );
  }
  return seeOther(`/sets/${key}/#${findingAnchor(findingId)}`);
}

function renderRefusals(key: SetKey, refusals: readonly Refusal[], findings: readonly Finding[]): HtmlValue {
  if (refusals.length === 0) {
    return null;
  }
  const entries = refusals.map((refusal) => {
    const finding = findings.find((candidate) => candidate.id === refusal.finding_id);
    const label =
      finding === undefined
        ? html`<code>${refusal.finding_id}</code>`
        : html`<a href="/sets/${key}/#${findingAnchor(finding.id)}">${finding.title}</a> (<code>${finding.path}</code>)`;
    return html`<li>${label}: ${REFUSAL_TEXTS[refusal.reason]}</li>`;
  });
  return html`<p>These suggestions were not applied:</p><ul class="plain-list">${entries}</ul>`;
}

function applyResponse(
  session: Session,
  target: { key: SetKey; repository: RepositoryName; number: number },
  outcome: ApplyOutcome,
  findings: readonly Finding[],
): Response {
  const { key, repository, number } = target;
  const refusals = renderRefusals(key, outcome.refusals, findings);
  if (outcome.outcome === "branch_moved") {
    return messageResponse(
      session,
      409,
      "The branch moved",
      html`<p>
The branch of ${pullLabel(repository, number)} got another commit while the service made the commit of the suggestions.
No suggestion was applied. Open the set again and select the suggestions again.
</p>${backToSet(key)}`,
    );
  }
  if (outcome.outcome === "nothing_applied") {
    return messageResponse(session, 422, "No suggestion applied", html`${refusals}${backToSet(key)}`);
  }
  if (outcome.refusals.length === 0) {
    return seeOther(`/sets/${key}/#pull-${repository}-${number}`);
  }
  const commit = commitLink(repository, outcome.commit_sha);
  return messageResponse(
    session,
    200,
    "Suggestions applied",
    html`<p>
The commit ${commit} on the branch of ${pullLabel(repository, number)} applies ${outcome.applied.length} of the selected
suggestions.
</p>${refusals}${backToSet(key)}`,
  );
}

async function applySelected(
  context: Context,
  request: Request,
  session: Session,
  target: { key: SetKey; repository: RepositoryName; number: number },
): Promise<Response> {
  const { key, repository, number } = target;
  const body = await readForm(request, session);
  if (body.outcome === "refused") {
    return body.response;
  }
  let findingIds: string[];
  try {
    findingIds = parseApplyForm(body.form).findingIds;
  } catch (error) {
    if (error instanceof ParseError) {
      return messageResponse(session, 400, "Form refused", html`<p>${error.message}</p>${backToSet(key)}`);
    }
    throw error;
  }
  const pulls = await readPulls(context.db, key);
  if (!pulls.some((pull) => pull.repository === repository && pull.number === number)) {
    return notFound(session);
  }
  if (!(await userCanWrite(context, repository, session))) {
    return noWriteAccess(session, repository, key);
  }
  const outcome = await applySuggestions(context, {
    key,
    repository,
    number,
    findingIds,
    user: { login: session.login, id: session.user_id },
  });
  return applyResponse(session, target, outcome, await readFindings(context.db, key));
}

// The actions of the site. A request from another origin is refused, and a
// fault of GitHub gives a page that tells it.
async function handleAction(context: Context, request: Request, url: URL, session: Session): Promise<Response> {
  if (request.headers.get("Origin") !== ORIGIN) {
    const reason = html`<p>The request did not come from a page of this site.</p>`;
    return messageResponse(session, 403, "Request refused", reason);
  }
  if (url.pathname === "/auth/logout") {
    return logout();
  }
  if (url.pathname === TOKENS_PATH) {
    return createToken(context, request, session);
  }
  const revokedTokenId = TOKEN_REVOKE_ACTION.exec(url.pathname)?.[1];
  if (revokedTokenId !== undefined) {
    return revokeToken(context, session, Number(revokedTokenId));
  }
  const findingAction = FINDING_ACTION.exec(url.pathname);
  const applyAction = APPLY_ACTION.exec(url.pathname);
  const key = parseSetKey(findingAction?.[1] ?? applyAction?.[1] ?? "");
  if (key === null) {
    return notFound(session);
  }
  try {
    const [, , findingId, action] = findingAction ?? [];
    if (findingId !== undefined && FINDING_ID_PATTERN.test(findingId) && (action === "mark" || action === "reopen")) {
      return await changeFinding(context, request, session, { key, findingId, action });
    }
    const [, , repository, number] = applyAction ?? [];
    if (repository !== undefined && isRepositoryName(repository) && number !== undefined) {
      return await applySelected(context, request, session, { key, repository, number: Number(number) });
    }
    return notFound(session);
  } catch (error) {
    if (error instanceof GitHubError) {
      return messageResponse(session, 502, "GitHub fault", html`<p>${error.message}</p>${backToSet(key)}`);
    }
    throw error;
  }
}

function staticFile(content: string, contentType: string): Response {
  return new Response(content, { headers: { "Content-Type": contentType, "Cache-Control": STATIC_CACHE } });
}

async function handlePage(context: Context, url: URL, session: Session): Promise<Response> {
  const { pathname } = url;
  if (pathname === "/") {
    return showDashboard(context, url, session);
  }
  if (pathname === TOKENS_PATH) {
    return showTokens(context, session);
  }
  if (pathname === STYLESHEET_PATH) {
    return staticFile(STYLESHEET, "text/css; charset=utf-8");
  }
  if (pathname === SCRIPT_PATH) {
    return staticFile(SCRIPT, "text/javascript; charset=utf-8");
  }
  if (PAGE_WITHOUT_SLASH.test(pathname)) {
    return new Response(null, { status: 308, headers: { Location: `${pathname}/${url.search}` } });
  }
  const setKey = parseSetKey(SET_PAGE.exec(pathname)?.[1] ?? "");
  if (setKey !== null) {
    return showSet(context, setKey, session);
  }
  const [, roundSetKey, roundNumber] = ROUND_PAGE.exec(pathname) ?? [];
  const roundKey = parseSetKey(roundSetKey ?? "");
  if (roundKey !== null && roundNumber !== undefined) {
    return showRound(context, roundKey, Number(roundNumber), session);
  }
  return notFound(session);
}

export async function handleBrowser(context: Context, request: Request, url: URL): Promise<Response> {
  const isRead = request.method === "GET";
  if (isRead && url.pathname === "/auth/login") {
    return startLogin(context, url);
  }
  if (isRead && url.pathname === "/auth/callback") {
    return completeLogin(context, request, url);
  }
  const session = await readSession(request, context.config, context.dependencies.now());
  if (session === null) {
    return redirectToLogin(request, url);
  }
  if (isRead) {
    return handlePage(context, url, session);
  }
  if (request.method === "POST") {
    return handleAction(context, request, url, session);
  }
  return messageResponse(session, 405, "Method not allowed", html`<p>The site takes GET and POST requests only.</p>`);
}

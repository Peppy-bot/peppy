// The routes of the site for a browser. Each route but the two routes of the
// sign-in and the sign-out needs a session. A page with no session goes to
// the sign-in, and an action with no session gets a refusal that tells the
// user to sign in again.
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
import { MAX_FORM_BYTES, ORIGIN, findingAnchor, isRepositoryName, type RepositoryName } from "./constants";
import { FINDING_ID_PATTERN } from "./crypto";
import type { Context } from "./env";
import { parseApplyForm, parseMarkForm, parseReopenForm } from "./forms";
import { GitHubError, installationClient, type GitHubClient, type TokenScope } from "./github";
import { htmlResponse, mediaTypeOf, readBodyText, seeOther } from "./http";
import { parseSetKey, type SetKey } from "./keys";
import { renderDashboard } from "./pages/dashboard";
import { commitLink, pullLabel, pullLink } from "./pages/format";
import { html, type HtmlValue } from "./pages/html";
import { SCRIPT_PATH, STYLESHEET_PATH, renderMessagePage, renderPage, renderPublicPage } from "./pages/layout";
import { renderRoundPage } from "./pages/round";
import { SCRIPT } from "./pages/script";
import { renderSetPage } from "./pages/set";
import { STYLESHEET } from "./pages/stylesheet";
import { ParseError } from "./parse";
import { progressResponse, resultResponse, wantsProgress, type ResultEvent } from "./progress";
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
import {
  APPLY_STEP_TEXTS,
  REFUSAL_TEXTS,
  applySuggestions,
  suggestionCount,
  type ApplyOutcome,
  type ApplyRequest,
  type ApplyStep,
  type Refusal,
} from "./suggestions";
import { syncGitHub } from "./sync";

const SET_PAGE = /^\/sets\/([^/]+)\/$/;
const ROUND_PAGE = /^\/sets\/([^/]+)\/rounds\/([1-9][0-9]{0,8})\/$/;
const PAGE_WITHOUT_SLASH = /^\/sets\/[^/]+(?:\/rounds\/[0-9]+)?$/;
const FINDING_ACTION = /^\/sets\/([^/]+)\/findings\/([^/]+)\/(mark|reopen)$/;
const APPLY_ACTION = /^\/sets\/([^/]+)\/pulls\/([^/]+)\/([1-9][0-9]{0,8})\/apply-suggestions$/;
const SET_PATH_PREFIX = /^\/sets\/[^/]+\//;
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

// A browser with no session goes to the sign-in, and comes back to the page
// that it asked for.
function redirectToLogin(url: URL): Response {
  return new Response(null, { status: 302, headers: { Location: loginUrl(`${url.pathname}${url.search}`) } });
}

// The refusal of an action with no session, for example after the end of the
// session. The service does not send the browser to the sign-in: GitHub can
// sign the user in with no prompt and send the browser back to the set page,
// so the user would see the page again and not know that the action did not
// occur. The link of the sign-in comes back to the set of the action.
function refuseActionWithoutSession(request: Request, url: URL): Response {
  const signIn = loginUrl(SET_PATH_PREFIX.exec(url.pathname)?.[0] ?? "/");
  const title = "Sign in again";
  const content = html`<p>You are not signed in, or your session ended. The service did not do the action.</p>
<p><a href="${signIn}">Sign in with GitHub</a>, then do the action again.</p>`;
  if (wantsProgress(request)) {
    return resultResponse(401, { type: "result", ok: false, title, html: content.text, applied: [] });
  }
  return htmlResponse(401, renderPublicPage({ title, content }));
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

function noWriteAccessText(repository: RepositoryName): HtmlValue {
  return html`<p>You need write access to the repository ${repository} for this action.</p>`;
}

function noWriteAccess(session: Session, repository: RepositoryName, key: SetKey): Response {
  return messageResponse(session, 403, "No write access", html`${noWriteAccessText(repository)}${backToSet(key)}`);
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

// The name of a finding in an answer, as a link to its card on the set page.
function findingLabel(key: SetKey, findingId: string, findings: readonly Finding[]): HtmlValue {
  const finding = findings.find((candidate) => candidate.id === findingId);
  if (finding === undefined) {
    return html`<code>${findingId}</code>`;
  }
  return html`<a href="/sets/${key}/#${findingAnchor(finding.id)}">${finding.title}</a> (<code>${finding.path}</code>)`;
}

function renderRefusals(key: SetKey, refusals: readonly Refusal[], findings: readonly Finding[]): HtmlValue {
  if (refusals.length === 0) {
    return null;
  }
  const entries = refusals.map(
    (refusal) => html`<li>${findingLabel(key, refusal.finding_id, findings)}: ${REFUSAL_TEXTS[refusal.reason]}</li>`,
  );
  return html`<p>These suggestions were not applied:</p><ul class="plain-list">${entries}</ul>`;
}

// The answer of an apply, before it is a page or a result event.
interface ApplyAnswer {
  status: number;
  title: string;
  content: HtmlValue;
  // The findings whose suggestions the apply applied.
  applied: readonly string[];
}

type ApplyTarget = Pick<ApplyRequest, "key" | "repository" | "number">;

function answerWithNothingApplied(status: number, title: string, content: HtmlValue): ApplyAnswer {
  return { status, title, content, applied: [] };
}

// The answer of each outcome. An apply that makes a commit names the commit
// and its pull request, so that the user sees where the change went.
function applyAnswer(target: ApplyTarget, outcome: ApplyOutcome, findings: readonly Finding[]): ApplyAnswer {
  const { key, repository, number } = target;
  const refusals = renderRefusals(key, outcome.refusals, findings);
  if (outcome.outcome === "branch_moved") {
    return answerWithNothingApplied(
      409,
      "The branch moved",
      html`<p>
The branch of ${pullLabel(repository, number)} got another commit while the service made the commit of the suggestions.
No suggestion was applied. Open the set again and select the suggestions again.
</p>`,
    );
  }
  if (outcome.outcome === "nothing_applied") {
    return answerWithNothingApplied(422, "No suggestion applied", refusals);
  }
  const applied = outcome.applied.map((finding) => finding.id);
  const selected = applied.length + outcome.refusals.length;
  const count =
    outcome.refusals.length === 0
      ? suggestionCount(applied.length)
      : `${applied.length} of the ${selected} selected suggestions`;
  const entries = applied.map((id) => html`<li>${findingLabel(key, id, findings)}</li>`);
  return {
    status: 200,
    title: "Suggestions applied",
    content: html`<p>
The commit ${commitLink(repository, outcome.commit_sha)} on the branch of ${pullLink(repository, number)} applies ${count}:
</p>
<ul class="plain-list">${entries}</ul>
${refusals}
<p>The next round of the review reads the commit and judges each finding.</p>`,
    applied,
  };
}

function answerPage(session: Session, key: SetKey, answer: ApplyAnswer): Response {
  return messageResponse(session, answer.status, answer.title, html`${answer.content}${backToSet(key)}`);
}

function resultEvent(answer: ApplyAnswer): ResultEvent {
  return {
    type: "result",
    ok: answer.status < 300,
    title: answer.title,
    html: html`${answer.content}`.text,
    applied: answer.applied,
  };
}

// Checks the write access of the user, then applies the selected
// suggestions. A fault of GitHub is an answer too, so that the page tells it.
async function runApply(
  context: Context,
  session: Session,
  request: ApplyRequest,
  onStep: (step: ApplyStep) => void,
): Promise<ApplyAnswer> {
  try {
    onStep("check_access");
    if (!(await userCanWrite(context, request.repository, session))) {
      return answerWithNothingApplied(403, "No write access", noWriteAccessText(request.repository));
    }
    const outcome = await applySuggestions(context, request, onStep);
    return applyAnswer(request, outcome, await readFindings(context.db, request.key));
  } catch (error) {
    if (error instanceof GitHubError) {
      return answerWithNothingApplied(502, "GitHub fault", html`<p>${error.message}</p>`);
    }
    throw error;
  }
}

// Applies the selected suggestions. The script of the set page asks for the
// steps and the result as events (src/progress.ts), and shows them while the
// service does the apply. A form with no script gets a page with the result.
async function applySelected(
  context: Context,
  request: Request,
  session: Session,
  target: ApplyTarget,
): Promise<Response> {
  const { key, repository, number } = target;
  const isProgress = wantsProgress(request);
  const answer = (result: ApplyAnswer): Response =>
    isProgress ? resultResponse(result.status, resultEvent(result)) : answerPage(session, key, result);
  const body = await readForm(request, session);
  if (body.outcome === "refused") {
    return body.response;
  }
  let findingIds: string[];
  try {
    findingIds = parseApplyForm(body.form).findingIds;
  } catch (error) {
    if (error instanceof ParseError) {
      return answer(answerWithNothingApplied(400, "Form refused", html`<p>${error.message}</p>`));
    }
    throw error;
  }
  const pulls = await readPulls(context.db, key);
  if (!pulls.some((pull) => pull.repository === repository && pull.number === number)) {
    return notFound(session);
  }
  const apply: ApplyRequest = { key, repository, number, findingIds, user: { login: session.login, id: session.user_id } };
  if (!isProgress) {
    return answer(await runApply(context, session, apply, () => undefined));
  }
  return progressResponse(context, async (step) =>
    resultEvent(await runApply(context, session, apply, (applyStep) => step(APPLY_STEP_TEXTS[applyStep]))),
  );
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
    if (isRead) {
      return redirectToLogin(url);
    }
    // A sign-out needs no session, and it clears a session cookie that is
    // expired or not valid.
    if (request.method === "POST" && url.pathname === "/auth/logout") {
      return logout();
    }
    return refuseActionWithoutSession(request, url);
  }
  if (isRead) {
    return handlePage(context, url, session);
  }
  if (request.method === "POST") {
    return handleAction(context, request, url, session);
  }
  return messageResponse(session, 405, "Method not allowed", html`<p>The site takes GET and POST requests only.</p>`);
}

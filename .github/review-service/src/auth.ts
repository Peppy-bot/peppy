// The sign-in of the site: GitHub OAuth with PKCE, the check of the teams of
// the user, and the session cookie. The service keeps the GitHub token of
// the user for the time of the callback alone.

import {
  GITHUB_WEB,
  LOGIN_LIFETIME_SECONDS,
  ORGANIZATION,
  ORIGIN,
  SESSION_LIFETIME_SECONDS,
  TEAM_SLUGS,
} from "./constants";
import { pkceChallenge, randomToken, readSignedValue, secretsAreEqual, signValue } from "./crypto";
import type { Config, Context } from "./env";
import { GitHubClient, GitHubError, exchangeOAuthCode, installationClient, type Team } from "./github";
import { ParseError, anyText, integer, list, strictObject, type Parsed } from "./parse";

// The `__Host-` prefix makes a browser accept the cookie only with `Secure`,
// with `Path=/` and with no `Domain`.
const SESSION_COOKIE = "__Host-ocr_session";
const LOGIN_COOKIE = "__Host-ocr_login";
const COOKIE_ATTRIBUTES = "Path=/; HttpOnly; Secure; SameSite=Lax";
const CALLBACK_URL = `${ORIGIN}/auth/callback`;
const OAUTH_SCOPE = "read:org";

const sessionPayload = strictObject({
  login: anyText,
  user_id: integer({ min: 1 }),
  teams: list(anyText, { min: 1, max: TEAM_SLUGS.length }),
  exp: integer({ min: 0 }),
});
export type Session = Parsed<typeof sessionPayload>;

const loginPayload = strictObject({
  state: anyText,
  verifier: anyText,
  return_to: anyText,
  exp: integer({ min: 0 }),
});

function secondsOf(date: Date): number {
  return Math.floor(date.getTime() / 1000);
}

function cookie(name: string, value: string, maxAgeSeconds: number): string {
  return `${name}=${value}; ${COOKIE_ATTRIBUTES}; Max-Age=${maxAgeSeconds}`;
}

function readCookie(request: Request, name: string): string | null {
  const header = request.headers.get("Cookie") ?? "";
  for (const part of header.split(";")) {
    const [cookieName, ...value] = part.trim().split("=");
    if (cookieName === name) {
      return value.join("=");
    }
  }
  return null;
}

// Gives the payload of a signed cookie that is not expired, or null.
async function readSignedCookie<T extends { exp: number }>(
  request: Request,
  name: string,
  parser: (value: unknown, place: string) => T,
  context: { config: Config; now: Date },
): Promise<T | null> {
  const value = readCookie(request, name);
  if (value === null) {
    return null;
  }
  const payload = await readSignedValue(value, context.config.sessionSigningKey);
  if (payload === null) {
    return null;
  }
  try {
    const parsed = parser(payload, name);
    return parsed.exp > secondsOf(context.now) ? parsed : null;
  } catch (error) {
    if (error instanceof ParseError) {
      return null;
    }
    throw error;
  }
}

export async function readSession(request: Request, config: Config, now: Date): Promise<Session | null> {
  return readSignedCookie(request, SESSION_COOKIE, sessionPayload, { config, now });
}

export async function sessionCookie(session: Session, config: Config): Promise<string> {
  return cookie(SESSION_COOKIE, await signValue(session, config.sessionSigningKey), SESSION_LIFETIME_SECONDS);
}

// True for a text that a browser reads as a path of the site. A browser
// reads "//host" as another host, and reads a backslash as a slash.
function isPathOfSite(text: string): boolean {
  return text.startsWith("/") && !text.startsWith("//") && !text.includes("\\");
}

// A path of the site that is safe as the target of a redirect. Another
// origin, a protocol-relative URL or a path of the sign-in gives "/". The
// path is checked again after the URL parser removed its dot segments,
// because "/.//host" becomes "//host".
export function safeReturnPath(candidate: string | null): string {
  if (candidate === null || !isPathOfSite(candidate)) {
    return "/";
  }
  const url = new URL(candidate, ORIGIN);
  const path = `${url.pathname}${url.search}`;
  if (url.origin !== ORIGIN || !isPathOfSite(path) || url.pathname.startsWith("/auth/")) {
    return "/";
  }
  return path;
}

export function loginUrl(returnTo: string): string {
  return `/auth/login?return_to=${encodeURIComponent(returnTo)}`;
}

function redirect(location: string, cookies: readonly string[]): Response {
  const headers = new Headers({ Location: location });
  for (const value of cookies) {
    headers.append("Set-Cookie", value);
  }
  return new Response(null, { status: 302, headers });
}

// Starts the sign-in: keeps the state and the PKCE verifier in a signed
// cookie, and sends the browser to GitHub with the state and the challenge.
export async function startLogin(context: Context, url: URL): Promise<Response> {
  const { now, randomBytes } = context.dependencies;
  const state = randomToken(randomBytes);
  const verifier = randomToken(randomBytes);
  const payload = {
    state,
    verifier,
    return_to: safeReturnPath(url.searchParams.get("return_to")),
    exp: secondsOf(now()) + LOGIN_LIFETIME_SECONDS,
  };
  const authorize = new URL(`${GITHUB_WEB}/login/oauth/authorize`);
  authorize.search = new URLSearchParams({
    client_id: context.config.oauth.clientId,
    redirect_uri: CALLBACK_URL,
    scope: OAUTH_SCOPE,
    state,
    code_challenge: await pkceChallenge(verifier),
    code_challenge_method: "S256",
  }).toString();
  const signedPayload = await signValue(payload, context.config.sessionSigningKey);
  return redirect(authorize.toString(), [cookie(LOGIN_COOKIE, signedPayload, LOGIN_LIFETIME_SECONDS)]);
}

export type LoginResult =
  | { outcome: "signed_in"; response: Response }
  | { outcome: "refused"; status: 400 | 403 | 502; reason: string; clearLoginCookie: string };

function refusal(status: 400 | 403 | 502, reason: string): LoginResult {
  return { outcome: "refused", status, reason, clearLoginCookie: cookie(LOGIN_COOKIE, "", 0) };
}

function allowedTeams(teams: readonly Team[]): string[] {
  return teams
    .filter((team) => team.organization.toLowerCase() === ORGANIZATION.toLowerCase())
    .map((team) => team.slug)
    .filter((slug) => TEAM_SLUGS.includes(slug));
}

// Ends the sign-in. The state of the callback must be the state of the
// cookie. The teams of the user come from GitHub with the token of the user,
// and a user of none of the allowed teams gets no session.
export async function finishLogin(context: Context, request: Request, url: URL): Promise<LoginResult> {
  const { fetch, now } = context.dependencies;
  const login = await readSignedCookie(request, LOGIN_COOKIE, loginPayload, { config: context.config, now: now() });
  const state = url.searchParams.get("state");
  const code = url.searchParams.get("code");
  if (login === null || state === null || !(await secretsAreEqual(state, login.state))) {
    return refusal(400, "The sign-in is not valid or it is too old. Start the sign-in again.");
  }
  if (code === null) {
    return refusal(403, "GitHub did not give the permission to sign in.");
  }
  try {
    const token = await exchangeOAuthCode(fetch, {
      clientId: context.config.oauth.clientId,
      clientSecret: context.config.oauth.clientSecret,
      code,
      codeVerifier: login.verifier,
      redirectUri: CALLBACK_URL,
    });
    const github = new GitHubClient(fetch, token);
    const user = await github.getAuthenticatedUser();
    const teams = allowedTeams(await github.listTeamsOfAuthenticatedUser());
    if (teams.length === 0) {
      return refusal(403, `Only members of the teams ${TEAM_SLUGS.join(" and ")} of ${ORGANIZATION} can open this site.`);
    }
    const session: Session = {
      login: user.login,
      user_id: user.id,
      teams,
      exp: secondsOf(now()) + SESSION_LIFETIME_SECONDS,
    };
    const cookies = [await sessionCookie(session, context.config), cookie(LOGIN_COOKIE, "", 0)];
    return { outcome: "signed_in", response: redirect(login.return_to, cookies) };
  } catch (error) {
    if (error instanceof GitHubError) {
      return refusal(502, "GitHub did not complete the sign-in. Start the sign-in again.");
    }
    throw error;
  }
}

export function clearedSessionCookie(): string {
  return cookie(SESSION_COOKIE, "", 0);
}

// True when the user is a member of one of the allowed teams, as GitHub
// answers at this time. The App reads the members of each team, with the
// organization permission `members: read`, and the check compares the
// identifier of the user: a login that a user gives up can go to another
// account.
export async function isMemberOfAllowedTeam(context: Context, userId: number): Promise<boolean> {
  const { fetch, now } = context.dependencies;
  const client = await installationClient(fetch, context.config.app, now(), {
    repositories: [],
    permissions: { members: "read" },
  });
  for (const team of TEAM_SLUGS) {
    if ((await client.listTeamMemberIds(team)).includes(userId)) {
      return true;
    }
  }
  return false;
}

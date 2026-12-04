import { beforeEach, describe, expect, it } from "vitest";
import { safeReturnPath, sessionCookie } from "../src/auth";
import { base64UrlDecode, base64UrlEncode, utf8 } from "../src/codec";
import { pkceChallenge } from "../src/crypto";
import { SET_KEY, createHarness, resetStore, setRound, sha, type Harness } from "./harness";

const MEMBER = { login: "member", id: 77, teams: [{ slug: "peppy-devs", organization: "Peppy-bot" }] };

let harness: Harness;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
});

function cookieOf(response: Response, name: string): string | null {
  const header = response.headers.getSetCookie().find((cookie) => cookie.startsWith(`${name}=`));
  return header ?? null;
}

function cookiePair(header: string | null): string {
  return (header ?? "").split(";")[0] ?? "";
}

interface LoginStart {
  loginCookie: string;
  state: string;
  challenge: string;
}

async function startLogin(returnTo?: string): Promise<LoginStart> {
  const query = returnTo === undefined ? "" : `?return_to=${encodeURIComponent(returnTo)}`;
  const response = await harness.fetch(`/auth/login${query}`);
  const authorize = new URL(response.headers.get("Location") ?? "");
  return {
    loginCookie: cookiePair(cookieOf(response, "__Host-ocr_login")),
    state: authorize.searchParams.get("state") ?? "",
    challenge: authorize.searchParams.get("code_challenge") ?? "",
  };
}

async function signIn(code: string, returnTo?: string): Promise<Response> {
  const start = await startLogin(returnTo);
  return harness.fetch(`/auth/callback?code=${code}&state=${start.state}`, { headers: { Cookie: start.loginCookie } });
}

describe("the start of the sign-in", () => {
  it("sends the browser to GitHub with the state, the PKCE challenge and the scope read:org", async () => {
    const response = await harness.fetch("/auth/login");

    expect(response.status).toBe(302);
    const authorize = new URL(response.headers.get("Location") ?? "");
    expect(`${authorize.origin}${authorize.pathname}`).toBe("https://github.com/login/oauth/authorize");
    expect(Object.fromEntries(authorize.searchParams)).toMatchObject({
      client_id: "oauth-client-id",
      redirect_uri: "https://review.peppy.bot/auth/callback",
      scope: "read:org",
      code_challenge_method: "S256",
    });
    expect(authorize.searchParams.get("state")).toMatch(/^[A-Za-z0-9_-]{43}$/);
    expect(authorize.searchParams.get("code_challenge")).toMatch(/^[A-Za-z0-9_-]{43}$/);
  });

  it("keeps the state in a signed cookie that a script cannot read", async () => {
    const response = await harness.fetch("/auth/login");

    const cookie = cookieOf(response, "__Host-ocr_login") ?? "";
    expect(cookie).toContain("; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=600");
    const [payload] = cookiePair(cookie).replace("__Host-ocr_login=", "").split(".");
    const decoded = JSON.parse(new TextDecoder().decode(base64UrlDecode(payload ?? "") ?? new Uint8Array())) as Record<string, unknown>;
    expect(decoded.state).toBe(new URL(response.headers.get("Location") ?? "").searchParams.get("state"));
  });

  it("gives another state and another verifier to each sign-in", async () => {
    const first = await startLogin();
    const second = await startLogin();

    expect(first.state).not.toBe(second.state);
    expect(first.challenge).not.toBe(second.challenge);
  });
});

describe("the end of the sign-in", () => {
  it("gives a member of an allowed team a session for 24 hours and sends the browser to the page that it asked for", async () => {
    harness.github.addUser("code-1", MEMBER);

    const response = await signIn("code-1", `/sets/${SET_KEY}/`);

    expect(response.status).toBe(302);
    expect(response.headers.get("Location")).toBe(`/sets/${SET_KEY}/`);
    const session = cookieOf(response, "__Host-ocr_session") ?? "";
    expect(session).toContain("; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=86400");
    expect(cookieOf(response, "__Host-ocr_login")).toContain("Max-Age=0");
    const dashboard = await harness.fetch("/", { headers: { Cookie: cookiePair(session) } });
    expect(dashboard.status).toBe(200);
    expect(await dashboard.text()).toContain("member");
  });

  it("sends GitHub the verifier of the challenge of the sign-in", async () => {
    harness.github.addUser("code-1", MEMBER);
    const start = await startLogin();

    await harness.fetch(`/auth/callback?code=code-1&state=${start.state}`, { headers: { Cookie: start.loginCookie } });

    const verifier = harness.github.codeChallenges.get("code-1") ?? "";
    expect(await pkceChallenge(verifier)).toBe(start.challenge);
    const [exchange] = harness.github.requestsTo("POST", /^\/login\/oauth\/access_token$/);
    expect(exchange?.json).toMatchObject({ redirect_uri: "https://review.peppy.bot/auth/callback", code: "code-1" });
    expect(exchange?.accept).toBe("application/json");
    expect(exchange?.authorization).toBeNull();
  });

  it("keeps the login, the user identifier and the teams in the session, and not the GitHub token", async () => {
    harness.github.addUser("code-1", MEMBER);

    const response = await signIn("code-1");

    const value = cookiePair(cookieOf(response, "__Host-ocr_session")).replace("__Host-ocr_session=", "");
    const [payload] = value.split(".");
    const session = JSON.parse(new TextDecoder().decode(base64UrlDecode(payload ?? "") ?? new Uint8Array())) as Record<string, unknown>;
    expect(session).toEqual({ login: "member", user_id: 77, teams: ["peppy-devs"], exp: Date.parse("2026-06-02T12:00:00.000Z") / 1000 });
    expect(value).not.toContain("gho_user_member");
    expect(new TextDecoder().decode(base64UrlDecode(payload ?? "") ?? new Uint8Array())).not.toContain("gho_");
  });

  it("refuses a callback whose state is not the state of the cookie", async () => {
    harness.github.addUser("code-1", MEMBER);
    const start = await startLogin();

    const response = await harness.fetch("/auth/callback?code=code-1&state=another-state", { headers: { Cookie: start.loginCookie } });

    expect(response.status).toBe(400);
    expect(cookieOf(response, "__Host-ocr_session")).toBeNull();
    expect(harness.github.requests).toEqual([]);
  });

  it("refuses a callback with no cookie of the sign-in, and a callback with a cookie that is too old", async () => {
    harness.github.addUser("code-1", MEMBER);
    const start = await startLogin();

    const withoutCookie = await harness.fetch(`/auth/callback?code=code-1&state=${start.state}`);
    harness.clock.now = new Date("2026-06-01T12:10:00.000Z");
    const tooOld = await harness.fetch(`/auth/callback?code=code-1&state=${start.state}`, { headers: { Cookie: start.loginCookie } });

    expect(withoutCookie.status).toBe(400);
    expect(tooOld.status).toBe(400);
    expect(harness.github.requests).toEqual([]);
  });

  it("refuses with 403 a user who is in none of the allowed teams", async () => {
    harness.github.addUser("code-1", { login: "outsider", id: 5, teams: [{ slug: "contractors", organization: "Peppy-bot" }] });

    const response = await signIn("code-1");

    expect(response.status).toBe(403);
    expect(cookieOf(response, "__Host-ocr_session")).toBeNull();
    expect(await response.text()).toContain("Only members of the teams peppy-devs and peppy-super-admin of Peppy-bot can open this site.");
  });

  it("refuses a user whose team has an allowed name in another organization", async () => {
    harness.github.addUser("code-1", { login: "outsider", id: 5, teams: [{ slug: "peppy-devs", organization: "Other-org" }] });

    expect((await signIn("code-1")).status).toBe(403);
  });

  it("reads each page of the teams of the user", async () => {
    harness.github.pageSize = 2;
    const teams = ["a", "b", "c", "d", "peppy-super-admin"].map((slug) => ({ slug, organization: "Peppy-bot" }));
    harness.github.addUser("code-1", { login: "admin", id: 9, teams });

    const response = await signIn("code-1");

    expect(response.status).toBe(302);
    expect(harness.github.requestsTo("GET", /^\/user\/teams/)).toHaveLength(3);
  });

  it("refuses with 403 when the user does not give the permission on GitHub", async () => {
    const start = await startLogin();

    const response = await harness.fetch(`/auth/callback?error=access_denied&state=${start.state}`, { headers: { Cookie: start.loginCookie } });

    expect(response.status).toBe(403);
  });

  it("refuses with 502 a code that GitHub does not accept", async () => {
    const response = await signIn("unknown-code");

    expect(response.status).toBe(502);
    expect(cookieOf(response, "__Host-ocr_session")).toBeNull();
  });
});

describe("a session", () => {
  async function sessionOf(code: string): Promise<string> {
    harness.github.addUser(code, MEMBER);
    return cookiePair(cookieOf(await signIn(code), "__Host-ocr_session"));
  }

  it("ends 24 hours after the sign-in", async () => {
    const session = await sessionOf("code-1");

    harness.clock.now = new Date("2026-06-02T11:59:59.000Z");
    const before = await harness.fetch("/", { headers: { Cookie: session } });
    harness.clock.now = new Date("2026-06-02T12:00:00.000Z");
    const after = await harness.fetch("/", { headers: { Cookie: session } });

    expect(before.status).toBe(200);
    expect(after.status).toBe(302);
    expect(after.headers.get("Location")).toBe("/auth/login?return_to=%2F");
  });

  it("is refused when its payload changed", async () => {
    const session = await sessionOf("code-1");
    const [payload = "", signature = ""] = session.replace("__Host-ocr_session=", "").split(".");
    const forged = JSON.parse(new TextDecoder().decode(base64UrlDecode(payload) ?? new Uint8Array())) as Record<string, unknown>;
    forged.login = "admin";
    const tampered = `__Host-ocr_session=${base64UrlEncode(utf8(JSON.stringify(forged)))}.${signature}`;

    const response = await harness.fetch("/", { headers: { Cookie: tampered } });

    expect(response.status).toBe(302);
    expect(response.headers.get("Location")).toContain("/auth/login");
  });

  it("is refused when it is signed with another key, or has no signature", async () => {
    const session = await sessionOf("code-1");
    const [payload = ""] = session.replace("__Host-ocr_session=", "").split(".");

    for (const value of [`${payload}.`, payload, `${payload}.AAAA`, "", "a.b.c"]) {
      const response = await harness.fetch("/", { headers: { Cookie: `__Host-ocr_session=${value}` } });
      expect(response.status, value).toBe(302);
    }
  });

  it("does not take the cookie of the sign-in as a session", async () => {
    const start = await startLogin();

    const response = await harness.fetch("/", { headers: { Cookie: start.loginCookie.replace("__Host-ocr_login", "__Host-ocr_session") } });

    expect(response.status).toBe(302);
  });

  it("ends when the user signs out", async () => {
    const session = await sessionOf("code-1");

    const response = await harness.fetch("/auth/logout", { method: "POST", headers: { Cookie: session, Origin: "https://review.peppy.bot" } });

    expect(response.status).toBe(200);
    expect(cookieOf(response, "__Host-ocr_session")).toContain("Max-Age=0");
    expect(await response.text()).toContain("You are signed out.");
  });
});

describe("a browser with no session", () => {
  it("goes to the sign-in from each page, and comes back to that page", async () => {
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));
    const pages = ["/", "/?state=all", `/sets/${SET_KEY}/`, `/sets/${SET_KEY}/rounds/1/`, "/static/review.css", "/static/review.js", "/unknown"];

    for (const page of pages) {
      const response = await harness.fetch(page);
      expect(response.status, page).toBe(302);
      expect(response.headers.get("Location"), page).toBe(`/auth/login?return_to=${encodeURIComponent(page)}`);
      expect(await response.text()).toBe("");
    }
  });

  // GitHub can sign the user in again with no prompt. A redirect to the
  // sign-in would bring the browser back to the set page, and the user would
  // not know that the action did not occur.
  it("gets HTTP 401 from each action, with a link to sign in again, and no redirect, and changes nothing", async () => {
    const actions = [
      `/sets/${SET_KEY}/findings/f_aaaaaaaaaaaaaaaaaaaa/mark`,
      `/sets/${SET_KEY}/findings/f_aaaaaaaaaaaaaaaaaaaa/reopen`,
      `/sets/${SET_KEY}/pulls/peppy/12/apply-suggestions`,
    ];
    const signIn = `/auth/login?return_to=${encodeURIComponent(`/sets/${SET_KEY}/`)}`;

    for (const action of actions) {
      const response = await harness.fetch(action, {
        method: "POST",
        headers: { Origin: "https://review.peppy.bot", "Content-Type": "application/x-www-form-urlencoded" },
        body: "reason=x",
      });
      expect(response.status, action).toBe(401);
      expect(response.headers.get("Location")).toBeNull();
      const page = await response.text();
      expect(page).toContain("You are not signed in, or your session ended. The service did not do the action.");
      expect(page).toContain(`<a href="${signIn}">Sign in with GitHub</a>, then do the action again.`);
    }
    expect(harness.github.requests).toEqual([]);
  });

  it("signs out with no session, and clears a session cookie that is expired", async () => {
    const expired = { login: "writer", user_id: 501, teams: ["peppy-devs"], exp: harness.clock.now.getTime() / 1000 - 1 };
    const cookie = (await sessionCookie(expired, harness.config)).split(";")[0] ?? "";

    const withExpired = await harness.fetch("/auth/logout", { method: "POST", headers: { Cookie: cookie } });
    const withNone = await harness.fetch("/auth/logout", { method: "POST" });

    for (const response of [withExpired, withNone]) {
      expect(response.status).toBe(200);
      expect(response.headers.get("Set-Cookie")).toContain("__Host-ocr_session=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0");
      expect(await response.text()).toContain("You are signed out.");
    }
  });

  it("gets the refusal as a result event when the script of the set page asks for the progress of an apply", async () => {
    const response = await harness.fetch(`/sets/${SET_KEY}/pulls/peppy/12/apply-suggestions`, {
      method: "POST",
      headers: {
        Origin: "https://review.peppy.bot",
        "Content-Type": "application/x-www-form-urlencoded",
        Accept: "text/event-stream",
      },
      body: "finding=f_aaaaaaaaaaaaaaaaaaaa",
    });

    expect(response.status).toBe(401);
    expect(response.headers.get("Content-Type")).toBe("text/event-stream; charset=utf-8");
    const text = await response.text();
    expect(text.startsWith("data: ")).toBe(true);
    expect(text.endsWith("\n\n")).toBe(true);
    expect(JSON.parse(text.slice("data: ".length))).toMatchObject({
      type: "result",
      ok: false,
      title: "Sign in again",
      applied: [],
    });
    expect(harness.github.requests).toEqual([]);
  });

  it("gets the health answer with no sign-in", async () => {
    const response = await harness.fetch("/healthz");

    expect(response.status).toBe(200);
    expect(await response.text()).toBe("ok");
  });
});

describe("the page to come back to after the sign-in", () => {
  it("is a path of the site", () => {
    expect(safeReturnPath("/sets/set-0123456789ab/?x=1")).toBe("/sets/set-0123456789ab/?x=1");
    expect(safeReturnPath(null)).toBe("/");
  });

  it.each([
    "https://evil.example/",
    "//evil.example/",
    "/\\evil.example",
    "evil",
    "/auth/login",
    "/auth/callback?code=1",
    "/x/../auth/login",
    "javascript:alert(1)",
    "/.//evil.example",
    "/..//evil.example",
    "/%2e//evil.example",
    "/a/..//evil.example",
    "/sets/..//evil.example/?x=1",
  ])("is the dashboard for %s", (candidate) => {
    expect(safeReturnPath(candidate)).toBe("/");
  });

  it("is the path that a browser asks for, with its dot segments removed", () => {
    expect(safeReturnPath("/sets/./set-0123456789ab/")).toBe("/sets/set-0123456789ab/");
    expect(safeReturnPath("/a/../sets/set-0123456789ab/rounds/2/")).toBe("/sets/set-0123456789ab/rounds/2/");
  });

  it("is kept through the sign-in only when it is safe", async () => {
    harness.github.addUser("code-1", MEMBER);
    harness.github.addUser("code-2", MEMBER);

    const otherOrigin = await signIn("code-1", "https://evil.example/");
    const dotSegments = await signIn("code-2", "/.//evil.example");

    expect(otherOrigin.headers.get("Location")).toBe("/");
    expect(dotSegments.headers.get("Location")).toBe("/");
  });
});

describe("a service with no secret", () => {
  it("answers 503 for each route but the health route", async () => {
    const service = (await import("../src/index")).createService({
      now: () => new Date(),
      randomBytes: (length) => new Uint8Array(length),
      fetch: harness.github.fetch,
    });
    const env = { ...harness.env, REVIEW_SERVICE_READ_TOKEN: "" };
    const ask = async (path: string, headers: Record<string, string> = {}): Promise<Response> => {
      const request = new Request<unknown, IncomingRequestCfProperties>(`https://review.peppy.bot${path}`, { headers });
      const { createExecutionContext } = await import("cloudflare:test");
      return service.fetch?.(request, env, createExecutionContext()) as Promise<Response>;
    };

    expect((await ask("/healthz")).status).toBe(200);
    expect((await ask("/")).status).toBe(503);
    expect((await ask(`/api/sets/${SET_KEY}/context`, { Authorization: "Bearer " })).status).toBe(503);
  });
});

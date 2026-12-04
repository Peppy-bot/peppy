import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { MAX_API_TOKENS_PER_USER } from "../src/constants";
import { CONTENT_SECURITY_POLICY } from "../src/http";
import { keyOfPull } from "../src/keys";
import { setMarkdown } from "../src/markdown";
import { readSetView } from "../src/store";
import {
  READER,
  SET_KEY,
  WRITER,
  createHarness,
  failedReport,
  pullRound,
  readContext,
  resetStore,
  setRound,
  sha,
  type Harness,
} from "./harness";

const TOKEN_PATTERN = /ocr_[A-Za-z0-9_-]{43}/;
const NINETY_DAYS = 90 * 24 * 60 * 60 * 1000;

let harness: Harness;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
  harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
  harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
  harness.github.addTeamMember("peppy-devs", WRITER.id);
  harness.github.addTeamMember("peppy-super-admin", 9999);
  harness.github.setPermission("peppy", WRITER.login, "write");
});

async function createToken(user: { login: string; id: number }, name = "laptop"): Promise<string> {
  const response = await harness.submit(user, "/tokens", [["name", name]]);
  expect(response.status).toBe(201);
  const token = TOKEN_PATTERN.exec(await response.text())?.[0];
  if (token === undefined) {
    throw new Error("The page of the new token shows no token.");
  }
  return token;
}

function read(path: string, token: string | null, accept?: string): Promise<Response> {
  return harness.fetch(path, {
    headers: {
      ...(token === null ? {} : { Authorization: `Bearer ${token}` }),
      ...(accept === undefined ? {} : { Accept: accept }),
    },
  });
}

async function tokenRows(): Promise<Record<string, unknown>[]> {
  const { results } = await env.DB.prepare("SELECT * FROM api_tokens ORDER BY id").all<Record<string, unknown>>();
  return results;
}

async function postSetRound(): Promise<void> {
  const response = await harness.postRound(
    setRound({
      pulls: [
        { repository: "peppy", number: 12, head: sha("a"), warnings: [{ place: "src/a.rs", kind: "parse", message: "A warning." }] },
        { repository: "nodes-hub", number: 7, head: sha("b") },
      ],
      findings: [
        {
          repository: "peppy",
          number: 12,
          excerpt: { start_line: 1, lines: ["fn a() {", "    b()"] },
          suggestion: { lines: ["    c()"] },
        },
        { repository: "nodes-hub", number: 7, severity: "low", title: "Second" },
      ],
    }),
  );
  expect(response.status).toBe(201);
}

describe("the page of the API tokens", () => {
  it("is linked from each page, and lists no token for a new user", async () => {
    const dashboard = await (await harness.browse(WRITER, "/")).text();
    const page = await harness.browse(WRITER, "/tokens");
    const text = await page.text();

    expect(dashboard).toContain('<a href="/tokens">API tokens</a>');
    expect(page.status).toBe(200);
    expect(text).toContain("You have no API token.");
    expect(text).toContain('<form class="section-toolbar" method="post" action="/tokens">');
    expect(text).toContain('<input type="text" id="token-name" name="name" required maxlength="100">');
  });

  it("sends a browser with no session to the sign-in, and back to the page of the tokens", async () => {
    const page = await harness.fetch("/tokens");
    const action = await harness.fetch("/tokens", {
      method: "POST",
      headers: { Origin: "https://review.peppy.bot", "Content-Type": "application/x-www-form-urlencoded" },
      body: "name=laptop",
    });

    expect([page.status, page.headers.get("Location")]).toEqual([302, "/auth/login?return_to=%2Ftokens"]);
    expect([action.status, action.headers.get("Location")]).toEqual([303, "/auth/login?return_to=%2Ftokens"]);
    expect(await tokenRows()).toEqual([]);
  });

  it("shows a new token one time, and the store keeps its hash alone", async () => {
    const response = await harness.submit(WRITER, "/tokens", [["name", "  laptop  "]]);
    const text = await response.text();
    const token = TOKEN_PATTERN.exec(text)?.[0] ?? "";

    expect(response.status).toBe(201);
    expect(response.headers.get("Cache-Control")).toBe("no-store");
    expect(text).toContain(`<code class="token-value" id="new-token">${token}</code>`);
    expect(text).toContain('data-copy-selector="#new-token"');
    expect(text).toContain("The token laptop is valid until 2026-08-30 12:00 UTC.");
    const rows = await tokenRows();
    expect(rows).toEqual([
      {
        id: expect.any(Number),
        user_id: WRITER.id,
        login: WRITER.login,
        name: "laptop",
        token_hash: expect.stringMatching(/^[0-9a-f]{64}$/),
        created_at: "2026-06-01T12:00:00.000Z",
        expires_at: "2026-08-30T12:00:00.000Z",
        last_used_at: null,
        revoked_at: null,
      },
    ]);
    expect(JSON.stringify(rows)).not.toContain(token.slice(4));
    const list = await (await harness.browse(WRITER, "/tokens")).text();
    expect(list).toContain("<td>laptop</td>");
    expect(list).not.toContain(token);
  });

  it("gives each new token other random bytes", async () => {
    const first = await createToken(WRITER, "first");
    const second = await createToken(WRITER, "second");

    expect(first).not.toBe(second);
  });

  it("refuses a token with no name, a name that is too long, or a name with a control character", async () => {
    const answers = await Promise.all([
      harness.submit(WRITER, "/tokens", [["name", "   "]]),
      harness.submit(WRITER, "/tokens", [["name", "a".repeat(101)]]),
      harness.submit(WRITER, "/tokens", [["name", "two\nlines"]]),
    ]);

    expect(answers.map((answer) => answer.status)).toEqual([400, 400, 400]);
    expect(await answers[0]?.text()).toContain("A token needs a name.");
    expect(await answers[1]?.text()).toContain("The name must have 100 characters at most.");
    expect(await answers[2]?.text()).toContain("The name must be one line of text, with no control character.");
    expect(await tokenRows()).toEqual([]);
  });

  it("refuses an action that does not come from a page of the site", async () => {
    const response = await harness.browse(WRITER, "/tokens", {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded" },
      body: "name=laptop",
    });

    expect(response.status).toBe(403);
    expect(await tokenRows()).toEqual([]);
  });

  it(`refuses a token past ${MAX_API_TOKENS_PER_USER} active tokens of a user, and counts no revoked and no expired token`, async () => {
    for (let index = 0; index < MAX_API_TOKENS_PER_USER; index += 1) {
      await createToken(WRITER, `token ${index}`);
    }
    await createToken(READER, "another user");

    const refused = await harness.submit(WRITER, "/tokens", [["name", "one more"]]);
    expect(refused.status).toBe(409);
    expect(await refused.text()).toContain(`You have ${MAX_API_TOKENS_PER_USER} tokens that are not revoked and not expired.`);

    const [first] = await tokenRows();
    expect((await harness.submit(WRITER, `/tokens/${first?.id}/revoke`, [])).status).toBe(303);
    await createToken(WRITER, "after a revoke");

    harness.clock.now = new Date(harness.clock.now.getTime() + NINETY_DAYS);
    await createToken(WRITER, "after the expiry");
    expect((await tokenRows()).length).toBe(MAX_API_TOKENS_PER_USER + 3);
  });

  it("revokes a token of the user, shows it as revoked, and refuses it on the API at once", async () => {
    const token = await createToken(WRITER);
    const [row] = await tokenRows();
    harness.clock.now = new Date("2026-06-02T08:30:00.000Z");

    const response = await harness.submit(WRITER, `/tokens/${row?.id}/revoke`, []);
    const list = await (await harness.browse(WRITER, "/tokens")).text();

    expect([response.status, response.headers.get("Location")]).toEqual([303, "/tokens"]);
    expect((await tokenRows())[0]?.revoked_at).toBe("2026-06-02T08:30:00.000Z");
    expect(list).toContain('<span class="comment-badge state-revoked">revoked</span> 2026-06-02 08:30 UTC');
    expect(list).not.toContain(">Revoke</button>");
    expect((await read(`/api/v1/sets/${SET_KEY}`, token)).status).toBe(401);
  });

  it("does not revoke a token of another user, or a revoked token", async () => {
    await createToken(WRITER);
    const [row] = await tokenRows();

    const byAnother = await harness.submit(READER, `/tokens/${row?.id}/revoke`, []);
    expect(byAnother.status).toBe(404);
    expect((await tokenRows())[0]?.revoked_at).toBeNull();

    expect((await harness.submit(WRITER, `/tokens/${row?.id}/revoke`, [])).status).toBe(303);
    expect((await harness.submit(WRITER, `/tokens/${row?.id}/revoke`, [])).status).toBe(404);
  });

  it("shows an expired token as expired, with no revoke button", async () => {
    await createToken(WRITER);
    harness.clock.now = new Date(harness.clock.now.getTime() + NINETY_DAYS);

    const list = await (await harness.browse(WRITER, "/tokens")).text();

    expect(list).toContain('<span class="comment-badge state-expired">expired</span>');
    expect(list).not.toContain(">Revoke</button>");
  });
});

describe("the authentication of the read-only API", () => {
  beforeEach(postSetRound);

  it("refuses a request with no token, with a token of another form, or with a token that the service did not make", async () => {
    const answers = await Promise.all([
      read(`/api/v1/sets/${SET_KEY}`, null),
      read(`/api/v1/sets/${SET_KEY}`, "not-a-token"),
      read(`/api/v1/sets/${SET_KEY}`, `ocr_${"A".repeat(43)}`),
      harness.api("GET", `/api/v1/sets/${SET_KEY}`, harness.env.REVIEW_SERVICE_READ_TOKEN ?? ""),
    ]);

    expect(answers.map((answer) => answer.status)).toEqual([401, 401, 401, 401]);
    expect(answers.map((answer) => answer.headers.get("WWW-Authenticate"))).toEqual(["Bearer", "Bearer", "Bearer", "Bearer"]);
    expect(harness.github.requestsTo("GET", /\/teams\//)).toEqual([]);
  });

  it("refuses a token from the time of its expiry", async () => {
    const token = await createToken(WRITER);
    const createdAt = harness.clock.now.getTime();

    harness.clock.now = new Date(createdAt + NINETY_DAYS - 1);
    expect((await read(`/api/v1/sets/${SET_KEY}`, token)).status).toBe(200);
    harness.clock.now = new Date(createdAt + NINETY_DAYS);
    expect((await read(`/api/v1/sets/${SET_KEY}`, token)).status).toBe(401);
  });

  it("reads the teams on each request, with a token of the App for the permission members: read alone", async () => {
    const token = await createToken(WRITER);

    expect((await read(`/api/v1/sets/${SET_KEY}`, token)).status).toBe(200);
    expect(harness.github.installationTokens.at(-1)).toEqual({
      token: expect.any(String),
      repositories: null,
      permissions: { members: "read" },
    });
    expect(harness.github.requestsTo("GET", /^\/orgs\/Peppy-bot\/teams\/peppy-devs\/members\?per_page=100$/)).toHaveLength(1);
  });

  it("refuses the token of a user who leaves the teams at once, and accepts a member of peppy-super-admin alone", async () => {
    const token = await createToken(WRITER);
    harness.github.removeTeamMember("peppy-devs", WRITER.id);

    const refused = await read(`/api/v1/sets/${SET_KEY}`, token);
    expect(refused.status).toBe(403);
    expect(await refused.json()).toEqual({ error: "the owner of the token is not a member of the teams that can read the reviews" });

    harness.github.addTeamMember("peppy-super-admin", WRITER.id);
    expect((await read(`/api/v1/sets/${SET_KEY}`, token)).status).toBe(200);
  });

  it("compares the identifier of the user, not the login", async () => {
    const token = await createToken(WRITER);
    harness.github.removeTeamMember("peppy-devs", WRITER.id);
    harness.github.addTeamMember("peppy-devs", WRITER.id + 1);

    expect((await read(`/api/v1/sets/${SET_KEY}`, token)).status).toBe(403);
  });

  it("answers 502 when GitHub does not give the members of a team", async () => {
    const token = await createToken(WRITER);
    harness.github.failNext("GET", /\/teams\/peppy-devs\/members/, 500, 3);

    const response = await read(`/api/v1/sets/${SET_KEY}`, token);

    expect(response.status).toBe(502);
    expect((await tokenRows())[0]?.last_used_at).toBeNull();
  });

  it("records the time of the last use of a token that it accepts, and of no other", async () => {
    const token = await createToken(WRITER);
    harness.clock.now = new Date("2026-06-03T10:00:00.000Z");
    await read(`/api/v1/sets/${SET_KEY}`, token);
    harness.github.removeTeamMember("peppy-devs", WRITER.id);
    harness.clock.now = new Date("2026-06-04T10:00:00.000Z");
    await read(`/api/v1/sets/${SET_KEY}`, token);

    expect((await tokenRows())[0]?.last_used_at).toBe("2026-06-03T10:00:00.000Z");
    const list = await (await harness.browse(WRITER, "/tokens")).text();
    expect(list).toContain("<td>2026-06-03 10:00 UTC</td>");
  });

  it("takes GET requests alone, and answers 404 for a path that it does not have", async () => {
    const token = await createToken(WRITER);

    const post = await harness.fetch(`/api/v1/sets/${SET_KEY}`, { method: "POST", headers: { Authorization: `Bearer ${token}` } });
    const unknown = await read("/api/v1/findings", token);

    expect([post.status, post.headers.get("Allow")]).toEqual([405, "GET"]);
    expect(unknown.status).toBe(404);
  });

  it("gives each answer the security headers, and no cache", async () => {
    const token = await createToken(WRITER);

    for (const response of [await read(`/api/v1/sets/${SET_KEY}`, token), await read(`/api/v1/sets/${SET_KEY}`, null)]) {
      expect(response.headers.get("Content-Security-Policy")).toBe(CONTENT_SECURITY_POLICY);
      expect(response.headers.get("Cache-Control")).toBe("no-store");
    }
  });
});

describe("the sets of the read-only API", () => {
  let token: string;

  beforeEach(async () => {
    await postSetRound();
    token = await createToken(WRITER);
  });

  it("gives a set with its pull requests, the warnings of its newest round, and each finding", async () => {
    const response = await read(`/api/v1/sets/${SET_KEY}`, token);
    const [hubFinding, peppyFinding] = (await readContext(harness)).findings;

    expect(response.status).toBe(200);
    expect(response.headers.get("Content-Type")).toBe("application/json; charset=utf-8");
    expect(await response.json()).toEqual({
      key: SET_KEY,
      kind: "set",
      branch: "feat/gripper-force",
      url: `https://review.peppy.bot/sets/${SET_KEY}/`,
      round: 1,
      status: "completed",
      last_error: null,
      last_run_url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/100",
      open_findings: 2,
      pulls: [
        {
          repository: "nodes-hub",
          number: 7,
          in_set: true,
          head_sha: sha("b"),
          base_branch: "main",
          reviewed: true,
          status_state: "success",
          status_description: "The review of this head is complete.",
          github_state: "open",
          approved_sha: null,
        },
        {
          repository: "peppy",
          number: 12,
          in_set: true,
          head_sha: sha("a"),
          base_branch: "dev",
          reviewed: true,
          status_state: "success",
          status_description: "The review of this head is complete.",
          github_state: "open",
          approved_sha: null,
        },
      ],
      warnings: [{ place: "src/a.rs", kind: "parse", message: "A warning.", repository: "peppy", number: 12 }],
      findings: [
        {
          id: hubFinding?.id,
          url: `https://review.peppy.bot/sets/${SET_KEY}/#finding-${hubFinding?.id}`,
          state: "open",
          repository: "nodes-hub",
          pr_number: 7,
          path: "src/a.rs",
          start_line: 2,
          end_line: 3,
          original_commit: sha("b"),
          severity: "low",
          category: "bug",
          title: "Second",
          body: "Text of the finding.",
          suggestion: null,
          excerpt: null,
          first_round: 1,
          last_round: 1,
          marked_by: null,
          mark_reason: null,
        },
        {
          id: peppyFinding?.id,
          url: `https://review.peppy.bot/sets/${SET_KEY}/#finding-${peppyFinding?.id}`,
          state: "open",
          repository: "peppy",
          pr_number: 12,
          path: "src/a.rs",
          start_line: 2,
          end_line: 3,
          original_commit: sha("a"),
          severity: "high",
          category: "bug",
          title: "Short title",
          body: "Text of the finding.",
          suggestion: { lines: ["    c()"] },
          excerpt: { start_line: 1, lines: ["fn a() {", "    b()"] },
          first_round: 1,
          last_round: 1,
          marked_by: null,
          mark_reason: null,
        },
      ],
    });
  });

  it("selects the open findings with the query findings=open, and refuses another selection", async () => {
    const [hubFinding] = (await readContext(harness)).findings;
    harness.github.setPermission("nodes-hub", WRITER.login, "write");
    const mark = await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${hubFinding?.id}/mark`, [["reason", "Intended."]]);
    expect(mark.status).toBe(303);

    const all = (await (await read(`/api/v1/sets/${SET_KEY}`, token)).json()) as { open_findings: number; findings: { state: string; marked_by: string | null; mark_reason: string | null }[] };
    const open = (await (await read(`/api/v1/sets/${SET_KEY}?findings=open`, token)).json()) as { open_findings: number; findings: { state: string }[] };
    const refused = await read(`/api/v1/sets/${SET_KEY}?findings=closed`, token);

    expect(all.open_findings).toBe(1);
    expect(all.findings.map((finding) => [finding.state, finding.marked_by, finding.mark_reason])).toEqual([
      ["will_not_fix", WRITER.login, "Intended."],
      ["open", null, null],
    ]);
    expect(open.open_findings).toBe(1);
    expect(open.findings.map((finding) => finding.state)).toEqual(["open"]);
    expect(refused.status).toBe(400);
    expect(await refused.json()).toEqual({ error: "the query findings must be open or all" });
  });

  it("gives the Markdown of the set for Accept: text/markdown", async () => {
    const view = await readSetView(env.DB, SET_KEY);
    if (view === null) {
      throw new Error("The store holds no set.");
    }

    const all = await read(`/api/v1/sets/${SET_KEY}`, token, "text/markdown");
    const open = await read(`/api/v1/sets/${SET_KEY}?findings=open`, token, "text/plain;q=0.5, text/markdown");

    expect(all.headers.get("Content-Type")).toBe("text/markdown; charset=utf-8");
    expect(await all.text()).toBe(setMarkdown(view, "all"));
    expect(await open.text()).toBe(setMarkdown(view, "open"));
  });

  it("refuses a key that is not canonical, and answers 404 for a set that it does not hold", async () => {
    const notCanonical = await read("/api/v1/sets/Set-X", token);
    const absent = await read("/api/v1/sets/set-000000000000", token);

    expect(notCanonical.status).toBe(400);
    expect(absent.status).toBe(404);
    expect(await absent.json()).toEqual({ error: "the service holds no such set" });
  });
});

describe("the set of a pull request in the read-only API", () => {
  let token: string;

  beforeEach(async () => {
    token = await createToken(WRITER);
  });

  async function keyOf(repository: string, number: number): Promise<unknown> {
    const response = await read(`/api/v1/pulls/${repository}/${number}`, token);
    return response.status === 200 ? ((await response.json()) as { key: string }).key : response.status;
  }

  it("gives the set whose newest round holds the pull request", async () => {
    await postSetRound();

    expect(await keyOf("peppy", 12)).toBe(SET_KEY);
    expect(await keyOf("nodes-hub", 7)).toBe(SET_KEY);
  });

  it("answers 404 for a pull request with no review and for a repository that the service does not review", async () => {
    await postSetRound();

    const absent = await read("/api/v1/pulls/peppy/13", token);
    const unknown = await read("/api/v1/pulls/linux/1", token);

    expect([absent.status, await absent.json()]).toEqual([404, { error: "the service holds no review of this pull request" }]);
    expect([unknown.status, await unknown.json()]).toEqual([404, { error: "the service reviews no repository of this name" }]);
  });

  it("gives the set that the pull request joined, also after a change of a finding of the set that it was in before", async () => {
    harness.github.setPermission("peppy", WRITER.login, "write");
    await harness.postRound(pullRound({ run: 1, pulls: [{ repository: "peppy", number: 12, head: sha("a") }], findings: [{ repository: "peppy", number: 12 }] }));
    const [aloneFinding] = (await readContext(harness, keyOfPull("peppy", 12))).findings;
    expect(await keyOf("peppy", 12)).toBe(keyOfPull("peppy", 12));

    harness.clock.now = new Date("2026-06-01T13:00:00.000Z");
    await postSetRound();
    expect(await keyOf("peppy", 12)).toBe(SET_KEY);

    harness.clock.now = new Date("2026-06-01T14:00:00.000Z");
    const mark = await harness.submit(WRITER, `/sets/${keyOfPull("peppy", 12)}/findings/${aloneFinding?.id}/mark`, [["reason", "Old set."]]);
    expect(mark.status).toBe(303);
    expect(await keyOf("peppy", 12)).toBe(SET_KEY);
  });

  it("gives a set whose newest report is a failed report that names the pull request", async () => {
    await harness.postFailed(failedReport({ pulls: [{ repository: "peppy", number: 12 }] }));

    const response = await read("/api/v1/pulls/peppy/12", token);
    const body = (await response.json()) as { key: string; round: number; status: string; last_error: string; pulls: unknown[] };

    expect([body.key, body.round, body.status, body.last_error]).toEqual([SET_KEY, 0, "failed", "The Claude login is at its usage limit."]);
    expect(body.pulls).toHaveLength(1);
  });

  it("finds the sets of a pull request by an index, with no scan of the table", async () => {
    const { results } = await env.DB.prepare(
      "EXPLAIN QUERY PLAN SELECT set_key FROM set_pull_requests WHERE repository = ?1 AND number = ?2",
    )
      .bind("peppy", 12)
      .all<{ detail: string }>();

    expect(results.map((row) => row.detail)).toEqual([
      "SEARCH set_pull_requests USING INDEX set_pull_requests_by_pull (repository=? AND number=?)",
    ]);
  });
});

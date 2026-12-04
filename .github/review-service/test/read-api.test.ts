import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { CONTENT_SECURITY_POLICY } from "../src/http";
import { keyOfPull } from "../src/keys";
import { setMarkdown } from "../src/markdown";
import { readSetView } from "../src/store";
import type { FakeUser } from "./fake-github";
import {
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

// A token of the login of `gh` of the writer.
const WRITER_TOKEN = "gho_token_of_the_writer";
const PEPPY_DEVS = { slug: "peppy-devs", organization: "Peppy-bot" };

let harness: Harness;
let writer: FakeUser;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
  harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
  harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
  writer = { ...WRITER, teams: [PEPPY_DEVS] };
  harness.github.addUserToken(WRITER_TOKEN, writer);
  harness.github.setPermission("peppy", WRITER.login, "write");
});

function read(path: string, token: string | null, accept?: string): Promise<Response> {
  return harness.fetch(path, {
    headers: {
      ...(token === null ? {} : { Authorization: `Bearer ${token}` }),
      ...(accept === undefined ? {} : { Accept: accept }),
    },
  });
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

describe("the authentication of the read-only API", () => {
  beforeEach(postSetRound);

  it("refuses a request with no token, or with a text that is not a GitHub token of a user, and sends no such text to GitHub", async () => {
    const answers = await Promise.all([
      read(`/api/v1/sets/${SET_KEY}`, null),
      read(`/api/v1/sets/${SET_KEY}`, "not-a-token"),
      read(`/api/v1/sets/${SET_KEY}`, "ghs_installation_1"),
      read(`/api/v1/sets/${SET_KEY}`, `gho_${"a".repeat(252)}`),
      read(`/api/v1/sets/${SET_KEY}`, "gho_token with a space"),
      harness.api("GET", `/api/v1/sets/${SET_KEY}`, harness.env.REVIEW_SERVICE_READ_TOKEN ?? ""),
    ]);

    expect(answers.map((answer) => answer.status)).toEqual([401, 401, 401, 401, 401, 401]);
    expect(answers.map((answer) => answer.headers.get("WWW-Authenticate"))).toEqual(Array(6).fill("Bearer"));
    expect(await answers[0]?.json()).toEqual({
      error: "the request needs the header Authorization: Bearer <a GitHub token of a user>",
    });
    expect(harness.github.requestsTo("GET", /^\/user/)).toEqual([]);
  });

  it("accepts a token of the longest length that GitHub makes", async () => {
    const token = `gho_${"a".repeat(251)}`;
    harness.github.addUserToken(token, writer);

    expect((await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN)).status).toBe(200);
  });

  it("refuses a token that GitHub does not accept", async () => {
    const response = await read(`/api/v1/sets/${SET_KEY}`, "gho_token_that_github_does_not_know");

    expect([response.status, response.headers.get("WWW-Authenticate")]).toEqual([401, "Bearer"]);
    expect(await response.json()).toEqual({ error: "GitHub does not accept the token as the token of a user" });
    expect(harness.github.requestsTo("GET", /\/commits\?/)).toEqual([]);
  });

  it("reads the teams and the code of each repository of the set with the token of the request on each request, and makes no token of the App", async () => {
    const appTokens = harness.github.installationTokens.length;

    expect((await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN)).status).toBe(200);
    expect((await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN)).status).toBe(200);

    const teams = harness.github.requestsTo("GET", /^\/user\/teams\?/);
    const code = harness.github.requestsTo("GET", /^\/repos\/Peppy-bot\/[^/]+\/commits\?per_page=1$/);
    expect(teams).toHaveLength(2);
    expect(code.map((call) => call.target).sort()).toEqual([
      "/repos/Peppy-bot/nodes-hub/commits?per_page=1",
      "/repos/Peppy-bot/nodes-hub/commits?per_page=1",
      "/repos/Peppy-bot/peppy/commits?per_page=1",
      "/repos/Peppy-bot/peppy/commits?per_page=1",
    ]);
    expect([...teams, ...code].map((call) => call.authorization)).toEqual(Array(6).fill(`Bearer ${WRITER_TOKEN}`));
    expect(harness.github.requestsTo("GET", /^\/user$/)).toEqual([]);
    expect(harness.github.installationTokens).toHaveLength(appTokens);
  });

  it("refuses a token that cannot read the code of a repository of the set, and gives none of its findings", async () => {
    writer.readableRepositories = ["peppy"];

    const set = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN, "text/markdown");
    const pull = await read("/api/v1/pulls/peppy/12", WRITER_TOKEN);

    for (const response of [set, pull]) {
      expect(response.status).toBe(403);
      expect(await response.json()).toEqual({
        error: "the token cannot read the code of nodes-hub, which the findings of the set hold",
      });
    }
    writer.readableRepositories = ["peppy", "nodes-hub"];
    expect((await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN)).status).toBe(200);
  });

  it("refuses a token whose permissions do not include the contents of a repository of the set", async () => {
    harness.github.failNext("GET", /^\/repos\/Peppy-bot\/peppy\/commits\?/, 403, 1, '{"message":"Resource not accessible by personal access token"}');

    const response = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN);

    expect([response.status, await response.json()]).toEqual([
      403,
      { error: "the token cannot read the code of peppy, which the findings of the set hold" },
    ]);
  });

  it("refuses the user who leaves the teams at once, and accepts a member of peppy-super-admin alone", async () => {
    writer.teams = [];

    const refused = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN);
    expect(refused.status).toBe(403);
    expect(await refused.json()).toEqual({ error: "the user of the token is not a member of peppy-devs or peppy-super-admin" });

    writer.teams = [{ slug: "peppy-super-admin", organization: "Peppy-bot" }];
    expect((await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN)).status).toBe(200);
  });

  it("counts no other team of the organization, and no team of the same name in another organization", async () => {
    writer.teams = [
      { slug: "peppy-devs", organization: "Other-org" },
      { slug: "peppy-users", organization: "Peppy-bot" },
    ];

    expect((await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN)).status).toBe(403);
  });

  it("refuses a token that cannot read the teams of its user", async () => {
    harness.github.failNext("GET", /^\/user\/teams\?/, 403);

    const response = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN);

    expect(response.status).toBe(403);
    expect(await response.json()).toEqual({
      error: "the token cannot read the teams of its user: a classic token needs the scope read:org",
    });
  });

  it("refuses a token that GitHub stops to accept before the read of the code", async () => {
    harness.github.failNext("GET", /\/commits\?/, 401);

    const response = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN);

    expect([response.status, response.headers.get("WWW-Authenticate")]).toEqual([401, "Bearer"]);
  });

  it("answers 503 when GitHub refuses a call for the rate limit of the token, and does not blame the token", async () => {
    const rateLimits: [RegExp, number, Record<string, string>][] = [
      [/^\/user\/teams\?/, 403, { "x-ratelimit-remaining": "0" }],
      [/^\/user\/teams\?/, 429, {}],
      [/\/commits\?/, 403, { "retry-after": "60" }],
    ];
    for (const [pattern, status, headers] of rateLimits) {
      harness.github.failNext("GET", pattern, status, 1, '{"message":"API rate limit exceeded"}', headers);

      const response = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN);

      expect([response.status, await response.json()]).toEqual([
        503,
        { error: "GitHub refuses more requests of the token now (its rate limit): try again later" },
      ]);
    }
  });

  it("answers 502 when GitHub does not give the teams or the access to a repository", async () => {
    harness.github.failNext("GET", /^\/user\/teams\?/, 500, 3);
    const noTeams = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN);
    harness.github.failNext("GET", /^\/repos\/Peppy-bot\/peppy\/commits\?/, 500, 3);
    const noAccess = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN);

    expect([noTeams.status, await noTeams.json()]).toEqual([502, { error: "GitHub did not give the teams of the user of the token" }]);
    expect([noAccess.status, await noAccess.json()]).toEqual([502, { error: "GitHub did not give the access of the token to peppy" }]);
  });

  it("takes GET requests alone, and answers 404 for a path that it does not have", async () => {
    const post = await harness.fetch(`/api/v1/sets/${SET_KEY}`, { method: "POST", headers: { Authorization: `Bearer ${WRITER_TOKEN}` } });
    const unknown = await read("/api/v1/findings", WRITER_TOKEN);

    expect([post.status, post.headers.get("Allow")]).toEqual([405, "GET"]);
    expect(unknown.status).toBe(404);
    expect(harness.github.requestsTo("GET", /^\/user/)).toEqual([]);
  });

  it("gives each answer the security headers, and no cache", async () => {
    for (const response of [await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN), await read(`/api/v1/sets/${SET_KEY}`, null)]) {
      expect(response.headers.get("Content-Security-Policy")).toBe(CONTENT_SECURITY_POLICY);
      expect(response.headers.get("Cache-Control")).toBe("no-store");
    }
  });
});

describe("the sets of the read-only API", () => {
  beforeEach(postSetRound);

  it("gives a set with its pull requests, the warnings of its newest round, and each finding", async () => {
    const response = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN);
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

    const all = (await (await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN)).json()) as { open_findings: number; findings: { state: string; marked_by: string | null; mark_reason: string | null }[] };
    const open = (await (await read(`/api/v1/sets/${SET_KEY}?findings=open`, WRITER_TOKEN)).json()) as { open_findings: number; findings: { state: string }[] };
    const refused = await read(`/api/v1/sets/${SET_KEY}?findings=closed`, WRITER_TOKEN);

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

    const all = await read(`/api/v1/sets/${SET_KEY}`, WRITER_TOKEN, "text/markdown");
    const open = await read(`/api/v1/sets/${SET_KEY}?findings=open`, WRITER_TOKEN, "text/plain;q=0.5, text/markdown");

    expect(all.headers.get("Content-Type")).toBe("text/markdown; charset=utf-8");
    expect(await all.text()).toBe(setMarkdown(view, "all"));
    expect(await open.text()).toBe(setMarkdown(view, "open"));
  });

  it("refuses a key that is not canonical, and answers 404 for a set that it does not hold", async () => {
    const notCanonical = await read("/api/v1/sets/Set-X", WRITER_TOKEN);
    const absent = await read("/api/v1/sets/set-000000000000", WRITER_TOKEN);

    expect(notCanonical.status).toBe(400);
    expect(absent.status).toBe(404);
    expect(await absent.json()).toEqual({ error: "the service holds no such set" });
  });
});

describe("the set of a pull request in the read-only API", () => {
  async function keyOf(repository: string, number: number): Promise<unknown> {
    const response = await read(`/api/v1/pulls/${repository}/${number}`, WRITER_TOKEN);
    return response.status === 200 ? ((await response.json()) as { key: string }).key : response.status;
  }

  it("gives the set whose newest round holds the pull request", async () => {
    await postSetRound();

    expect(await keyOf("peppy", 12)).toBe(SET_KEY);
    expect(await keyOf("nodes-hub", 7)).toBe(SET_KEY);
  });

  it("answers 404 for a pull request with no review and for a repository that the service does not review", async () => {
    await postSetRound();

    const absent = await read("/api/v1/pulls/peppy/13", WRITER_TOKEN);
    const unknown = await read("/api/v1/pulls/linux/1", WRITER_TOKEN);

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

    const response = await read("/api/v1/pulls/peppy/12", WRITER_TOKEN);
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

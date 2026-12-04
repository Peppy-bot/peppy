import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { STATE_REFRESH_LIMIT } from "../src/constants";
import { GITHUB_CALL_ATTEMPTS } from "../src/github";
import { retentionCutoff } from "../src/scheduled";
import { readSet } from "../src/store";
import { SET_KEY, createHarness, pullRound, readContext, resetStore, setRound, sha, type Harness } from "./harness";

let harness: Harness;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
});

async function count(table: string): Promise<number> {
  const row = await env.DB.prepare(`SELECT COUNT(*) AS count FROM ${table}`).first<{ count: number }>();
  return row?.count ?? -1;
}

describe("the retention of the sets", () => {
  beforeEach(async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
    harness.github.addPull({ repository: "infraops", number: 3, head: sha("b") });
    harness.github.setPermission("peppy", "writer", "write");
    harness.clock.now = new Date("2026-01-01T03:00:00.000Z");
    await harness.postRound(
      setRound({ run: 1, pulls: [{ repository: "peppy", number: 12, head: sha("a") }], findings: [{ repository: "peppy", number: 12 }] }),
    );
    const [finding] = (await readContext(harness)).findings;
    await harness.submit({ login: "writer", id: 1 }, `/sets/${SET_KEY}/findings/${finding?.id}/mark`, [["reason", "Intended."]]);
    harness.clock.now = new Date("2026-03-01T03:00:00.000Z");
    await harness.postRound(pullRound({ run: 2, pulls: [{ repository: "infraops", number: 3, head: sha("b") }], findings: [{ repository: "infraops", number: 3 }] }));
  });

  it("finds the events of a finding by an index, so that the delete of a finding does not read each event", async () => {
    const { results } = await env.DB.prepare("EXPLAIN QUERY PLAN SELECT id FROM finding_events WHERE finding_id = ?1")
      .bind("f_aaaaaaaaaaaaaaaaaaaa")
      .all<{ detail: string }>();

    expect(results.map((row) => row.detail)).toEqual([
      "SEARCH finding_events USING COVERING INDEX finding_events_by_finding (finding_id=?)",
    ]);
  });

  it("counts 180 days back from the scheduled time", () => {
    expect(retentionCutoff(new Date("2026-06-30T03:00:00.000Z"))).toBe("2026-01-01T03:00:00.000Z");
  });

  it("keeps a set whose last round is 180 days before the scheduled time", async () => {
    await harness.runSchedule("2026-06-30T03:00:00.000Z");

    expect(await readSet(env.DB, SET_KEY)).not.toBeNull();
    expect(await count("sets")).toBe(2);
  });

  it("deletes a set whose last round is more than 180 days before the scheduled time, with each row that refers to it", async () => {
    expect([await count("set_pull_requests"), await count("rounds"), await count("findings"), await count("finding_events")]).toEqual([2, 2, 2, 1]);

    await harness.runSchedule("2026-06-30T03:00:00.001Z");

    expect(await readSet(env.DB, SET_KEY)).toBeNull();
    expect([await count("sets"), await count("set_pull_requests"), await count("rounds"), await count("findings"), await count("finding_events")]).toEqual([1, 1, 1, 1, 0]);
    expect((await readContext(harness, "pull-infraops-3")).round).toBe(1);
  });

  it("uses the scheduled time, and not the clock, for the retention", async () => {
    harness.clock.now = new Date("2030-01-01T00:00:00.000Z");

    await harness.runSchedule("2026-06-30T03:00:00.000Z");

    expect(await count("sets")).toBe(2);
  });

  it("keeps a set whose newest round is new, also when its first round is old", async () => {
    harness.clock.now = new Date("2026-06-29T03:00:00.000Z");
    await harness.postRound(setRound({ run: 3, pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));

    await harness.runSchedule("2026-12-01T03:00:00.000Z");

    expect(await readSet(env.DB, SET_KEY)).not.toBeNull();
    expect(await readSet(env.DB, (await readContext(harness, "pull-infraops-3")).key as typeof SET_KEY)).toBeNull();
  });

  it("deletes a set with no round 180 days after its last report", async () => {
    await resetStore();
    harness.clock.now = new Date("2026-01-01T03:00:00.000Z");
    await harness.postFailed({
      key: SET_KEY,
      kind: "set",
      branch: "feat/gripper-force",
      run: { id: 9, attempt: 1, url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/9" },
      error: "The runner was lost.",
      pulls: [{ repository: "peppy", number: 12 }],
    });

    await harness.runSchedule("2026-06-30T03:00:00.000Z");
    expect(await count("sets")).toBe(1);
    await harness.runSchedule("2026-06-30T03:00:00.001Z");
    expect(await count("sets")).toBe(0);
  });
});

describe("the retention of the API tokens", () => {
  async function tokenNames(): Promise<string[]> {
    const { results } = await env.DB.prepare("SELECT name FROM api_tokens ORDER BY id").all<{ name: string }>();
    return results.map((row) => row.name);
  }

  async function createToken(name: string, createdAt: string): Promise<void> {
    harness.clock.now = new Date(createdAt);
    const response = await harness.submit({ login: "writer", id: 1 }, "/tokens", [["name", name]]);
    expect(response.status).toBe(201);
  }

  it("deletes each token that expired at the scheduled time, revoked or not, and keeps the others", async () => {
    await createToken("expired", "2026-01-01T03:00:00.000Z");
    await createToken("revoked and expired", "2026-01-01T03:00:00.000Z");
    await createToken("revoked", "2026-03-01T03:00:00.000Z");
    await createToken("active", "2026-03-01T03:00:01.000Z");
    const { results } = await env.DB.prepare("SELECT id FROM api_tokens WHERE name LIKE 'revoked%'").all<{ id: number }>();
    for (const { id } of results) {
      expect((await harness.submit({ login: "writer", id: 1 }, `/tokens/${id}/revoke`, [])).status).toBe(303);
    }
    harness.clock.now = new Date("2031-01-01T00:00:00.000Z");

    await harness.runSchedule("2026-05-30T02:59:59.999Z");

    expect(await tokenNames()).toEqual(["revoked", "active"]);

    await harness.runSchedule("2026-05-30T03:00:00.000Z");

    expect(await tokenNames()).toEqual(["active"]);
  });
});

describe("the refresh of the states of the pull requests", () => {
  async function storedStates(): Promise<Record<string, string>> {
    const { results } = await env.DB.prepare("SELECT repository, number, github_state FROM set_pull_requests ORDER BY number").all<{
      repository: string;
      number: number;
      github_state: string;
    }>();
    return Object.fromEntries(results.map((row) => [`${row.repository}#${row.number}`, row.github_state]));
  }

  it("records a pull request that was merged or closed after its last round", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
    harness.github.addPull({ repository: "infraops", number: 3, head: sha("c") });
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }, { repository: "nodes-hub", number: 7, head: sha("b") }] }));
    await harness.postRound(pullRound({ pulls: [{ repository: "infraops", number: 3, head: sha("c") }] }));
    Object.assign(harness.github.pull("peppy", 12), { state: "closed", merged: true });
    harness.github.pull("infraops", 3).state = "closed";
    harness.github.requests.length = 0;
    harness.github.installationTokens.length = 0;

    await harness.runSchedule("2026-06-02T03:00:00.000Z");

    expect(await storedStates()).toEqual({ "infraops#3": "closed", "nodes-hub#7": "open", "peppy#12": "merged" });
    expect(harness.github.installationTokens).toEqual([
      { token: "ghs_installation_1", repositories: ["infraops", "nodes-hub", "peppy"], permissions: { pull_requests: "read" } },
    ]);
    expect(harness.github.requestsTo("POST", /\/repos\//)).toEqual([]);
  });

  it("reads no pull request that the service holds as closed or merged, and calls GitHub for nothing when none is open", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: sha("a"), state: "closed" });
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));
    harness.github.requests.length = 0;

    await harness.runSchedule("2026-06-02T03:00:00.000Z");

    expect(harness.github.requests).toEqual([]);
  });

  it("reads the pull requests of a set with no round, and not a pull request that left its set", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
    harness.github.addPull({ repository: "platform", number: 9, head: sha("c") });
    await harness.postRound(setRound({ run: 1, pulls: [{ repository: "peppy", number: 12, head: sha("a") }, { repository: "nodes-hub", number: 7, head: sha("b") }] }));
    await harness.postRound(setRound({ run: 2, pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));
    await harness.postFailed({
      key: "pull-platform-9",
      kind: "pull",
      branch: null,
      run: { id: 3, attempt: 1, url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/3" },
      error: "The runner was lost.",
      pulls: [{ repository: "platform", number: 9 }],
    });
    harness.github.pull("platform", 9).state = "closed";
    harness.github.requests.length = 0;

    await harness.runSchedule("2026-06-02T03:00:00.000Z");

    expect(harness.github.requestsTo("GET", /\/pulls\/\d+$/).map((request) => request.target).sort()).toEqual([
      "/repos/Peppy-bot/peppy/pulls/12",
      "/repos/Peppy-bot/platform/pulls/9",
    ]);
    expect((await storedStates())["platform#9"]).toBe("closed");
  });

  // Stores more open pull requests than one run reads. GitHub holds each of
  // them as closed. The pull requests 1 to 5 were checked last, and the
  // others were never checked.
  async function storeMorePullsThanOneRunReads(): Promise<void> {
    const statements = [
      env.DB.prepare(
        `INSERT INTO sets (key, kind, latest_round_number, status, last_run_url, report_revision, created_at, updated_at, last_round_at)
         VALUES ('pull-landing-page-1', 'pull', 1, 'completed', 'u', 1, '2026-06-01T00:00:00.000Z', '2026-06-01T00:00:00.000Z', '2026-06-01T00:00:00.000Z')`,
      ),
    ];
    for (let number = 1; number <= STATE_REFRESH_LIMIT + 5; number += 1) {
      harness.github.addPull({ repository: "landing-page", number, head: sha("a"), state: "closed" });
      const checkedAt = number <= 5 ? "2026-06-01T02:00:00.000Z" : null;
      statements.push(
        env.DB.prepare(
          "INSERT INTO set_pull_requests (set_key, repository, number, in_set, github_state, state_checked_at) VALUES ('pull-landing-page-1', 'landing-page', ?1, 1, 'open', ?2)",
        ).bind(number, checkedAt),
      );
    }
    await env.DB.batch(statements);
  }

  it("reads a bounded number of pull requests in one run, the least recently checked first", async () => {
    await storeMorePullsThanOneRunReads();

    await harness.runSchedule("2026-06-02T03:00:00.000Z");

    const reads = harness.github.requestsTo("GET", /\/pulls\/\d+$/);
    expect(reads).toHaveLength(STATE_REFRESH_LIMIT);
    expect(harness.github.requests).toHaveLength(STATE_REFRESH_LIMIT + 2);
    expect(reads.some((request) => /\/pulls\/[1-5]$/.test(request.target))).toBe(false);
    const stillOpen = await env.DB.prepare("SELECT number FROM set_pull_requests WHERE github_state = 'open' ORDER BY number").all<{ number: number }>();
    expect(stillOpen.results.map((row) => row.number)).toEqual([1, 2, 3, 4, 5]);

    harness.github.requests.length = 0;
    await harness.runSchedule("2026-06-03T03:00:00.000Z");

    expect(harness.github.requestsTo("GET", /\/pulls\/\d+$/)).toHaveLength(5);
    expect(await count("set_pull_requests WHERE github_state = 'open'")).toBe(0);
  });

  it("stays below the limit of 1000 subrequests of one invocation when GitHub fails each call", async () => {
    await storeMorePullsThanOneRunReads();
    harness.github.failNext("GET", /\/orgs\/Peppy-bot\/installation$/, 502, GITHUB_CALL_ATTEMPTS - 1);
    harness.github.failNext("GET", /\/pulls\/\d+$/, 502, Number.MAX_SAFE_INTEGER);

    await harness.runSchedule("2026-06-02T03:00:00.000Z");

    expect(harness.github.requestsTo("GET", /\/pulls\/\d+$/)).toHaveLength(STATE_REFRESH_LIMIT * GITHUB_CALL_ATTEMPTS);
    expect(harness.github.requests.length).toBeLessThan(1000);
    expect(await count("set_pull_requests WHERE github_state = 'open'")).toBe(STATE_REFRESH_LIMIT + 5);
  });

  it("keeps the state and moves on when GitHub does not answer for one pull request", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }, { repository: "nodes-hub", number: 7, head: sha("b") }] }));
    harness.github.pull("peppy", 12).state = "closed";
    harness.github.pull("nodes-hub", 7).state = "closed";
    harness.github.failNext("GET", /\/repos\/Peppy-bot\/peppy\/pulls\/12$/, 500, GITHUB_CALL_ATTEMPTS);
    harness.clock.now = new Date("2026-06-02T03:00:05.000Z");

    await harness.runSchedule("2026-06-02T03:00:00.000Z");

    expect(await storedStates()).toEqual({ "nodes-hub#7": "closed", "peppy#12": "open" });
    const checked = await env.DB.prepare("SELECT state_checked_at FROM set_pull_requests WHERE repository = 'peppy'").first<{ state_checked_at: string }>();
    expect(checked?.state_checked_at).toBe("2026-06-02T03:00:05.000Z");
  });
});

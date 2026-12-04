import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { MAX_WEBHOOK_BYTES } from "../src/constants";
import { parseConfig } from "../src/env";
import { GITHUB_CALL_ATTEMPTS } from "../src/github";
import { keyOfPull } from "../src/keys";
import { recordPullObservation, recordPullState, recordPullStateChecks } from "../src/store";
import { WEBHOOK_PATH } from "../src/webhook";
import {
  SET_KEY,
  WEBHOOK_SECRET,
  WRITER,
  createHarness,
  githubSignature,
  pullRound,
  resetStore,
  setRound,
  sha,
  type Harness,
} from "./harness";

// A token of the login of `gh` of the writer.
const WRITER_TOKEN = "gho_token_of_the_writer";

let harness: Harness;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
  harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
  harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
  harness.github.setPermission("peppy", WRITER.login, "write");
  harness.github.addUserToken(WRITER_TOKEN, { ...WRITER, teams: [{ slug: "peppy-devs", organization: "Peppy-bot" }] });
  const response = await harness.postRound(
    setRound({
      pulls: [
        { repository: "peppy", number: 12, head: sha("a") },
        { repository: "nodes-hub", number: 7, head: sha("b") },
      ],
      findings: [{ repository: "peppy", number: 12, suggestion: { lines: ["fixed"] } }],
    }),
  );
  expect(response.status).toBe(201);
  harness.github.requests.length = 0;
  harness.github.installationTokens.length = 0;
});

// The body of an event of a pull request, with the fields that GitHub sends
// and that the service reads.
function pullEvent(action: string, pull: { repository?: string; number?: number; owner?: string } = {}): Record<string, unknown> {
  const repository = pull.repository ?? "peppy";
  const owner = pull.owner ?? "Peppy-bot";
  return {
    action,
    number: pull.number ?? 12,
    pull_request: { number: pull.number ?? 12, state: "closed", merged: true, title: "A title" },
    repository: { name: repository, full_name: `${owner}/${repository}`, owner: { login: owner } },
    sender: { login: "author" },
  };
}

async function storedStates(): Promise<Record<string, string>> {
  const { results } = await env.DB.prepare(
    "SELECT set_key, repository, number, github_state FROM set_pull_requests ORDER BY set_key, repository, number",
  ).all<{ set_key: string; repository: string; number: number; github_state: string }>();
  return Object.fromEntries(results.map((row) => [`${row.set_key} ${row.repository}#${row.number}`, row.github_state]));
}

function merge(repository: string, number: number): void {
  Object.assign(harness.github.pull(repository, number), { state: "closed", merged: true });
}

async function storedChecks(): Promise<Record<string, string>> {
  const { results } = await env.DB.prepare(
    "SELECT repository, number, state_checked_at FROM set_pull_requests WHERE set_key = ?1 ORDER BY repository, number",
  )
    .bind(SET_KEY)
    .all<{ repository: string; number: number; state_checked_at: string }>();
  return Object.fromEntries(results.map((row) => [`${row.repository}#${row.number}`, row.state_checked_at]));
}

describe("the events of the App", () => {
  it("records the merge of a pull request at once: the set page and the read-only API show it merged", async () => {
    const before = await (await harness.browse(WRITER, `/sets/${SET_KEY}/`)).text();
    expect(before).toContain('id="apply-peppy-12"');
    merge("peppy", 12);
    harness.clock.now = new Date("2026-06-01T12:30:00.000Z");

    const response = await harness.deliver("pull_request", pullEvent("closed"));

    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({ result: "recorded", state: "merged", sets: 1 });
    expect(await storedStates()).toEqual({ [`${SET_KEY} nodes-hub#7`]: "open", [`${SET_KEY} peppy#12`]: "merged" });
    const page = await (await harness.browse(WRITER, `/sets/${SET_KEY}/`)).text();
    expect(page).toContain("<td>merged</td>");
    expect(page).not.toContain('id="apply-peppy-12"');
    expect(page).toContain("The suggestions of this pull request cannot be applied. The pull request is not open.");
    const answer = (await (
      await harness.fetch("/api/v1/pulls/peppy/12", { headers: { Authorization: `Bearer ${WRITER_TOKEN}` } })
    ).json()) as { pulls: { repository: string; number: number; github_state: string }[] };
    expect(answer.pulls).toContainEqual(expect.objectContaining({ repository: "peppy", number: 12, github_state: "merged" }));
    const checkedAt = await env.DB.prepare("SELECT state_checked_at FROM set_pull_requests WHERE repository = 'peppy'").first<{
      state_checked_at: string;
    }>();
    expect(checkedAt?.state_checked_at).toBe("2026-06-01T12:30:00.000Z");
  });

  it("reads the pull request with a token for its repository alone, that reads pull requests and changes nothing", async () => {
    merge("peppy", 12);

    await harness.deliver("pull_request", pullEvent("closed"));

    expect(harness.github.installationTokens).toEqual([
      { token: "ghs_installation_1", repositories: ["peppy"], permissions: { pull_requests: "read" } },
    ]);
    expect(harness.github.requestsTo("GET", /\/repos\//).map((request) => request.target)).toEqual(["/repos/Peppy-bot/peppy/pulls/12"]);
    expect(harness.github.requests.filter((request) => request.method !== "GET" && !request.target.includes("/access_tokens"))).toEqual([]);
  });

  it("records a close with no merge, and a reopen", async () => {
    harness.github.pull("peppy", 12).state = "closed";
    expect(await (await harness.deliver("pull_request", pullEvent("closed"))).json()).toMatchObject({ state: "closed" });
    expect((await storedStates())[`${SET_KEY} peppy#12`]).toBe("closed");

    harness.github.pull("peppy", 12).state = "open";
    expect(await (await harness.deliver("pull_request", pullEvent("reopened"))).json()).toMatchObject({ state: "open" });
    expect((await storedStates())[`${SET_KEY} peppy#12`]).toBe("open");
  });

  it("records the live state of the pull request, not the state of the event, which can arrive after a later event", async () => {
    const response = await harness.deliver("pull_request", pullEvent("closed"));

    expect(await response.json()).toEqual({ result: "recorded", state: "open", sets: 1 });
    expect((await storedStates())[`${SET_KEY} peppy#12`]).toBe("open");
  });

  it("records the state in each set that holds the pull request", async () => {
    await harness.postRound(pullRound({ run: 2, pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));
    merge("peppy", 12);

    const response = await harness.deliver("pull_request", pullEvent("closed"));

    expect(await response.json()).toEqual({ result: "recorded", state: "merged", sets: 2 });
    expect(await storedStates()).toEqual({
      [`${keyOfPull("peppy", 12)} peppy#12`]: "merged",
      [`${SET_KEY} nodes-hub#7`]: "open",
      [`${SET_KEY} peppy#12`]: "merged",
    });
  });

  it("ignores, with no call to GitHub, an event that does not change the state of a pull request of a set", async () => {
    merge("peppy", 12);
    const deliveries: [string, Record<string, unknown>, string][] = [
      ["ping", { zen: "Design for failure.", hook_id: 1 }, "the event is not an event of a pull request"],
      ["issue_comment", pullEvent("created"), "the event is not an event of a pull request"],
      ["pull_request", pullEvent("synchronize"), "the action does not change the state of the pull request"],
      ["pull_request", pullEvent("closed", { number: 99 }), "no set holds the pull request"],
      ["pull_request", pullEvent("closed", { repository: "linux" }), "the repository is not a reviewed repository"],
      ["pull_request", pullEvent("closed", { owner: "someone-else" }), "the repository is not a reviewed repository"],
    ];

    for (const [event, payload, reason] of deliveries) {
      const response = await harness.deliver(event, payload);
      expect(response.status).toBe(200);
      expect(await response.json()).toEqual({ result: "ignored", reason });
    }

    expect(harness.github.requests).toEqual([]);
    expect((await storedStates())[`${SET_KEY} peppy#12`]).toBe("open");
  });

  it("refuses a delivery with no signature, a wrong signature, or a signature of another secret, and changes nothing", async () => {
    merge("peppy", 12);
    const body = JSON.stringify(pullEvent("closed"));
    const signature = await githubSignature(body, WEBHOOK_SECRET);
    const signatures = [
      null,
      "",
      signature.replace("sha256=", "sha1="),
      signature.toUpperCase().replace("SHA256=", "sha256="),
      `${signature}00`,
      signature.slice(0, -1),
      await githubSignature(body, "another-secret"),
      await githubSignature(`${body} `, WEBHOOK_SECRET),
    ];

    for (const header of signatures) {
      const response = await harness.fetch(WEBHOOK_PATH, {
        method: "POST",
        headers: { "X-GitHub-Event": "pull_request", ...(header === null ? {} : { "X-Hub-Signature-256": header }) },
        body,
      });
      expect(response.status).toBe(401);
    }

    expect(harness.github.requests).toEqual([]);
    expect((await storedStates())[`${SET_KEY} peppy#12`]).toBe("open");
  });

  it("refuses a body that is not an event of a pull request, and a body above the limit", async () => {
    async function deliverText(body: string): Promise<Response> {
      return harness.fetch(WEBHOOK_PATH, {
        method: "POST",
        headers: { "X-GitHub-Event": "pull_request", "X-Hub-Signature-256": await githubSignature(body, WEBHOOK_SECRET) },
        body,
      });
    }

    const notJson = await deliverText("{");
    const noNumber = await deliverText(JSON.stringify({ ...pullEvent("closed"), pull_request: {} }));
    const tooLarge = await deliverText(`{"padding":"${"x".repeat(MAX_WEBHOOK_BYTES)}"}`);

    expect([notJson.status, noNumber.status, tooLarge.status]).toEqual([400, 400, 413]);
    expect(harness.github.requests).toEqual([]);
  });

  it("answers 502 and keeps the stored state when GitHub does not answer, so that the delivery can be sent again", async () => {
    merge("peppy", 12);
    harness.github.failNext("GET", /\/pulls\/12$/, 502, GITHUB_CALL_ATTEMPTS);

    const response = await harness.deliver("pull_request", pullEvent("closed"));

    expect(response.status).toBe(502);
    expect(await response.json()).toEqual({ error: "GitHub answered HTTP 502 to: read the pull request peppy#12." });
    expect((await storedStates())[`${SET_KEY} peppy#12`]).toBe("open");
  });

  it("takes a POST alone", async () => {
    const response = await harness.fetch(WEBHOOK_PATH);

    expect(response.status).toBe(404);
    expect(harness.github.requests).toEqual([]);
  });

  it("is not configured with an empty webhook secret, so that no delivery signed with the empty secret passes", () => {
    expect(parseConfig({ ...harness.env, GITHUB_APP_WEBHOOK_SECRET: "" })).toBeNull();
    expect(parseConfig({ ...harness.env, GITHUB_APP_WEBHOOK_SECRET: undefined })).toBeNull();
  });
});

describe("the order of the writes of the state of a pull request", () => {
  const PEPPY_ROW = { set_key: SET_KEY, repository: "peppy" as const, number: 12 };

  async function peppyRow(): Promise<{ github_state: string; state_checked_at: string; head_branch: string | null }> {
    const row = await env.DB.prepare(
      "SELECT github_state, state_checked_at, head_branch FROM set_pull_requests WHERE set_key = ?1 AND repository = 'peppy'",
    )
      .bind(SET_KEY)
      .first<{ github_state: string; state_checked_at: string; head_branch: string | null }>();
    if (row === null) {
      throw new Error("The set has no row of peppy#12.");
    }
    return row;
  }

  it("keeps a merge that an event records while the daily work reads, and does not write back the older read", async () => {
    const others = [
      { repository: "contracts-hub", number: 1, head: sha("c") },
      { repository: "launchers-hub", number: 2, head: sha("d") },
      { repository: "mcp-hub", number: 3, head: sha("e") },
      { repository: "pairings-hub", number: 4, head: sha("f") },
      { repository: "platform", number: 9, head: sha("9") },
    ];
    for (const pull of others) {
      harness.github.addPull(pull);
    }
    await harness.postRound(
      setRound({
        run: 2,
        pulls: [...others, { repository: "peppy", number: 12, head: sha("a") }, { repository: "nodes-hub", number: 7, head: sha("b") }],
      }),
    );
    harness.github.requests.length = 0;
    // The daily work reads 6 pull requests at one time, in the order of their
    // repositories: platform#9 comes after the read of peppy#12 gave `open`.
    harness.github.runBefore("GET", /\/platform\/pulls\/9$/, async () => {
      harness.clock.now = new Date("2026-06-02T03:00:30.000Z");
      merge("peppy", 12);
      const delivery = await harness.deliver("pull_request", pullEvent("closed"));
      expect(await delivery.json()).toEqual({ result: "recorded", state: "merged", sets: 1 });
    });
    harness.clock.now = new Date("2026-06-02T03:00:00.000Z");

    await harness.runSchedule("2026-06-02T03:00:00.000Z");

    expect(harness.github.requestsTo("GET", /\/peppy\/pulls\/12$/)).toHaveLength(2);
    expect((await storedStates())[`${SET_KEY} peppy#12`]).toBe("merged");
    expect(await storedChecks()).toEqual({
      "contracts-hub#1": "2026-06-02T03:00:00.000Z",
      "launchers-hub#2": "2026-06-02T03:00:00.000Z",
      "mcp-hub#3": "2026-06-02T03:00:00.000Z",
      "nodes-hub#7": "2026-06-02T03:00:00.000Z",
      "pairings-hub#4": "2026-06-02T03:00:00.000Z",
      "peppy#12": "2026-06-02T03:00:30.000Z",
      "platform#9": "2026-06-02T03:00:00.000Z",
    });
  });

  it("records, for an event and for a round, the time before the read of GitHub", async () => {
    merge("peppy", 12);
    harness.clock.now = new Date("2026-06-01T13:00:00.000Z");
    harness.github.runBefore("GET", /\/peppy\/pulls\/12$/, async () => {
      harness.clock.now = new Date("2026-06-01T13:00:05.000Z");
    });

    await harness.deliver("pull_request", pullEvent("closed"));

    expect(await peppyRow()).toMatchObject({ github_state: "merged", state_checked_at: "2026-06-01T13:00:00.000Z" });

    harness.clock.now = new Date("2026-06-01T14:00:00.000Z");
    harness.github.runBefore("GET", /\/peppy\/pulls\/12$/, async () => {
      harness.clock.now = new Date("2026-06-01T14:00:05.000Z");
    });
    await harness.postRound(
      setRound({
        run: 2,
        pulls: [
          { repository: "peppy", number: 12, head: sha("a") },
          { repository: "nodes-hub", number: 7, head: sha("b") },
        ],
      }),
    );

    expect((await peppyRow()).state_checked_at).toBe("2026-06-01T14:00:00.000Z");
  });

  it("changes no state with a write of a read that started before the read of the stored state", async () => {
    await recordPullState(env.DB, PEPPY_ROW, "merged", "2026-06-02T10:00:00.000Z");

    await recordPullStateChecks(env.DB, [{ pull: PEPPY_ROW, state: "open" }], "2026-06-02T09:59:59.999Z");
    expect(await peppyRow()).toMatchObject({ github_state: "merged", state_checked_at: "2026-06-02T10:00:00.000Z" });

    expect(await recordPullState(env.DB, PEPPY_ROW, "open", "2026-06-02T09:59:59.999Z")).toBe(0);
    expect((await peppyRow()).github_state).toBe("merged");

    await recordPullObservation(env.DB, PEPPY_ROW, {
      github_state: "open",
      head_branch: "feat/other",
      head_is_fork: false,
      checked_at: "2026-06-02T09:59:59.999Z",
    });
    expect(await peppyRow()).toEqual({
      github_state: "merged",
      state_checked_at: "2026-06-02T10:00:00.000Z",
      head_branch: "feat/other",
    });

    expect(await recordPullState(env.DB, PEPPY_ROW, "closed", "2026-06-02T10:00:00.000Z")).toBe(1);
    expect((await peppyRow()).github_state).toBe("closed");
    await recordPullStateChecks(env.DB, [{ pull: PEPPY_ROW, state: "open" }], "2026-06-02T10:00:01.000Z");
    expect(await peppyRow()).toMatchObject({ github_state: "open", state_checked_at: "2026-06-02T10:00:01.000Z" });
  });
});

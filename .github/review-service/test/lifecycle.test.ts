import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { FINDING_ID_PATTERN } from "../src/crypto";
import { parseFailedReport, parseRoundReport } from "../src/reports";
import {
  StoreConflict,
  markFindingWillNotFix,
  readFindings,
  readPulls,
  readRound,
  readSet,
  storeFailedReport,
  storeRound,
} from "../src/store";
import {
  SET_KEY,
  WRITER,
  createHarness,
  failedReport,
  readContext,
  resetStore,
  setRound,
  sha,
  type Harness,
} from "./harness";

const PEPPY = { repository: "peppy", number: 12 };
const NODES = { repository: "nodes-hub", number: 7 };

let harness: Harness;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
  harness.github.addPull({ ...PEPPY, head: sha("a") });
  harness.github.addPull({ ...NODES, head: sha("b") });
});

async function findingIdsByTitle(): Promise<Record<string, string>> {
  const context = await readContext(harness);
  return Object.fromEntries(context.findings.map((finding) => [finding.title, finding.id]));
}

async function statesByTitle(): Promise<Record<string, string>> {
  const findings = await readFindings(env.DB, SET_KEY);
  return Object.fromEntries(findings.map((finding) => [finding.title, finding.state]));
}

function firstRound(): Record<string, unknown> {
  return setRound({
    run: 100,
    pulls: [
      { ...PEPPY, head: sha("a") },
      { ...NODES, head: sha("b") },
    ],
    findings: [
      { ...PEPPY, title: "First" },
      { ...PEPPY, title: "Second", severity: "low" },
      { ...NODES, title: "Third", severity: "critical" },
    ],
  });
}

describe("a completed round", () => {
  it("gives the empty context for a set that the service does not hold", async () => {
    expect(await readContext(harness)).toEqual({ key: SET_KEY, round: 0, status: null, pulls: [], findings: [] });
  });

  it("stores the round, the pull requests and the new findings", async () => {
    const response = await harness.postRound(firstRound());

    expect(response.status).toBe(201);
    expect(await response.json()).toEqual({
      key: SET_KEY,
      round: 1,
      url: `https://review.peppy.bot/sets/${SET_KEY}/rounds/1/`,
      open: 3,
      github_errors: [],
    });
    const context = await readContext(harness);
    expect(context.round).toBe(1);
    expect(context.status).toBe("completed");
    expect(context.pulls).toEqual([
      { repository: "nodes-hub", number: 7, head: sha("b"), base_branch: "main", status: "success", reviewed: true },
      { repository: "peppy", number: 12, head: sha("a"), base_branch: "dev", status: "success", reviewed: true },
    ]);
    expect(context.findings.map((finding) => finding.state)).toEqual(["open", "open", "open"]);
  });

  it("gives each finding an identifier that cannot be guessed from another and the head as its commit", async () => {
    await harness.postRound(firstRound());

    const findings = await readFindings(env.DB, SET_KEY);
    expect(findings.every((finding) => FINDING_ID_PATTERN.test(finding.id))).toBe(true);
    expect(new Set(findings.map((finding) => finding.id)).size).toBe(3);
    expect(findings.find((finding) => finding.title === "Third")?.original_commit).toBe(sha("b"));
    expect(findings.find((finding) => finding.title === "First")).toMatchObject({ first_round: 1, last_round: 1 });
  });

  it("records the heads, the run and the model of the round", async () => {
    await harness.postRound(firstRound());

    const round = await readRound(env.DB, SET_KEY, 1);
    expect(round).toMatchObject({
      run: { id: 100, attempt: 1, url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/100" },
      model: "claude-opus-5-5",
      kept_from_round: null,
      created_at: "2026-06-01T12:00:00.000Z",
    });
    expect(round?.heads.map((head) => [head.repository, head.head])).toEqual([
      ["peppy", sha("a")],
      ["nodes-hub", sha("b")],
    ]);
  });

  it("moves a finding to addressed for a verdict addressed, and keeps a finding with a verdict open", async () => {
    await harness.postRound(firstRound());
    const ids = await findingIdsByTitle();

    const response = await harness.postRound(
      setRound({
        run: 101,
        pulls: [
          { ...PEPPY, head: sha("c") },
          { ...NODES, head: sha("b") },
        ],
        verdicts: [
          { id: ids.First ?? "", verdict: "addressed" },
          { id: ids.Second ?? "", verdict: "open" },
        ],
      }),
    );

    expect(((await response.json()) as { open: number }).open).toBe(2);
    expect(await statesByTitle()).toEqual({ First: "addressed", Second: "open", Third: "open" });
    const findings = await readFindings(env.DB, SET_KEY);
    expect(findings.find((finding) => finding.title === "First")).toMatchObject({ addressed_in_round: 2, last_round: 2 });
    expect(findings.find((finding) => finding.title === "Second")).toMatchObject({ addressed_in_round: null, last_round: 2 });
    expect(findings.find((finding) => finding.title === "Third")).toMatchObject({ last_round: 1 });
    expect((await readContext(harness)).findings.map((finding) => finding.title).sort()).toEqual(["Second", "Third"]);
  });

  it("ignores a verdict on an identifier that is not a finding of the set", async () => {
    await harness.postRound(firstRound());

    const response = await harness.postRound(
      setRound({
        run: 101,
        pulls: [{ ...PEPPY, head: sha("a") }, { ...NODES, head: sha("b") }],
        verdicts: [{ id: "f_notafindingofthisset0", verdict: "addressed" }],
      }),
    );

    expect(response.status).toBe(201);
    expect(await statesByTitle()).toEqual({ First: "open", Second: "open", Third: "open" });
  });
});

describe("a mark that a user makes while a review runs", () => {
  async function markFirst(): Promise<string> {
    const ids = await findingIdsByTitle();
    const id = ids.First ?? "";
    const isMarked = await markFindingWillNotFix(env.DB, {
      key: SET_KEY,
      findingId: id,
      actor: WRITER.login,
      reason: "The design is intended.",
      now: "2026-06-01T12:30:00.000Z",
    });
    expect(isMarked).toBe(true);
    return id;
  }

  it("stays when the round gives the verdict open", async () => {
    await harness.postRound(firstRound());
    const id = await markFirst();

    await harness.postRound(
      setRound({ run: 101, pulls: [{ ...PEPPY, head: sha("a") }, { ...NODES, head: sha("b") }], verdicts: [{ id, verdict: "open" }] }),
    );

    expect((await statesByTitle()).First).toBe("will_not_fix");
    const context = await readContext(harness);
    expect(context.findings.find((finding) => finding.id === id)).toMatchObject({
      state: "will_not_fix",
      mark_reason: "The design is intended.",
    });
  });

  it("becomes addressed when the round gives the verdict addressed", async () => {
    await harness.postRound(firstRound());
    const id = await markFirst();

    await harness.postRound(
      setRound({ run: 101, pulls: [{ ...PEPPY, head: sha("a") }, { ...NODES, head: sha("b") }], verdicts: [{ id, verdict: "addressed" }] }),
    );

    expect((await statesByTitle()).First).toBe("addressed");
  });
});

describe("a pull request that leaves the set and joins it again", () => {
  it("moves its open findings out of the set, keeps its marks, and opens the findings again", async () => {
    await harness.postRound(firstRound());
    const ids = await findingIdsByTitle();
    await markFindingWillNotFix(env.DB, {
      key: SET_KEY,
      findingId: ids.Second ?? "",
      actor: WRITER.login,
      reason: "Not a fault.",
      now: "2026-06-01T12:30:00.000Z",
    });

    const without = await harness.postRound(setRound({ run: 101, pulls: [{ ...NODES, head: sha("b") }] }));

    expect(((await without.json()) as { open: number }).open).toBe(1);
    expect(await statesByTitle()).toEqual({ First: "out_of_set", Second: "will_not_fix", Third: "open" });
    const pulls = await readPulls(env.DB, SET_KEY);
    expect(pulls.map((pull) => [pull.repository, pull.in_set])).toEqual([
      ["nodes-hub", true],
      ["peppy", false],
    ]);
    const context = await readContext(harness);
    expect(context.pulls.map((pull) => pull.repository)).toEqual(["nodes-hub"]);
    expect(context.findings.find((finding) => finding.title === "First")?.state).toBe("out_of_set");

    const again = await harness.postRound(
      setRound({ run: 102, pulls: [{ ...PEPPY, head: sha("d") }, { ...NODES, head: sha("b") }] }),
    );

    expect(((await again.json()) as { open: number }).open).toBe(2);
    expect(await statesByTitle()).toEqual({ First: "open", Second: "will_not_fix", Third: "open" });
  });

  it("does not address a finding out of the set in the round in which its pull request left", async () => {
    await harness.postRound(firstRound());
    const ids = await findingIdsByTitle();

    await harness.postRound(
      setRound({ run: 101, pulls: [{ ...NODES, head: sha("b") }], verdicts: [{ id: ids.First ?? "", verdict: "addressed" }] }),
    );

    expect((await statesByTitle()).First).toBe("out_of_set");
  });
});

describe("a kept round", () => {
  it("keeps the findings and the marks, and reads the new heads", async () => {
    await harness.postRound(firstRound());
    const ids = await findingIdsByTitle();
    await markFindingWillNotFix(env.DB, {
      key: SET_KEY,
      findingId: ids.First ?? "",
      actor: WRITER.login,
      reason: "Not a fault.",
      now: "2026-06-01T12:30:00.000Z",
    });
    harness.github.pull("peppy", 12).head = sha("e");

    const response = await harness.postRound(
      setRound({ run: 101, kept_from_round: 1, pulls: [{ ...PEPPY, head: sha("e") }, { ...NODES, head: sha("b") }] }),
    );

    expect(response.status).toBe(201);
    expect(((await response.json()) as { round: number }).round).toBe(2);
    expect(await statesByTitle()).toEqual({ First: "will_not_fix", Second: "open", Third: "open" });
    expect((await readRound(env.DB, SET_KEY, 2))?.kept_from_round).toBe(1);
    expect((await readContext(harness)).pulls.find((pull) => pull.repository === "peppy")?.head).toBe(sha("e"));
    expect(harness.github.statuses.at(-1)).toMatchObject({ state: "success" });
    expect(harness.github.statuses.some((status) => status.sha === sha("e") && status.state === "success")).toBe(true);
  });

  it("is refused with 409 when it does not keep the newest round", async () => {
    await harness.postRound(firstRound());
    await harness.postRound(setRound({ run: 101, pulls: [{ ...PEPPY, head: sha("a") }, { ...NODES, head: sha("b") }] }));

    const response = await harness.postRound(
      setRound({ run: 102, kept_from_round: 1, pulls: [{ ...PEPPY, head: sha("a") }, { ...NODES, head: sha("b") }] }),
    );

    expect(response.status).toBe(409);
    expect(await response.json()).toEqual({ error: "the kept round is not the newest round of the set" });
    expect((await readSet(env.DB, SET_KEY))?.latest_round_number).toBe(2);
  });

  it("is refused with 409 for a set that has no round", async () => {
    const response = await harness.postRound(setRound({ kept_from_round: 1, pulls: [{ ...PEPPY, head: sha("a") }] }));

    expect(response.status).toBe(409);
    expect(await readSet(env.DB, SET_KEY)).toBeNull();
  });
});

describe("a review that did not complete", () => {
  it("creates no round and changes no finding", async () => {
    await harness.postRound(firstRound());

    const response = await harness.postFailed(failedReport({ run: 101, pulls: [PEPPY, NODES] }));

    expect(response.status).toBe(201);
    expect(await response.json()).toEqual({
      key: SET_KEY,
      round: 1,
      url: `https://review.peppy.bot/sets/${SET_KEY}/`,
      github_errors: [],
    });
    const context = await readContext(harness);
    expect(context).toMatchObject({ round: 1, status: "failed" });
    expect(context.pulls).toHaveLength(2);
    expect(await statesByTitle()).toEqual({ First: "open", Second: "open", Third: "open" });
    expect(await readSet(env.DB, SET_KEY)).toMatchObject({
      status: "failed",
      last_error: "The Claude login is at its usage limit.",
      last_run_url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/101",
    });
  });

  it("holds the set with no round when the first review of the set fails", async () => {
    const response = await harness.postFailed(failedReport({ pulls: [PEPPY] }));

    expect(((await response.json()) as { round: number }).round).toBe(0);
    expect(await readContext(harness)).toEqual({ key: SET_KEY, round: 0, status: "failed", pulls: [], findings: [] });
    expect((await readPulls(env.DB, SET_KEY)).map((pull) => [pull.repository, pull.in_set, pull.head_sha])).toEqual([
      ["peppy", false, null],
    ]);
  });

  it("is the one result of a report that is not a round in the store", async () => {
    const insert = env.DB.prepare(
      `INSERT INTO sets (key, kind, latest_round_number, status, last_run_id, last_run_attempt, last_run_url, report_revision,
         created_at, updated_at)
       VALUES (?1, 'set', 0, ?2, 1, 1, 'u', 1, 't', 't')`,
    );

    await expect(insert.bind("set-000000000001", "cancelled").run()).rejects.toThrow("CHECK constraint failed");
    await insert.bind("set-000000000002", "failed").run();
    expect((await readSet(env.DB, "set-000000000002" as typeof SET_KEY))?.status).toBe("failed");
  });

  it("sets the status failure on the live head with the run as its target", async () => {
    harness.github.pull("peppy", 12).head = sha("f");

    await harness.postFailed(failedReport({ run: 300, pulls: [PEPPY] }));

    expect(harness.github.statuses).toEqual([
      {
        repository: "peppy",
        sha: sha("f"),
        state: "failure",
        description: "The review did not complete.",
        context: "open-code-review",
        target_url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/300",
      },
    ]);
  });
});

describe("the order of the reports of one set", () => {
  it("refuses a report of an earlier run as stale and changes nothing", async () => {
    await harness.postRound(firstRound());

    const olderRun = await harness.postRound(setRound({ run: 99, pulls: [{ ...PEPPY, head: sha("a") }] }));
    const olderFailed = await harness.postFailed(failedReport({ run: 99, pulls: [PEPPY] }));

    for (const response of [olderRun, olderFailed]) {
      expect(response.status).toBe(409);
      expect(await response.json()).toEqual({ error: "a later run already reported", stale: true });
    }
    expect(await readSet(env.DB, SET_KEY)).toMatchObject({ latest_round_number: 1, status: "completed", last_run_id: 100 });
    expect((await readContext(harness)).pulls).toHaveLength(2);
  });

  it("compares the attempt when the run is the same", async () => {
    await harness.postRound(setRound({ run: 100, attempt: 2, pulls: [{ ...PEPPY, head: sha("a") }] }));

    const earlierAttempt = await harness.postRound(setRound({ run: 100, attempt: 1, pulls: [{ ...PEPPY, head: sha("a") }] }));
    const laterAttempt = await harness.postRound(setRound({ run: 100, attempt: 3, pulls: [{ ...PEPPY, head: sha("a") }] }));

    expect(earlierAttempt.status).toBe(409);
    expect(laterAttempt.status).toBe(201);
    expect(((await laterAttempt.json()) as { round: number }).round).toBe(2);
  });

  it("answers 200 with the same round, and creates no second round, when a round is sent again", async () => {
    const first = await harness.postRound(firstRound());
    const statusesAfterFirst = harness.github.statuses.length;

    const again = await harness.postRound(firstRound());

    expect(first.status).toBe(201);
    expect(again.status).toBe(200);
    expect(await again.json()).toEqual({
      key: SET_KEY,
      round: 1,
      url: `https://review.peppy.bot/sets/${SET_KEY}/rounds/1/`,
      open: 3,
      github_errors: [],
    });
    expect((await readSet(env.DB, SET_KEY))?.latest_round_number).toBe(1);
    expect(await readFindings(env.DB, SET_KEY)).toHaveLength(3);
    expect(harness.github.statuses.length).toBe(statusesAfterFirst * 2);
    expect(harness.github.commentsOf("peppy", 12)).toHaveLength(1);
  });

  it("answers a kept round that is sent again with its round", async () => {
    await harness.postRound(firstRound());
    const kept = setRound({ run: 101, kept_from_round: 1, pulls: [{ ...PEPPY, head: sha("a") }, { ...NODES, head: sha("b") }] });
    await harness.postRound(kept);

    const again = await harness.postRound(kept);

    expect(again.status).toBe(200);
    expect(((await again.json()) as { round: number }).round).toBe(2);
  });

  it("does a failed report again when it is sent again", async () => {
    await harness.postFailed(failedReport({ run: 200, pulls: [PEPPY] }));

    const again = await harness.postFailed(failedReport({ run: 200, pulls: [PEPPY] }));

    expect(again.status).toBe(201);
    expect(harness.github.statuses).toHaveLength(2);
    expect(harness.github.commentsOf("peppy", 12)).toHaveLength(1);
  });

  it("stores a round of the run whose failed report is the newest report", async () => {
    await harness.postFailed(failedReport({ run: 200, pulls: [PEPPY] }));

    const response = await harness.postRound(setRound({ run: 200, pulls: [{ ...PEPPY, head: sha("a") }] }));

    expect(response.status).toBe(201);
    expect(await readSet(env.DB, SET_KEY)).toMatchObject({ latest_round_number: 1, status: "completed", last_error: null });
  });
});

describe("two reports that write one set at the same time", () => {
  it("changes nothing for the report that read the set before the other one wrote it", async () => {
    await harness.postRound(firstRound());
    const staleSnapshot = await readSet(env.DB, SET_KEY);
    await harness.postRound(setRound({ run: 101, pulls: [{ ...PEPPY, head: sha("a") }, { ...NODES, head: sha("b") }] }));
    const late = await parseRoundReport(
      setRound({ run: 102, pulls: [{ ...PEPPY, head: sha("a") }], findings: [{ ...PEPPY, title: "Late" }] }),
    );

    const store = storeRound(env.DB, {
      report: late,
      snapshot: staleSnapshot,
      newFindingId: () => "f_aaaaaaaaaaaaaaaaaaaa",
      now: "2026-06-01T13:00:00.000Z",
    });

    await expect(store).rejects.toBeInstanceOf(StoreConflict);
    expect(await readSet(env.DB, SET_KEY)).toMatchObject({ latest_round_number: 2, last_run_id: 101 });
    expect(Object.keys(await statesByTitle())).not.toContain("Late");
    expect((await readPulls(env.DB, SET_KEY)).every((pull) => pull.in_set)).toBe(true);
  });

  it("changes nothing for a round that read the set before a failed report wrote it", async () => {
    await harness.postRound(firstRound());
    const staleSnapshot = await readSet(env.DB, SET_KEY);
    await harness.postFailed(failedReport({ run: 150, pulls: [PEPPY] }));
    const late = await parseRoundReport(setRound({ run: 160, pulls: [{ ...PEPPY, head: sha("a") }] }));

    const store = storeRound(env.DB, {
      report: late,
      snapshot: staleSnapshot,
      newFindingId: () => "f_aaaaaaaaaaaaaaaaaaaa",
      now: "2026-06-01T13:00:00.000Z",
    });

    await expect(store).rejects.toBeInstanceOf(StoreConflict);
    expect(await readSet(env.DB, SET_KEY)).toMatchObject({ latest_round_number: 1, status: "failed", last_run_id: 150 });
    expect(await readRound(env.DB, SET_KEY, 2)).toBeNull();
  });

  it("changes nothing for a failed report that read the set before a round wrote it", async () => {
    await harness.postRound(firstRound());
    const staleSnapshot = await readSet(env.DB, SET_KEY);
    await harness.postRound(setRound({ run: 101, pulls: [{ ...PEPPY, head: sha("a") }, { ...NODES, head: sha("b") }] }));
    const late = await parseFailedReport(failedReport({ run: 102, pulls: [PEPPY] }));

    const store = storeFailedReport(env.DB, { report: late, snapshot: staleSnapshot, now: "2026-06-01T13:00:00.000Z" });

    await expect(store).rejects.toBeInstanceOf(StoreConflict);
    expect(await readSet(env.DB, SET_KEY)).toMatchObject({ latest_round_number: 2, status: "completed", last_run_id: 101 });
  });

  it("changes nothing for the second of two reports that both saw no set", async () => {
    const report = await parseRoundReport(firstRound());
    await storeRound(env.DB, { report, snapshot: null, newFindingId: () => crypto.randomUUID(), now: "2026-06-01T13:00:00.000Z" });

    const second = storeRound(env.DB, { report, snapshot: null, newFindingId: () => crypto.randomUUID(), now: "2026-06-01T13:00:01.000Z" });

    await expect(second).rejects.toBeInstanceOf(StoreConflict);
    expect(await readFindings(env.DB, SET_KEY)).toHaveLength(3);
  });
});

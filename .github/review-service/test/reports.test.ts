import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { ParseError } from "../src/parse";
import { parseFailedReport, parseRoundReport } from "../src/reports";
import { readSet } from "../src/store";
import {
  READ_TOKEN,
  SET_KEY,
  WRITE_TOKEN,
  createHarness,
  failedReport,
  pullRound,
  reportedFinding,
  reportedPull,
  resetStore,
  setRound,
  sha,
  type Harness,
} from "./harness";

const PEPPY = { repository: "peppy", number: 12, head: sha("a") };

function validRound(): Record<string, unknown> {
  return setRound({ pulls: [PEPPY], findings: [{ repository: "peppy", number: 12 }] });
}

// A copy of the valid round with one change.
function roundWith(change: (round: Record<string, any>) => void): Record<string, unknown> {
  const round = structuredClone(validRound()) as Record<string, any>;
  change(round);
  return round;
}

async function refusalOf(body: unknown): Promise<string> {
  try {
    await parseRoundReport(body);
  } catch (error) {
    if (error instanceof ParseError) {
      return error.message;
    }
    throw error;
  }
  return "accepted";
}

describe("the body of a round report", () => {
  it("parses a report of a set and a report of a pull request alone", async () => {
    const ofSet = await parseRoundReport(validRound());
    const alone = await parseRoundReport(pullRound({ pulls: [{ repository: "infraops", number: 3, head: sha("b") }] }));

    expect(ofSet.key).toBe(SET_KEY);
    expect(ofSet.findings[0]).toMatchObject({ path: "src/a.rs", start_line: 2, end_line: 3, suggestion: null });
    expect(alone).toMatchObject({ key: "pull-infraops-3", kind: "pull", branch: null });
  });

  const refusals: [string, (round: Record<string, any>) => void, string][] = [
    ["an unknown field", (round) => (round.extra = 1), 'body has the unknown field "extra"'],
    ["an unknown field of a pull request", (round) => (round.pulls[0].title = "x"), 'body.pulls[0] has the unknown field "title"'],
    ["no model", (round) => delete round.model, 'body has no field "model"'],
    ["no reviewed flag", (round) => delete round.pulls[0].reviewed, 'body.pulls[0] has no field "reviewed"'],
    ["a key of another branch", (round) => (round.branch = "feat/other"), "body.key must be the canonical key of the branch or of the pull request"],
    ["a key that is not canonical", (round) => (round.key = "set-feat-gripper-force"), "body.key must be the canonical key of the branch or of the pull request"],
    ["the kind set with no branch", (round) => (round.branch = null), 'body with the kind "set" must have a branch'],
    ["the kind pull with a branch", (round) => (round.kind = "pull"), 'body with the kind "pull" must have the branch null and exactly one pull request'],
    ["an unknown kind", (round) => (round.kind = "group"), "body.kind must be one of: set, pull"],
    ["a run URL of another repository", (round) => (round.run.url = "https://github.com/Peppy-bot/peppy/actions/runs/1"), "body.run.url must be a URL of a run: https://github.com/Peppy-bot/peppy-superproject/actions/runs/<number>"],
    ["a run URL that goes up to another page", (round) => (round.run.url += "/../../../../login/oauth/authorize"), "body.run.url must be a URL of a run"],
    ["a run URL with a query", (round) => (round.run.url += "?check_suite_focus=true"), "body.run.url must be a URL of a run"],
    ["a run URL with a fragment", (round) => (round.run.url += "#summary"), "body.run.url must be a URL of a run"],
    ["a run URL with no run number", (round) => (round.run.url = "https://github.com/Peppy-bot/peppy-superproject/actions/runs/"), "body.run.url must be a URL of a run"],
    ["a run URL with a line feed", (round) => (round.run.url += "\n"), "body.run.url must be a URL of a run"],
    ["a run attempt of 0", (round) => (round.run.attempt = 0), "body.run.attempt must be an integer from 1 to 9007199254740991"],
    ["no pull request", (round) => (round.pulls = []), "body.pulls must have 1 to 12 entries"],
    ["a repository that is not reviewed", (round) => (round.pulls[0].repository = "linux"), "body.pulls[0].repository must be one of: peppy,"],
    ["a set with a repository that is always alone", (round) => { round.pulls[0].repository = "infraops"; round.findings = []; }, 'body.pulls of the kind "set" must not hold the repository infraops'],
    ["two pull requests of one repository", (round) => round.pulls.push({ ...round.pulls[0], number: 13 }), "body.pulls must have one pull request per repository at most"],
    ["a head that is not a commit", (round) => (round.pulls[0].head = "abc"), "body.pulls[0].head must be a commit of 40 hexadecimal characters"],
    ["a status state of GitHub that the review does not give", (round) => (round.pulls[0].status.state = "pending"), "body.pulls[0].status.state must be one of: success, failure"],
    ["an empty status description", (round) => (round.pulls[0].status.description = ""), "body.pulls[0].status.description must have 1 to 140 characters"],
    ["a status description of 141 characters", (round) => (round.pulls[0].status.description = "d".repeat(141)), "body.pulls[0].status.description must have 1 to 140 characters"],
    ["a draft that is not a boolean", (round) => (round.pulls[0].draft = "no"), "body.pulls[0].draft must be true or false"],
    ["201 warnings on one pull request", (round) => (round.pulls[0].warnings = Array.from({ length: 201 }, () => ({ place: "", kind: "", message: "" }))), "body.pulls[0].warnings must have 0 to 200 entries"],
    ["a warning text of 2001 characters", (round) => (round.pulls[0].warnings = [{ place: "p", kind: "k", message: "m".repeat(2001) }]), "body.pulls[0].warnings[0].message must have 0 to 2000 characters"],
    ["a verdict that the review does not give", (round) => (round.verdicts = [{ id: "f_a", verdict: "fixed" }]), "body.verdicts[0].verdict must be one of: addressed, open"],
    ["two verdicts on one finding", (round) => (round.verdicts = [{ id: "f_a", verdict: "open" }, { id: "f_a", verdict: "addressed" }]), "body.verdicts must name each finding one time at most"],
    ["a finding of a pull request that the round does not hold", (round) => (round.findings[0].number = 99), "body.findings[0] must name a pull request of body.pulls"],
    ["an absolute path", (round) => (round.findings[0].path = "/etc/passwd"), 'body.findings[0].path must be a relative path with no ".." segment'],
    ["a path that leaves the repository", (round) => (round.findings[0].path = "src/../../x"), 'body.findings[0].path must be a relative path with no ".." segment'],
    ["a path of 1025 characters", (round) => (round.findings[0].path = "p".repeat(1025)), "body.findings[0].path must have 1 to 1024 characters"],
    ["an end line before the start line", (round) => { round.findings[0].start_line = 5; round.findings[0].end_line = 4; }, "body.findings[0] must have start_line and end_line both 0, or 1 <= start_line <= end_line"],
    ["a start line of 0 with an end line", (round) => { round.findings[0].start_line = 0; round.findings[0].end_line = 4; }, "body.findings[0] must have start_line and end_line both 0, or 1 <= start_line <= end_line"],
    ["an unknown severity", (round) => (round.findings[0].severity = "blocker"), "body.findings[0].severity must be one of: critical, high, medium, low"],
    ["an unknown category", (round) => (round.findings[0].category = "typo"), "body.findings[0].category must be one of: bug,"],
    ["an empty title", (round) => (round.findings[0].title = ""), "body.findings[0].title must have 1 to 200 characters"],
    ["a title of 201 characters", (round) => (round.findings[0].title = "t".repeat(201)), "body.findings[0].title must have 1 to 200 characters"],
    ["a body of 20001 characters", (round) => (round.findings[0].body = "b".repeat(20_001)), "body.findings[0].body must have 1 to 20000 characters"],
    ["a suggestion with no line", (round) => (round.findings[0].suggestion = { lines: [] }), "body.findings[0].suggestion.lines must have 1 to 100000 entries"],
    ["a suggestion line with a line feed", (round) => (round.findings[0].suggestion = { lines: ["a\nb"] }), "body.findings[0].suggestion.lines[0] must hold no line feed"],
    ["a suggestion on a finding of the whole file", (round) => { round.findings[0].start_line = 0; round.findings[0].end_line = 0; round.findings[0].suggestion = { lines: ["x"] }; }, "body.findings[0].suggestion needs a finding with start_line >= 1"],
    ["an excerpt of 81 lines", (round) => (round.findings[0].excerpt = { start_line: 1, lines: Array.from({ length: 81 }, () => "x") }), "body.findings[0].excerpt.lines must have 0 to 80 entries"],
    ["an excerpt line of 1001 characters", (round) => (round.findings[0].excerpt = { start_line: 1, lines: ["x".repeat(1001)] }), "body.findings[0].excerpt.lines[0] must have 0 to 1000 characters"],
    ["an excerpt that starts at line 0", (round) => (round.findings[0].excerpt = { start_line: 0, lines: ["x"] }), "body.findings[0].excerpt.start_line must be an integer from 1 to"],
    ["501 findings", (round) => (round.findings = Array.from({ length: 501 }, () => round.findings[0])), "body.findings must have 0 to 500 entries"],
    ["a kept round with a finding", (round) => (round.kept_from_round = 1), "body of a kept round must have empty verdicts and findings"],
    ["a kept round of round 0", (round) => { round.kept_from_round = 0; round.findings = []; }, "body.kept_from_round must be an integer from 1 to"],
    ["a finding too large for one row of the store", (round) => (round.findings[0].suggestion = { lines: Array.from({ length: 11 }, () => "s".repeat(100_000)) }), "body.findings[0] must be 1000000 bytes at most in its stored form"],
  ];

  it.each(refusals)("refuses %s", async (_name, change, message) => {
    expect(await refusalOf(roundWith(change))).toContain(message);
  });

  it("accepts the URL of a run and the URL of one attempt of a run", async () => {
    const prefix = "https://github.com/Peppy-bot/peppy-superproject/actions/runs/";

    for (const url of [`${prefix}123456`, `${prefix}123456/attempts/2`, `${prefix}123456/job/987`]) {
      expect(await refusalOf(roundWith((round) => (round.run.url = url))), url).toBe("accepted");
    }
  });

  it("refuses a body that is not an object", async () => {
    expect(await refusalOf([])).toBe("body must be an object");
    expect(await refusalOf(null)).toBe("body must be an object");
  });

  it("counts characters, not UTF-16 code units", async () => {
    const title = "😀".repeat(200);

    expect(await refusalOf(roundWith((round) => (round.findings[0].title = title)))).toBe("accepted");
    expect(await refusalOf(roundWith((round) => (round.findings[0].title = `${title}😀`)))).toContain("1 to 200 characters");
  });

  it("refuses warnings that are too large for one row of the store", async () => {
    const pulls = ["peppy", "nodes-hub", "mcp-hub"].map((repository, index) => ({
      repository,
      number: index + 1,
      head: sha("a"),
      warnings: Array.from({ length: 200 }, () => ({ place: "p", kind: "k", message: "m".repeat(2000) })),
    }));

    expect(await refusalOf(setRound({ pulls }))).toBe("body.pulls must hold 1000000 bytes of warnings at most");
  });
});

describe("the body of a failed report", () => {
  it("parses a report", async () => {
    const report = await parseFailedReport(failedReport({ pulls: [{ repository: "peppy", number: 12 }] }));

    expect(report).toEqual({
      key: SET_KEY,
      kind: "set",
      branch: "feat/gripper-force",
      run: { id: 200, attempt: 1, url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/200" },
      error: "The Claude login is at its usage limit.",
      pulls: [{ repository: "peppy", number: 12 }],
    });
  });

  it.each([
    ["a status", { status: "failed" }, 'body has the unknown field "status"'],
    ["the status cancelled", { status: "cancelled" }, 'body has the unknown field "status"'],
    ["an empty error", { error: "" }, "body.error must have 1 to 2000 characters"],
    ["a field of a round report", { model: "m" }, 'body has the unknown field "model"'],
    ["no pull request", { pulls: [] }, "body.pulls must have 1 to 12 entries"],
  ])("refuses %s", async (_name, change, message) => {
    const body = { ...failedReport({ pulls: [{ repository: "peppy", number: 12 }] }), ...change };

    await expect(parseFailedReport(body)).rejects.toThrow(message);
  });
});

describe("the CI endpoints", () => {
  let harness: Harness;

  beforeEach(async () => {
    await resetStore();
    harness = createHarness();
    harness.github.addPull(PEPPY);
  });

  it("answer 401 with no detail for an absent token and for a wrong token", async () => {
    const answers = await Promise.all([
      harness.api("GET", `/api/sets/${SET_KEY}/context`, null),
      harness.api("GET", `/api/sets/${SET_KEY}/context`, "wrong"),
      harness.api("GET", `/api/sets/${SET_KEY}/context`, WRITE_TOKEN),
      harness.api("POST", "/api/rounds", null, validRound()),
      harness.api("POST", "/api/rounds", READ_TOKEN, validRound()),
      harness.api("POST", "/api/rounds/failed", READ_TOKEN, failedReport({ pulls: [{ repository: "peppy", number: 12 }] })),
      harness.fetch(`/api/sets/${SET_KEY}/context`, { headers: { Authorization: `Basic ${READ_TOKEN}` } }),
      harness.fetch(`/api/sets/${SET_KEY}/context`, { headers: { Authorization: "Bearer " } }),
    ]);

    for (const answer of answers) {
      expect(answer.status).toBe(401);
      expect(await answer.text()).toBe("");
    }
    expect(await readSet(env.DB, SET_KEY)).toBeNull();
    expect(harness.github.requests).toEqual([]);
  });

  it("answers 400 for a key that is not canonical", async () => {
    const response = await harness.api("GET", "/api/sets/feat%2Fgripper/context", READ_TOKEN);

    expect(response.status).toBe(400);
    expect(await response.json()).toEqual({ error: "the key is not a canonical key" });
  });

  it("answers 400 with the fault for a body that is not a report, and stores nothing", async () => {
    const response = await harness.postRound(roundWith((round) => (round.extra = 1)));

    expect(response.status).toBe(400);
    expect(await response.json()).toEqual({ error: 'body has the unknown field "extra"' });
    expect(await readSet(env.DB, SET_KEY)).toBeNull();
  });

  it("answers 400 for a body that is not JSON, and does not show the body", async () => {
    const response = await harness.fetch("/api/rounds", {
      method: "POST",
      headers: { Authorization: `Bearer ${WRITE_TOKEN}`, "Content-Type": "application/json" },
      body: '{"key": secret-text',
    });

    expect(response.status).toBe(400);
    expect(await response.json()).toEqual({ error: "the body is not JSON" });
  });

  it("answers 415 for a body that is not declared as JSON", async () => {
    const response = await harness.fetch("/api/rounds", {
      method: "POST",
      headers: { Authorization: `Bearer ${WRITE_TOKEN}`, "Content-Type": "text/plain" },
      body: JSON.stringify(validRound()),
    });

    expect(response.status).toBe(415);
  });

  it("answers 413 for a body above 4 MiB", async () => {
    const response = await harness.fetch("/api/rounds", {
      method: "POST",
      headers: { Authorization: `Bearer ${WRITE_TOKEN}`, "Content-Type": "application/json" },
      body: JSON.stringify({ padding: "x".repeat(4 * 1024 * 1024) }),
    });

    expect(response.status).toBe(413);
    expect(await readSet(env.DB, SET_KEY)).toBeNull();
  });

  it("stores a round of 500 findings with the largest excerpts in one batch", async () => {
    const findings = Array.from({ length: 500 }, (_, index) => ({
      ...reportedFinding({ repository: "peppy", number: 12, title: `Finding ${index}` }),
      excerpt: { start_line: 1, lines: Array.from({ length: 5 }, () => "x".repeat(1000)) },
    }));
    const body = { ...setRound({ pulls: [PEPPY] }), findings };

    const response = await harness.postRound(body);

    expect(response.status).toBe(201);
    expect(((await response.json()) as { open: number }).open).toBe(500);
  });

  it("answers 404 for an endpoint that the service does not have", async () => {
    const response = await harness.api("GET", "/api/rounds", WRITE_TOKEN);

    expect(response.status).toBe(404);
  });

  it("stores the pull request of a round with what the round gave it", async () => {
    await harness.postRound({
      ...setRound({ pulls: [] }),
      pulls: [reportedPull({ ...PEPPY, draft: true, reviewed: false, status: { state: "failure", description: "The review read no file." } })],
    });

    const row = await env.DB.prepare("SELECT draft, reviewed, status_state, status_description, in_set FROM set_pull_requests").first();
    expect(row).toEqual({ draft: 1, reviewed: 0, status_state: "failure", status_description: "The review read no file.", in_set: 1 });
  });
});

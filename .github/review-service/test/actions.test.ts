import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { GITHUB_CALL_ATTEMPTS } from "../src/github";
import { parseRoundReport } from "../src/reports";
import { readEvents, readFindings, readPulls, readSet, reopenFinding, storeRound } from "../src/store";
import { BOT_LOGIN } from "./fake-github";
import { READER, SET_KEY, WRITER, createHarness, readContext, resetStore, setRound, sha, type Harness } from "./harness";

const ORIGIN = "https://review.peppy.bot";
const TRY_AGAIN =
  "To try again, dismiss the approval of the App on the pull request in GitHub, " +
  "or start a new review of the set with the comment /open-code-review on the pull request.";

let harness: Harness;
let peppyFinding: string;
let nodesFinding: string;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
  harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
  harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
  harness.github.setPermission("peppy", WRITER.login, "write");
  harness.github.setPermission("nodes-hub", WRITER.login, "admin");
  harness.github.setPermission("peppy", READER.login, "read");
  await harness.postRound(
    setRound({
      pulls: [
        { repository: "peppy", number: 12, head: sha("a") },
        { repository: "nodes-hub", number: 7, head: sha("b") },
      ],
      findings: [
        { repository: "peppy", number: 12, title: "Of peppy" },
        { repository: "nodes-hub", number: 7, title: "Of nodes-hub" },
      ],
    }),
  );
  const context = await readContext(harness);
  peppyFinding = context.findings.find((finding) => finding.repository === "peppy")?.id ?? "";
  nodesFinding = context.findings.find((finding) => finding.repository === "nodes-hub")?.id ?? "";
  harness.github.requests.length = 0;
  harness.github.installationTokens.length = 0;
});

function markPath(findingId: string): string {
  return `/sets/${SET_KEY}/findings/${findingId}/mark`;
}

function reopenPath(findingId: string): string {
  return `/sets/${SET_KEY}/findings/${findingId}/reopen`;
}

async function stateOf(findingId: string): Promise<string | undefined> {
  return (await readFindings(env.DB, SET_KEY)).find((finding) => finding.id === findingId)?.state;
}

describe("a Will not fix mark", () => {
  it("marks the finding with the reason and the user, and sends the browser back to the finding", async () => {
    harness.clock.now = new Date("2026-06-01T15:00:00.000Z");

    const response = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "  The design is intended.  "]]);

    expect(response.status).toBe(303);
    expect(response.headers.get("Location")).toBe(`/sets/${SET_KEY}/#finding-${peppyFinding}`);
    const finding = (await readFindings(env.DB, SET_KEY)).find((candidate) => candidate.id === peppyFinding);
    expect(finding).toMatchObject({
      state: "will_not_fix",
      marked_by: "writer",
      marked_at: "2026-06-01T15:00:00.000Z",
      mark_reason: "The design is intended.",
    });
    expect(await readEvents(env.DB, SET_KEY)).toMatchObject([
      { finding_id: peppyFinding, event_type: "will_not_fix", actor: "writer", reason: "The design is intended." },
    ]);
  });

  it("updates the comment of each pull request of the set", async () => {
    await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(harness.github.commentsOf("peppy", 12)[0]?.body).toContain('"open_pr":0,"open_set":1');
    expect(harness.github.commentsOf("nodes-hub", 7)[0]?.body).toContain('"open_pr":1,"open_set":1');
    expect(harness.github.comments.size).toBe(2);
    expect(harness.github.requestsTo("POST", /\/statuses\//)).toEqual([]);
  });

  it("approves each pull request of the set at once when it marks the last open finding", async () => {
    await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);
    expect(harness.github.reviews).toEqual([]);

    const response = await harness.submit(WRITER, markPath(nodesFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(303);
    expect(harness.github.standingApprovals("peppy", 12)).toMatchObject([{ commit_id: sha("a") }]);
    expect(harness.github.standingApprovals("nodes-hub", 7)).toMatchObject([{ commit_id: sha("b") }]);
    expect((await readPulls(env.DB, SET_KEY)).map((pull) => pull.approved_sha)).toEqual([sha("b"), sha("a")]);
  });

  it("reads the permission of the user and the author of the pull request with a token for the repository of the finding", async () => {
    await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(harness.github.installationTokens[0]).toEqual({
      token: "ghs_installation_1",
      repositories: ["peppy"],
      permissions: { metadata: "read", pull_requests: "read" },
    });
    expect(harness.github.requestsTo("GET", /\/repos\/Peppy-bot\/peppy\/collaborators\/writer\/permission$/)).toHaveLength(1);
    expect(harness.github.requestsTo("GET", /\/repos\/Peppy-bot\/peppy\/pulls\/12$/)[0]?.authorization).toBe(
      "Bearer ghs_installation_1",
    );
    expect(harness.github.installationTokens[1]?.permissions).toEqual({ pull_requests: "write" });
  });

  it("is refused with 403 for the user who opened the pull request of the finding", async () => {
    harness.github.pull("peppy", 12).author = WRITER.login;

    const response = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(403);
    const page = await response.text();
    expect(page).toContain("You opened the pull request peppy#12");
    expect(page).toContain("Another user with write access to the repository peppy can mark this finding");
    expect(await stateOf(peppyFinding)).toBe("open");
    expect(await readEvents(env.DB, SET_KEY)).toEqual([]);
    expect(harness.github.requestsTo("PATCH", /\/issues\/comments\//)).toEqual([]);
    expect(harness.github.requestsTo("POST", /\/reviews$/)).toEqual([]);
  });

  it("knows the author of the pull request with no regard to the case of the login", async () => {
    harness.github.pull("peppy", 12).author = WRITER.login.toUpperCase();

    const response = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(403);
    expect(await stateOf(peppyFinding)).toBe("open");
  });

  it("is accepted for the author of another pull request of the set", async () => {
    harness.github.pull("nodes-hub", 7).author = WRITER.login;

    const response = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(303);
    expect(await stateOf(peppyFinding)).toBe("will_not_fix");
  });

  it("is refused with 403 for a user with no write access to the repository of the finding", async () => {
    const readOnly = await harness.submit(READER, markPath(peppyFinding), [["reason", "Intended."]]);
    const notCollaborator = await harness.submit(READER, markPath(nodesFinding), [["reason", "Intended."]]);
    const otherRepository = await harness.submit({ login: "peppy-only", id: 9 }, markPath(nodesFinding), [["reason", "Intended."]]);

    for (const response of [readOnly, notCollaborator, otherRepository]) {
      expect(response.status).toBe(403);
      expect(await response.text()).toContain("You need write access to the repository");
    }
    expect(await stateOf(peppyFinding)).toBe("open");
    expect(await stateOf(nodesFinding)).toBe("open");
    expect(harness.github.requestsTo("PATCH", /\/issues\/comments\//)).toEqual([]);
  });

  it.each(["maintain", "admin", "write"])("is accepted for a user with the permission %s", async (permission) => {
    harness.github.setPermission("peppy", "someone", permission);

    const response = await harness.submit({ login: "someone", id: 4 }, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(303);
  });

  it.each(["triage", "read", "none"])("is refused for a user with the permission %s", async (permission) => {
    harness.github.setPermission("peppy", "someone", permission);

    const response = await harness.submit({ login: "someone", id: 4 }, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(403);
  });

  it("is refused with 403 when the request does not come from the site", async () => {
    const send = (headers: Record<string, string>): Promise<Response> =>
      harness.browse(WRITER, markPath(peppyFinding), {
        method: "POST",
        headers: { "Content-Type": "application/x-www-form-urlencoded", ...headers },
        body: "reason=Intended.",
      });

    const answers = await Promise.all([
      send({}),
      send({ Origin: "https://evil.example" }),
      send({ Origin: "null" }),
      send({ Origin: "http://review.peppy.bot" }),
      send({ Origin: "https://review.peppy.bot.evil.example" }),
    ]);

    for (const answer of answers) {
      expect(answer.status).toBe(403);
    }
    expect(await stateOf(peppyFinding)).toBe("open");
    expect(harness.github.requests).toEqual([]);
  });

  it("needs a reason", async () => {
    const empty = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "   "]]);
    const absent = await harness.submit(WRITER, markPath(peppyFinding), []);
    const tooLong = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "r".repeat(2001)]]);

    expect([empty.status, absent.status, tooLong.status]).toEqual([400, 400, 400]);
    expect(await empty.text()).toContain("A &quot;Will not fix&quot; mark needs a reason.");
    expect(await stateOf(peppyFinding)).toBe("open");
  });

  it("answers 409 for a finding that is not open", async () => {
    await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    const again = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Another reason."]]);

    expect(again.status).toBe(409);
    expect((await readFindings(env.DB, SET_KEY)).find((finding) => finding.id === peppyFinding)?.mark_reason).toBe("Intended.");
    expect(await readEvents(env.DB, SET_KEY)).toHaveLength(1);
  });

  it("answers 404 for a finding that the set does not hold", async () => {
    const unknown = await harness.submit(WRITER, markPath("f_zzzzzzzzzzzzzzzzzzzz"), [["reason", "Intended."]]);
    const otherSet = await harness.submit(WRITER, `/sets/pull-peppy-12/findings/${peppyFinding}/mark`, [["reason", "Intended."]]);
    const badId = await harness.submit(WRITER, markPath("not-an-id"), [["reason", "Intended."]]);

    expect([unknown.status, otherSet.status, badId.status]).toEqual([404, 404, 404]);
    expect(await stateOf(peppyFinding)).toBe("open");
  });

  it("stores the mark and tells the faults when an update of GitHub fails", async () => {
    harness.github.failNext("PATCH", /\/issues\/comments\//, 500, 2 * GITHUB_CALL_ATTEMPTS);

    const response = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(502);
    const page = await response.text();
    expect(page).toContain("The change of the finding is stored.");
    expect(page).toContain("GitHub answered HTTP 500 to: update the summary comment");
    expect(await stateOf(peppyFinding)).toBe("will_not_fix");
  });

  it("answers 502 and changes nothing when GitHub does not give the permission of the user", async () => {
    harness.github.failNext("GET", /\/collaborators\//, 500, GITHUB_CALL_ATTEMPTS);

    const response = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(502);
    expect(await stateOf(peppyFinding)).toBe("open");
  });

  it("answers 502 and changes nothing when GitHub does not give the pull request of the finding", async () => {
    harness.github.failNext("GET", /\/pulls\/12$/, 500, GITHUB_CALL_ATTEMPTS);

    const response = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(502);
    expect(await stateOf(peppyFinding)).toBe("open");
  });
});

describe("a reopen", () => {
  beforeEach(async () => {
    await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);
    await harness.submit(WRITER, markPath(nodesFinding), [["reason", "Intended."]]);
    expect(harness.github.standingApprovals("peppy", 12)).toHaveLength(1);
    expect(harness.github.standingApprovals("nodes-hub", 7)).toHaveLength(1);
  });

  it("opens the finding again and dismisses the approvals of the App on each pull request of the set", async () => {
    const response = await harness.submit(WRITER, reopenPath(peppyFinding), [["reason", "It is a fault after all."]]);

    expect(response.status).toBe(303);
    expect(await stateOf(peppyFinding)).toBe("open");
    expect(harness.github.standingApprovals("peppy", 12)).toEqual([]);
    expect(harness.github.standingApprovals("nodes-hub", 7)).toEqual([]);
    expect(harness.github.reviews.filter((review) => review.login === BOT_LOGIN).map((review) => review.dismissal)).toEqual([
      "The review of the set has open findings.",
      "The review of the set has open findings.",
    ]);
    expect((await readPulls(env.DB, SET_KEY)).map((pull) => pull.approved_sha)).toEqual([null, null]);
    expect(harness.github.commentsOf("nodes-hub", 7)[0]?.body).toContain('"open_pr":0,"open_set":1');
  });

  it("is accepted for the user who opened the pull request of the finding, with a token for metadata alone", async () => {
    harness.github.pull("peppy", 12).author = WRITER.login;
    harness.github.requests.length = 0;
    harness.github.installationTokens.length = 0;

    const response = await harness.submit(WRITER, reopenPath(peppyFinding), []);

    expect(response.status).toBe(303);
    expect(await stateOf(peppyFinding)).toBe("open");
    expect(harness.github.installationTokens[0]?.permissions).toEqual({ metadata: "read" });
    expect(harness.github.requestsTo("GET", /\/pulls\/12$/).every((request) => request.authorization !== "Bearer ghs_installation_1")).toBe(true);
  });

  it("dismisses the approvals when GitHub fails the first call of a dismissal", async () => {
    harness.github.failNext("PUT", /\/pulls\/12\/reviews\/\d+\/dismissals$/, 502);
    harness.github.dropNext("PUT", /\/pulls\/7\/reviews\/\d+\/dismissals$/);

    const response = await harness.submit(WRITER, reopenPath(peppyFinding), []);

    expect(response.status).toBe(303);
    expect(harness.github.standingApprovals("peppy", 12)).toEqual([]);
    expect(harness.github.standingApprovals("nodes-hub", 7)).toEqual([]);
    expect(harness.github.requestsTo("PUT", /\/dismissals$/)).toHaveLength(4);
    expect((await readPulls(env.DB, SET_KEY)).map((pull) => pull.approved_sha)).toEqual([null, null]);
  });

  it("tells that the pull request is still approved, and how to try again, when GitHub fails each call of a dismissal", async () => {
    const [approval] = harness.github.standingApprovals("peppy", 12);
    harness.github.failNext("PUT", /\/pulls\/12\/reviews\/\d+\/dismissals$/, 502, GITHUB_CALL_ATTEMPTS);

    const response = await harness.submit(WRITER, reopenPath(peppyFinding), []);

    expect(response.status).toBe(502);
    const page = await response.text();
    expect(page).toContain("The change of the finding is stored.");
    expect(page).toContain(
      "The App could not dismiss its approval of peppy#12. The pull request is still approved. " +
        `GitHub answered HTTP 502 to: dismiss the approval ${approval?.id} of peppy#12. ${TRY_AGAIN}`,
    );
    expect(page).not.toContain("nodes-hub#7");
    expect(await stateOf(peppyFinding)).toBe("open");
    expect(harness.github.standingApprovals("peppy", 12)).toHaveLength(1);
    expect(harness.github.standingApprovals("nodes-hub", 7)).toEqual([]);
    expect((await readPulls(env.DB, SET_KEY)).map((pull) => [pull.repository, pull.approved_sha])).toEqual([
      ["nodes-hub", null],
      ["peppy", sha("a")],
    ]);
    const setPage = await (await harness.browse(WRITER, `/sets/${SET_KEY}/`)).text();
    expect(setPage).toContain('<span class="comment-badge state-approved">approved</span> by the App at <code>aaaaaaa</code>');
  });

  it("records the event with its reason and removes the mark", async () => {
    await harness.submit(WRITER, reopenPath(peppyFinding), [["reason", "It is a fault after all."]]);

    const finding = (await readFindings(env.DB, SET_KEY)).find((candidate) => candidate.id === peppyFinding);
    expect(finding).toMatchObject({ state: "open", marked_by: null, marked_at: null, mark_reason: null });
    expect((await readEvents(env.DB, SET_KEY)).at(-1)).toMatchObject({
      finding_id: peppyFinding,
      event_type: "reopened",
      actor: "writer",
      reason: "It is a fault after all.",
    });
  });

  it("needs no reason", async () => {
    const response = await harness.submit(WRITER, reopenPath(peppyFinding), []);

    expect(response.status).toBe(303);
    expect((await readEvents(env.DB, SET_KEY)).at(-1)).toMatchObject({ event_type: "reopened", reason: null });
  });

  it("is refused for a user with no write access, and for a request from another origin", async () => {
    const noAccess = await harness.submit(READER, reopenPath(peppyFinding), []);
    const otherOrigin = await harness.browse(WRITER, reopenPath(peppyFinding), {
      method: "POST",
      headers: { Origin: "https://evil.example", "Content-Type": "application/x-www-form-urlencoded" },
      body: "",
    });

    expect([noAccess.status, otherOrigin.status]).toEqual([403, 403]);
    expect(await stateOf(peppyFinding)).toBe("will_not_fix");
    expect(harness.github.standingApprovals("peppy", 12)).toHaveLength(1);
  });

  it("answers 409 for a finding that is not marked", async () => {
    await harness.submit(WRITER, reopenPath(peppyFinding), []);

    const again = await harness.submit(WRITER, reopenPath(peppyFinding), []);

    expect(again.status).toBe(409);
  });

  it("gives the state out of the set to a finding whose pull request left the set", async () => {
    await harness.postRound(setRound({ run: 101, pulls: [{ repository: "nodes-hub", number: 7, head: sha("b") }] }));

    await harness.submit(WRITER, reopenPath(peppyFinding), []);

    expect(await stateOf(peppyFinding)).toBe("out_of_set");
    expect(harness.github.standingApprovals("nodes-hub", 7)).toHaveLength(1);
  });
});

describe("a change of the set while the App approves a pull request", () => {
  beforeEach(async () => {
    await harness.submit(WRITER, markPath(peppyFinding), [["reason", "Intended."]]);
  });

  it("leaves no approval when another user reopens a finding before the approval lands", async () => {
    harness.github.runBefore("POST", /\/pulls\/12\/reviews$/, async () => {
      await reopenFinding(env.DB, {
        key: SET_KEY,
        findingId: peppyFinding,
        actor: "another-user",
        reason: null,
        now: "2026-06-01T12:00:01.000Z",
      });
    });

    const response = await harness.submit(WRITER, markPath(nodesFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(303);
    expect(harness.github.requestsTo("POST", /\/pulls\/12\/reviews$/)).toHaveLength(1);
    expect(harness.github.standingApprovals("peppy", 12)).toEqual([]);
    expect(harness.github.reviews.find((review) => review.number === 12)).toMatchObject({
      state: "DISMISSED",
      dismissal: "The review of the set changed while the App approved this pull request.",
    });
    const pulls = await readPulls(env.DB, SET_KEY);
    expect(pulls.find((pull) => pull.repository === "peppy")?.approved_sha).toBeNull();
  });

  it("tells that the pull request is still approved when GitHub fails each call of the dismissal of the new approval", async () => {
    harness.github.runBefore("POST", /\/pulls\/12\/reviews$/, async () => {
      await reopenFinding(env.DB, {
        key: SET_KEY,
        findingId: peppyFinding,
        actor: "another-user",
        reason: null,
        now: "2026-06-01T12:00:01.000Z",
      });
    });
    harness.github.failNext("PUT", /\/pulls\/12\/reviews\/\d+\/dismissals$/, 503, GITHUB_CALL_ATTEMPTS);

    const response = await harness.submit(WRITER, markPath(nodesFinding), [["reason", "Intended."]]);

    expect(response.status).toBe(502);
    const [approval] = harness.github.standingApprovals("peppy", 12);
    expect(approval?.commit_id).toBe(sha("a"));
    expect(await response.text()).toContain(
      "The App could not dismiss its approval of peppy#12. The pull request is still approved. " +
        `GitHub answered HTTP 503 to: dismiss the approval ${approval?.id} of peppy#12. ${TRY_AGAIN}`,
    );
    const pulls = await readPulls(env.DB, SET_KEY);
    expect(pulls.find((pull) => pull.repository === "peppy")).toMatchObject({
      approved_sha: sha("a"),
      approved_review_id: approval?.id,
    });
  });

  it("leaves no approval on a head that a new round does not read any more", async () => {
    harness.github.runBefore("POST", /\/pulls\/12\/reviews$/, async () => {
      const report = await parseRoundReport(
        setRound({ run: 101, pulls: [{ repository: "peppy", number: 12, head: sha("c") }, { repository: "nodes-hub", number: 7, head: sha("b") }] }),
      );
      await storeRound(env.DB, {
        report,
        snapshot: await readSet(env.DB, SET_KEY),
        newFindingId: () => "f_aaaaaaaaaaaaaaaaaaaa",
        now: "2026-06-01T12:00:01.000Z",
      });
    });

    await harness.submit(WRITER, markPath(nodesFinding), [["reason", "Intended."]]);

    expect(harness.github.standingApprovals("peppy", 12)).toEqual([]);
  });

  it("keeps the approval when the set does not change", async () => {
    await harness.submit(WRITER, markPath(nodesFinding), [["reason", "Intended."]]);

    expect(harness.github.standingApprovals("peppy", 12)).toHaveLength(1);
    expect(harness.github.requestsTo("PUT", /\/dismissals$/)).toEqual([]);
  });
});

describe("a request with a form that is not a form of the site", () => {
  it("is refused when the body is not URL-encoded", async () => {
    const response = await harness.browse(WRITER, markPath(peppyFinding), {
      method: "POST",
      headers: { Origin: ORIGIN, "Content-Type": "application/json" },
      body: JSON.stringify({ reason: "Intended." }),
    });

    expect(response.status).toBe(415);
    expect(await stateOf(peppyFinding)).toBe("open");
  });

  it("is refused when the body is too large", async () => {
    const response = await harness.submit(WRITER, markPath(peppyFinding), [["reason", "r".repeat(70_000)]]);

    expect(response.status).toBe(413);
  });
});

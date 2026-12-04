import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { MOVED_HEAD_MESSAGE, OPEN_FINDINGS_MESSAGE, appApprovalsOf, decideApproval, isApprovable, type ApprovalInput } from "../src/approval";
import { REPOSITORY_NAMES, type RepositoryName } from "../src/constants";
import { GITHUB_CALL_ATTEMPTS, type LivePull } from "../src/github";
import { readPulls } from "../src/store";
import { BOT_LOGIN } from "./fake-github";
import {
  SET_KEY,
  createHarness,
  failedReport,
  pullRound,
  readContext,
  resetStore,
  setRound,
  sha,
  type Harness,
} from "./harness";

const HEAD = sha("a");
const SET_REPOSITORIES: RepositoryName[] = [
  "peppy",
  "public-peppy-libs",
  "contracts-hub",
  "launchers-hub",
  "mcp-hub",
  "nodes-hub",
  "pairings-hub",
  "private-nodes-hub",
  "platform",
];
const OTHER_REPOSITORIES: RepositoryName[] = ["honez", "infraops", "landing-page", "peppy-superproject"];

function livePull(repository: RepositoryName, change: Partial<LivePull> = {}): LivePull {
  return {
    state: "open",
    draft: false,
    head_sha: HEAD,
    head_branch: "feat/gripper-force",
    head_is_fork: false,
    base_branch: repository === "peppy" ? "dev" : "main",
    ...change,
  };
}

function input(change: Partial<ApprovalInput> = {}): ApprovalInput {
  const repository = change.repository ?? "peppy";
  return {
    repository,
    live: livePull(repository),
    roundHead: HEAD,
    openFindings: 0,
    roundIsComplete: true,
    approvals: [],
    ...change,
  };
}

describe("the decision on the approval of the App", () => {
  it("names the 9 set repositories and the 4 others", () => {
    expect([...SET_REPOSITORIES, ...OTHER_REPOSITORIES].sort()).toEqual([...REPOSITORY_NAMES].sort());
  });

  it.each(REPOSITORY_NAMES)("approves a pull request of %s when no finding is open", (repository) => {
    expect(isApprovable(repository, livePull(repository), HEAD)).toBe(true);
    expect(decideApproval(input({ repository }))).toEqual({ action: "approve", commit_id: HEAD });
  });

  it("does not approve a draft", () => {
    expect(decideApproval(input({ live: livePull("peppy", { draft: true }) }))).toEqual({ action: "none" });
  });

  it("does not approve a pull request that goes into another branch", () => {
    expect(decideApproval(input({ live: livePull("peppy", { base_branch: "main" }) }))).toEqual({ action: "none" });
    expect(decideApproval(input({ repository: "platform", live: livePull("platform", { base_branch: "dev" }) }))).toEqual({ action: "none" });
  });

  it("does not approve a pull request whose head moved after the round read it", () => {
    expect(decideApproval(input({ live: livePull("peppy", { head_sha: sha("b") }) }))).toEqual({ action: "none" });
    expect(decideApproval(input({ roundHead: null }))).toEqual({ action: "none" });
  });

  it("does not approve a pull request that is closed or merged", () => {
    expect(decideApproval(input({ live: livePull("peppy", { state: "closed" }) }))).toEqual({ action: "none" });
    expect(decideApproval(input({ live: livePull("peppy", { state: "merged" }) }))).toEqual({ action: "none" });
  });

  it("keeps an approval of the App that exists already on the head", () => {
    const approvals = [
      { review_id: 1, commit_id: sha("9") },
      { review_id: 2, commit_id: HEAD },
    ];

    expect(decideApproval(input({ approvals }))).toEqual({ action: "keep", approval: { review_id: 2, commit_id: HEAD } });
  });

  it("dismisses each approval of the App when a finding is open", () => {
    const approvals = [
      { review_id: 1, commit_id: sha("9") },
      { review_id: 2, commit_id: HEAD },
    ];

    expect(decideApproval(input({ approvals, openFindings: 1 }))).toEqual({
      action: "dismiss",
      approvals,
      message: OPEN_FINDINGS_MESSAGE,
    });
    expect(decideApproval(input({ openFindings: 1 }))).toEqual({ action: "none" });
  });

  it("dismisses the approvals on another commit when the round is not complete", () => {
    const stale = { review_id: 1, commit_id: sha("9") };
    const current = { review_id: 2, commit_id: HEAD };

    expect(decideApproval(input({ approvals: [stale, current], roundIsComplete: false }))).toEqual({
      action: "dismiss",
      approvals: [stale],
      message: MOVED_HEAD_MESSAGE,
    });
    expect(decideApproval(input({ approvals: [current], roundIsComplete: false }))).toEqual({ action: "none" });
  });

  it("reads the approvals of the App alone from the reviews of GitHub", () => {
    const reviews = [
      { id: 1, author: BOT_LOGIN, state: "APPROVED", commit_id: HEAD },
      { id: 2, author: BOT_LOGIN, state: "DISMISSED", commit_id: HEAD },
      { id: 3, author: "a-person", state: "APPROVED", commit_id: HEAD },
      { id: 4, author: null, state: "APPROVED", commit_id: HEAD },
      { id: 5, author: BOT_LOGIN, state: "COMMENTED", commit_id: HEAD },
    ];

    expect(appApprovalsOf(reviews)).toEqual([{ review_id: 1, commit_id: HEAD }]);
  });
});

describe("the approvals that the service writes on GitHub", () => {
  let harness: Harness;

  beforeEach(async () => {
    await resetStore();
    harness = createHarness();
  });

  it("approves each pull request of a set of the 9 set repositories that has no finding", async () => {
    const pulls = SET_REPOSITORIES.map((repository, index) => ({ repository, number: index + 1, head: HEAD }));
    for (const pull of pulls) {
      harness.github.addPull(pull);
    }

    const response = await harness.postRound(setRound({ pulls }));

    expect(await response.json()).toMatchObject({ open: 0, github_errors: [] });
    for (const pull of pulls) {
      expect(harness.github.standingApprovals(pull.repository, pull.number)).toMatchObject([
        { commit_id: HEAD, body: `No finding of the review is open. [Open the review](https://review.peppy.bot/sets/${SET_KEY}/).` },
      ]);
    }
    expect((await readPulls(env.DB, SET_KEY)).every((pull) => pull.approved_sha === HEAD)).toBe(true);
  });

  it.each(OTHER_REPOSITORIES)("sets the status of a pull request of %s, which no set holds, and approves it when it has no finding", async (repository) => {
    harness.github.addPull({ repository, number: 3, head: HEAD });

    const response = await harness.postRound(pullRound({ pulls: [{ repository, number: 3, head: HEAD }] }));

    expect(response.status).toBe(201);
    expect(harness.github.statuses).toMatchObject([{ repository, sha: HEAD, state: "success", context: "open-code-review" }]);
    expect(harness.github.commentsOf(repository, 3)).toHaveLength(1);
    expect(harness.github.standingApprovals(repository, 3).map((review) => review.commit_id)).toEqual([HEAD]);
  });

  it.each(OTHER_REPOSITORIES)("does not approve a pull request of %s while one of its findings is open", async (repository) => {
    harness.github.addPull({ repository, number: 3, head: HEAD });

    await harness.postRound(pullRound({ pulls: [{ repository, number: 3, head: HEAD }], findings: [{ repository, number: 3 }] }));

    expect(harness.github.statuses).toMatchObject([{ repository, sha: HEAD, state: "success", context: "open-code-review" }]);
    expect(harness.github.standingApprovals(repository, 3)).toEqual([]);
  });

  it("approves no pull request of the set while one finding is open, and dismisses the approvals that stand", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
    const standing = harness.github.addReview({ repository: "nodes-hub", number: 7, login: BOT_LOGIN, state: "APPROVED", commit_id: sha("b") });
    const ofPerson = harness.github.addReview({ repository: "nodes-hub", number: 7, login: "a-person", state: "APPROVED", commit_id: sha("b") });

    await harness.postRound(
      setRound({
        pulls: [
          { repository: "peppy", number: 12, head: HEAD },
          { repository: "nodes-hub", number: 7, head: sha("b") },
        ],
        findings: [{ repository: "peppy", number: 12 }],
      }),
    );

    expect(harness.github.standingApprovals("peppy", 12)).toEqual([]);
    expect(standing).toMatchObject({ state: "DISMISSED", dismissal: "The review of the set has open findings." });
    expect(ofPerson.state).toBe("APPROVED");
    expect((await readPulls(env.DB, SET_KEY)).map((pull) => pull.approved_sha)).toEqual([null, null]);
  });

  it("approves the set when a round addresses its last open finding", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD });
    await harness.postRound(setRound({ run: 100, pulls: [{ repository: "peppy", number: 12, head: HEAD }], findings: [{ repository: "peppy", number: 12 }] }));
    const [finding] = (await readContext(harness)).findings;
    harness.github.pull("peppy", 12).head = sha("c");

    await harness.postRound(
      setRound({ run: 101, pulls: [{ repository: "peppy", number: 12, head: sha("c") }], verdicts: [{ id: finding?.id ?? "", verdict: "addressed" }] }),
    );

    expect(harness.github.standingApprovals("peppy", 12)).toMatchObject([{ commit_id: sha("c") }]);
  });

  it("does not approve a draft or a moved head, and approves a pull request of which the review read no changed file", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD, draft: true });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("f") });
    harness.github.addPull({ repository: "mcp-hub", number: 5, head: HEAD });
    harness.github.addPull({ repository: "platform", number: 9, head: HEAD });

    await harness.postRound(
      setRound({
        pulls: [
          { repository: "peppy", number: 12, head: HEAD, draft: true },
          { repository: "nodes-hub", number: 7, head: sha("b") },
          { repository: "mcp-hub", number: 5, head: HEAD, reviewed: false },
          { repository: "platform", number: 9, head: HEAD },
        ],
      }),
    );

    expect(harness.github.reviews.map((review) => review.repository).sort()).toEqual(["mcp-hub", "platform"]);
    expect((await readPulls(env.DB, SET_KEY)).map((pull) => [pull.repository, pull.approved_sha])).toEqual([
      ["mcp-hub", HEAD],
      ["nodes-hub", null],
      ["peppy", null],
      ["platform", HEAD],
    ]);
  });

  it("does not approve again a head that the App approved already", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD });
    const round = setRound({ pulls: [{ repository: "peppy", number: 12, head: HEAD }] });
    await harness.postRound(round);

    await harness.postRound(round);

    expect(harness.github.requestsTo("POST", /\/pulls\/12\/reviews$/)).toHaveLength(1);
    expect(harness.github.standingApprovals("peppy", 12)).toHaveLength(1);
  });

  it("does not approve after a round with a pull request whose status is failure, and dismisses the approval of a moved head", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
    const onOldHead = harness.github.addReview({ repository: "peppy", number: 12, login: BOT_LOGIN, state: "APPROVED", commit_id: sha("9") });
    const onLiveHead = harness.github.addReview({ repository: "nodes-hub", number: 7, login: BOT_LOGIN, state: "APPROVED", commit_id: sha("b") });

    await harness.postRound(
      setRound({
        pulls: [
          { repository: "peppy", number: 12, head: HEAD, status: { state: "failure", description: "The review did not read each changed file." } },
          { repository: "nodes-hub", number: 7, head: sha("b") },
        ],
      }),
    );

    expect(harness.github.statuses.map((status) => [status.repository, status.state]).sort()).toEqual([
      ["nodes-hub", "success"],
      ["peppy", "failure"],
    ]);
    expect(onOldHead).toMatchObject({ state: "DISMISSED", dismissal: "The review did not complete on the head of this pull request." });
    expect(onLiveHead.state).toBe("APPROVED");
    expect(harness.github.requestsTo("POST", /\/reviews$/)).toEqual([]);
  });

  it("dismisses the approval of a head that moved when a review does not complete, and keeps the approval of the live head", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
    await harness.postRound(
      setRound({ run: 100, pulls: [{ repository: "peppy", number: 12, head: HEAD }, { repository: "nodes-hub", number: 7, head: sha("b") }] }),
    );
    expect(harness.github.standingApprovals("peppy", 12)).toHaveLength(1);
    harness.github.pull("peppy", 12).head = sha("c");

    await harness.postFailed(failedReport({ run: 101, pulls: [{ repository: "peppy", number: 12 }, { repository: "nodes-hub", number: 7 }] }));

    expect(harness.github.standingApprovals("peppy", 12)).toEqual([]);
    expect(harness.github.standingApprovals("nodes-hub", 7)).toHaveLength(1);
    expect(harness.github.requestsTo("POST", /\/reviews$/)).toHaveLength(2);
  });

  it("does not set the status of a pull request that goes into another branch, and does not approve it", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD, base: "release" });

    await harness.postRound(pullRound({ pulls: [{ repository: "peppy", number: 12, head: HEAD, base_branch: "release" }] }));

    expect(harness.github.statuses).toEqual([]);
    expect(harness.github.reviews).toEqual([]);
    expect(harness.github.commentsOf("peppy", 12)).toHaveLength(1);
  });

  it("makes one token for the repositories and the permissions of the updates of a round alone", async () => {
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });

    await harness.postRound(
      setRound({ pulls: [{ repository: "peppy", number: 12, head: HEAD }, { repository: "nodes-hub", number: 7, head: sha("b") }] }),
    );

    expect(harness.github.installationTokens).toEqual([
      { token: "ghs_installation_1", repositories: ["nodes-hub", "peppy"], permissions: { pull_requests: "write", statuses: "write" } },
    ]);
  });
});

describe("a fault of GitHub after a round is stored", () => {
  let harness: Harness;

  beforeEach(async () => {
    await resetStore();
    harness = createHarness();
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD });
    harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
  });

  const round = (): Record<string, unknown> =>
    setRound({
      pulls: [{ repository: "peppy", number: 12, head: HEAD }, { repository: "nodes-hub", number: 7, head: sha("b") }],
      findings: [{ repository: "peppy", number: 12, title: "Secret title", body: "Secret body" }],
    });

  it("keeps the round and gives the fault with no content of a finding", async () => {
    harness.github.failNext("POST", /\/repos\/Peppy-bot\/peppy\/statuses\//, 500);
    harness.github.failNext("POST", /\/repos\/Peppy-bot\/nodes-hub\/issues\/7\/comments/, 403);

    const response = await harness.postRound(round());

    expect(response.status).toBe(201);
    const answer = (await response.json()) as { round: number; github_errors: string[] };
    expect(answer.round).toBe(1);
    expect(answer.github_errors.sort()).toEqual([
      "GitHub answered HTTP 403 to: create the summary comment of nodes-hub#7.",
      `GitHub answered HTTP 500 to: set the status of peppy at ${HEAD.slice(0, 7)}.`,
    ]);
    expect((await readContext(harness)).round).toBe(1);
    expect(harness.github.commentsOf("peppy", 12)).toHaveLength(1);
    expect(harness.github.statuses.map((status) => status.repository)).toEqual(["nodes-hub"]);
  });

  it("keeps the status of a refusal whose body is not JSON", async () => {
    harness.github.failNext("POST", /\/repos\/Peppy-bot\/peppy\/issues\/12\/comments/, 502, 1, "<html>Bad Gateway</html>");

    const response = await harness.postRound(round());

    expect(((await response.json()) as { github_errors: string[] }).github_errors).toEqual([
      "GitHub answered HTTP 502 to: create the summary comment of peppy#12.",
    ]);
  });

  it("tells that GitHub gave no usable answer when an answer has another form", async () => {
    harness.github.failNext("GET", /\/repos\/Peppy-bot\/peppy\/pulls\/12$/, 200, 1, '{"state":"open"}');

    const response = await harness.postRound(round());

    expect(((await response.json()) as { github_errors: string[] }).github_errors).toEqual([
      "GitHub gave no usable answer to: read the pull request peppy#12.",
    ]);
  });

  it("gives one fault and writes nothing when the App cannot get a token", async () => {
    harness.github.failNext("POST", /\/access_tokens$/, 503);

    const response = await harness.postRound(round());

    expect(response.status).toBe(201);
    expect(((await response.json()) as { github_errors: string[] }).github_errors).toEqual([
      "GitHub answered HTTP 503 to: make an installation token of the App.",
    ]);
    expect(harness.github.comments.size).toBe(0);
    expect(harness.github.requestsTo("POST", /\/access_tokens$/)).toHaveLength(1);
  });

  it("does the updates when the same round is sent again", async () => {
    harness.github.failNext("GET", /\/repos\/Peppy-bot\/peppy\/pulls\/12$/, 502, GITHUB_CALL_ATTEMPTS);
    const first = await harness.postRound(round());
    expect(((await first.json()) as { github_errors: string[] }).github_errors).toEqual([
      "GitHub answered HTTP 502 to: read the pull request peppy#12.",
    ]);

    const again = await harness.postRound(round());

    expect(again.status).toBe(200);
    expect(((await again.json()) as { github_errors: string[] }).github_errors).toEqual([]);
    expect(harness.github.commentsOf("peppy", 12)).toHaveLength(1);
  });

  it("makes a new summary comment when GitHub does not hold the stored one", async () => {
    await harness.postRound(round());
    const [first] = harness.github.commentsOf("peppy", 12);
    harness.github.comments.delete(first?.id ?? 0);

    await harness.postRound({ ...round(), run: { id: 101, attempt: 1, url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/101" }, findings: [] });

    const comments = harness.github.commentsOf("peppy", 12);
    expect(comments).toHaveLength(1);
    expect(comments[0]?.id).not.toBe(first?.id);
    const stored = await env.DB.prepare("SELECT summary_comment_id FROM set_pull_requests WHERE repository = 'peppy'").first<{ summary_comment_id: number }>();
    expect(stored?.summary_comment_id).toBe(comments[0]?.id);
  });
});

describe("a call to GitHub after a fault of GitHub", () => {
  const PULL = /\/repos\/Peppy-bot\/peppy\/pulls\/12$/;
  let harness: Harness;

  beforeEach(async () => {
    await resetStore();
    harness = createHarness();
    harness.github.addPull({ repository: "peppy", number: 12, head: HEAD });
  });

  const round = (run = 100): Record<string, unknown> =>
    setRound({ run, pulls: [{ repository: "peppy", number: 12, head: HEAD }] });

  async function githubErrorsOf(response: Response): Promise<string[]> {
    return ((await response.json()) as { github_errors: string[] }).github_errors;
  }

  it("is sent again after an answer of 500 or more, and after no answer", async () => {
    harness.github.failNext("GET", PULL, 503);
    harness.github.dropNext("GET", PULL);

    const response = await harness.postRound(round());

    expect(await githubErrorsOf(response)).toEqual([]);
    expect(harness.github.requestsTo("GET", PULL)).toHaveLength(3);
    expect(harness.github.commentsOf("peppy", 12)).toHaveLength(1);
    expect(harness.github.standingApprovals("peppy", 12)).toHaveLength(1);
  });

  it("gives the fault of the last call when each call fails", async () => {
    harness.github.failNext("GET", PULL, 502, GITHUB_CALL_ATTEMPTS);

    const response = await harness.postRound(round());

    expect(await githubErrorsOf(response)).toEqual(["GitHub answered HTTP 502 to: read the pull request peppy#12."]);
    expect(harness.github.requestsTo("GET", PULL)).toHaveLength(GITHUB_CALL_ATTEMPTS);
  });

  it("tells that GitHub gave no usable answer when no call gets an answer", async () => {
    harness.github.dropNext("GET", PULL, GITHUB_CALL_ATTEMPTS);

    const response = await harness.postRound(round());

    expect(await githubErrorsOf(response)).toEqual(["GitHub gave no usable answer to: read the pull request peppy#12."]);
    expect(harness.github.requestsTo("GET", PULL)).toHaveLength(GITHUB_CALL_ATTEMPTS);
  });

  it("is not sent again after a refusal below 500", async () => {
    harness.github.failNext("GET", PULL, 404);

    const response = await harness.postRound(round());

    expect(await githubErrorsOf(response)).toEqual(["GitHub answered HTTP 404 to: read the pull request peppy#12."]);
    expect(harness.github.requestsTo("GET", PULL)).toHaveLength(1);
  });

  it("updates the summary comment after a fault of GitHub, and makes no second comment", async () => {
    await harness.postRound(round(100));
    harness.github.failNext("PATCH", /\/issues\/comments\/\d+$/, 500);

    const response = await harness.postRound(round(101));

    expect(await githubErrorsOf(response)).toEqual([]);
    expect(harness.github.requestsTo("PATCH", /\/issues\/comments\/\d+$/)).toHaveLength(2);
    expect(harness.github.requestsTo("POST", /\/issues\/12\/comments$/)).toHaveLength(1);
    expect(harness.github.commentsOf("peppy", 12).map((comment) => comment.body.split("\n")[3])).toEqual([
      "Set `feat/gripper-force`, round 2, head `aaaaaaa`.",
    ]);
  });

  it("finds the installation of the App after a fault of GitHub", async () => {
    harness.github.failNext("GET", /\/orgs\/Peppy-bot\/installation$/, 502);

    const response = await harness.postRound(round());

    expect(await githubErrorsOf(response)).toEqual([]);
    expect(harness.github.installationTokens).toHaveLength(1);
  });

  it("is never sent again for a POST", async () => {
    harness.github.failNext("POST", /\/statuses\//, 502);
    harness.github.dropNext("POST", /\/issues\/12\/comments$/);
    harness.github.failNext("POST", /\/pulls\/12\/reviews$/, 500);

    const response = await harness.postRound(round());

    expect((await githubErrorsOf(response)).sort()).toEqual([
      "GitHub answered HTTP 500 to: approve peppy#12.",
      `GitHub answered HTTP 502 to: set the status of peppy at ${HEAD.slice(0, 7)}.`,
      "GitHub gave no usable answer to: create the summary comment of peppy#12.",
    ]);
    expect(harness.github.requestsTo("POST", /\/statuses\//)).toHaveLength(1);
    expect(harness.github.requestsTo("POST", /\/issues\/12\/comments$/)).toHaveLength(1);
    expect(harness.github.requestsTo("POST", /\/pulls\/12\/reviews$/)).toHaveLength(1);
    expect(harness.github.reviews).toEqual([]);
  });
});

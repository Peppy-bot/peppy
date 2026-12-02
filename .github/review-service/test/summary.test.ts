import { beforeEach, describe, expect, it } from "vitest";
import { CATEGORIES, SEVERITIES } from "../src/constants";
import type { SetKey } from "../src/keys";
import { MAX_BADGES, badgeImage, codeSpan, renderSummaryComment, stateMarker, type SummaryInput } from "../src/summary";
import { SET_KEY, WRITER, createHarness, failedReport, pullRound, readContext, resetStore, setRound, sha, type Harness } from "./harness";

const CONTRACT_KEY = "set-feat-gripper-force-0123456789ab" as SetKey;
const HEAD = `abc1234${"0".repeat(33)}`;
const PULL_URL = "https://review.peppy.bot/sets/set-feat-gripper-force-0123456789ab/#pull-peppy-12";

function input(change: Partial<SummaryInput> = {}): SummaryInput {
  return {
    key: CONTRACT_KEY,
    repository: "peppy",
    number: 12,
    kind: "set",
    branch: "feat/gripper-force",
    round: 4,
    head: HEAD,
    status: "success",
    reviewed: true,
    openOfPull: [
      { severity: "low", category: "documentation", count: 1 },
      { severity: "high", category: "bug", count: 1 },
      { severity: "low", category: "security", count: 1 },
    ],
    openOfSet: 4,
    ...change,
  };
}

describe("the summary comment", () => {
  it("is the comment of the contract, byte for byte", () => {
    expect(renderSummaryComment(input())).toBe(
      [
        "<!-- ocr-summary -->",
        "### OpenCodeReview",
        "",
        "Set `feat/gripper-force`, round 4, head `abc1234`.",
        "",
        "**Full review:** [https://review.peppy.bot/sets/set-feat-gripper-force-0123456789ab/](https://review.peppy.bot/sets/set-feat-gripper-force-0123456789ab/). Only members of the teams `peppy-devs` and `peppy-super-admin` can open it.",
        "",
        "Open findings of this pull request: 3.",
        "",
        `[![bug · high](https://img.shields.io/badge/bug-high-red)](${PULL_URL}) ` +
          `[![security · low](https://img.shields.io/badge/security-low-green)](${PULL_URL}) ` +
          `[![documentation · low](https://img.shields.io/badge/documentation-low-green)](${PULL_URL})`,
        "",
        "Open findings in the other pull requests of the set: 1.",
        "",
        `<!-- ocr-state:v1 {"key":"set-feat-gripper-force-0123456789ab","round":4,"head":"${HEAD}","open_pr":3,"open_set":4,"status":"success","url":"https://review.peppy.bot/sets/set-feat-gripper-force-0123456789ab/"} -->`,
      ].join("\n"),
    );
  });

  it("has the marker as its last line, with the keys in the order of the contract", () => {
    const lastLine = renderSummaryComment(input()).split("\n").at(-1) ?? "";
    const json = /^<!-- ocr-state:v1 (\{.*\}) -->$/.exec(lastLine)?.[1] ?? "";

    expect(lastLine).toBe(stateMarker(input()));
    expect(Object.keys(JSON.parse(json) as object)).toEqual(["key", "round", "head", "open_pr", "open_set", "status", "url"]);
  });

  it("starts with another first line for a pull request alone", () => {
    const comment = renderSummaryComment(input({ kind: "pull", branch: null, key: "pull-infraops-3" as SetKey }));

    expect(comment.split("\n")[3]).toBe("Pull request alone, round 4, head `abc1234`.");
    expect(comment).toContain('"key":"pull-infraops-3"');
  });

  it("tells that the review did not complete, and keeps the badges of the newest round", () => {
    const comment = renderSummaryComment(input({ status: "failed" }));

    expect(comment).toContain("The newest review did not complete. Open the full review to see the cause.");
    expect(comment).toContain(`[![bug · high](https://img.shields.io/badge/bug-high-red)](${PULL_URL})`);
    expect(comment).toContain('"status":"failed"');
    expect(comment.split("\n")[5]).toBe(
      "**Full review:** [https://review.peppy.bot/sets/set-feat-gripper-force-0123456789ab/](https://review.peppy.bot/sets/set-feat-gripper-force-0123456789ab/). Only members of the teams `peppy-devs` and `peppy-super-admin` can open it.",
    );
  });

  it("has no count and no badge when the set has no round", () => {
    const comment = renderSummaryComment(input({ status: "failed", round: 0, openOfPull: [], openOfSet: 0 }));

    expect(comment.split("\n")[3]).toBe("Set `feat/gripper-force`, no round, head `abc1234`.");
    expect(comment.split("\n")[5]).toMatch(/^\*\*Full review:\*\* \[https:\/\/review\.peppy\.bot\/sets\/set-feat-gripper-force-0123456789ab\/\]/);
    expect(comment).toContain("The newest review did not complete. Open the full review to see the cause.");
    expect(comment).not.toContain("Open findings of this pull request");
    expect(comment).not.toContain("img.shields.io");
    expect(comment).not.toContain("other pull requests");
    expect(comment).toContain('"round":0');
    expect(comment).toContain('"status":"failed"');
  });

  it("gives each kind of finding the badge of OpenCodeReview, in the color of its severity", () => {
    expect(badgeImage({ category: "maintainability", severity: "critical" })).toBe(
      "![maintainability · critical](https://img.shields.io/badge/maintainability-critical-darkred)",
    );
    expect(badgeImage({ category: "bug", severity: "high" })).toBe("![bug · high](https://img.shields.io/badge/bug-high-red)");
    expect(badgeImage({ category: "performance", severity: "medium" })).toBe(
      "![performance · medium](https://img.shields.io/badge/performance-medium-orange)",
    );
    expect(badgeImage({ category: "other", severity: "low" })).toBe("![other · low](https://img.shields.io/badge/other-low-green)");
  });

  it("puts each category and each severity in its badge with no escape", () => {
    for (const value of [...CATEGORIES, ...SEVERITIES]) {
      expect(value).toMatch(/^[a-z]+$/);
    }
    for (const category of CATEGORIES) {
      for (const severity of SEVERITIES) {
        expect(badgeImage({ category, severity })).toMatch(
          new RegExp(`^!\\[${category} · ${severity}\\]\\(https://img\\.shields\\.io/badge/${category}-${severity}-(darkred|red|orange|green)\\)$`),
        );
      }
    }
  });

  it("shows one badge for each open finding, the most severe first, then in the order of the categories", () => {
    const comment = renderSummaryComment(
      input({
        openOfPull: [
          { severity: "low", category: "bug", count: 1 },
          { severity: "medium", category: "style", count: 2 },
          { severity: "critical", category: "security", count: 1 },
          { severity: "medium", category: "test", count: 1 },
        ],
      }),
    );

    expect(Array.from(comment.matchAll(/\[!\[([a-z]+ · [a-z]+)\]/g), (match) => match[1])).toEqual([
      "security · critical",
      "test · medium",
      "style · medium",
      "style · medium",
      "bug · low",
    ]);
    expect(comment).toContain("Open findings of this pull request: 5.");
    expect(comment).toContain('"open_pr":5,"open_set":4');
  });

  it("shows the count and no badge when the pull request has no open finding", () => {
    const comment = renderSummaryComment(input({ openOfPull: [], openOfSet: 2 }));

    expect(comment).toContain("Open findings of this pull request: 0.");
    expect(comment).toContain("Open findings in the other pull requests of the set: 2.");
    expect(comment).not.toContain("img.shields.io");
  });

  it(`shows ${MAX_BADGES} badges at most, and the count of the other open findings`, () => {
    const comment = renderSummaryComment(
      input({
        openOfPull: [
          { severity: "low", category: "style", count: MAX_BADGES + 25 },
          { severity: "critical", category: "bug", count: 5 },
        ],
        openOfSet: 200,
      }),
    );
    const badges = Array.from(comment.matchAll(/\[!\[([a-z]+ · [a-z]+)\]/g), (match) => match[1]);

    expect(badges).toHaveLength(MAX_BADGES);
    expect(badges.slice(0, 6)).toEqual([...Array<string>(5).fill("bug · critical"), "style · low"]);
    expect(comment).toContain(`Open findings of this pull request: ${MAX_BADGES + 30}.`);
    expect(comment).toContain("The review shows the other 30 open findings of this pull request.");
    expect(comment).toContain(`"open_pr":${MAX_BADGES + 30}`);
  });

  it("stays below the size limit of a GitHub comment with the longest names", () => {
    const comment = renderSummaryComment(
      input({
        key: `set-${"a".repeat(40)}-0123456789ab` as SetKey,
        repository: "private-nodes-hub",
        number: 999_999_999,
        branch: "`".repeat(255),
        openOfPull: [{ severity: "critical", category: "maintainability", count: 10_000 }],
        openOfSet: 20_000,
      }),
    );

    expect(comment.length).toBeLessThan(65_536);
  });

  it("tells that the review read no changed file of the pull request", () => {
    expect(renderSummaryComment(input({ reviewed: false }))).toContain(
      "\n\nThe review read no changed file of this pull request.\n\n",
    );
    expect(renderSummaryComment(input())).not.toContain("read no changed file");
    expect(renderSummaryComment(input({ reviewed: false }))).not.toContain("approve");
  });

  it("keeps a branch name with backticks in one code span", () => {
    expect(codeSpan("plain")).toBe("`plain`");
    expect(codeSpan("a`b")).toBe("``a`b``");
    expect(codeSpan("`edge`")).toBe("`` `edge` ``");
    expect(codeSpan("a``b`c")).toBe("```a``b`c```");
  });

  it("holds no end of a comment in the marker for any branch name", () => {
    const comment = renderSummaryComment(input({ branch: "x-->`<!--y" }));
    const lastLine = comment.split("\n").at(-1) ?? "";

    expect(lastLine.match(/-->/g)).toHaveLength(1);
    expect(lastLine.endsWith(" -->")).toBe(true);
  });
});

describe("what the service sends to GitHub", () => {
  let harness: Harness;
  const secrets = {
    title: "TITLE-OF-A-PRIVATE-FINDING",
    body: "BODY-OF-A-PRIVATE-FINDING",
    path: "private/dir/secret_file.rs",
    excerpt: "EXCERPT-OF-PRIVATE-CODE",
    suggestion: "SUGGESTION-OF-PRIVATE-CODE",
    warning: "WARNING-ABOUT-PRIVATE-CODE",
    place: "private/dir/other_file.rs:10",
    error: "The Claude login is at its usage limit.",
    reason: "REASON-OF-THE-MARK",
  };

  beforeEach(async () => {
    await resetStore();
    harness = createHarness();
    harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
    harness.github.addPull({ repository: "private-nodes-hub", number: 7, head: sha("b") });
    harness.github.setPermission("private-nodes-hub", WRITER.login, "write");
  });

  function round(run: number): Record<string, unknown> {
    return setRound({
      run,
      pulls: [
        { repository: "peppy", number: 12, head: sha("a") },
        {
          repository: "private-nodes-hub",
          number: 7,
          head: sha("b"),
          warnings: [{ place: secrets.place, kind: "behavior change", message: secrets.warning }],
        },
      ],
      findings: [
        {
          repository: "private-nodes-hub",
          number: 7,
          path: secrets.path,
          title: secrets.title,
          body: secrets.body,
          excerpt: { start_line: 1, lines: [secrets.excerpt] },
          suggestion: { lines: [secrets.suggestion] },
        },
      ],
    });
  }

  it("never holds the text, the path, the excerpt or the suggestion of a finding", async () => {
    await harness.postRound(round(100));
    const [finding] = (await readContext(harness)).findings;
    await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${finding?.id}/mark`, [["reason", secrets.reason]]);
    await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${finding?.id}/reopen`, [["reason", secrets.reason]]);
    await harness.postFailed(
      failedReport({ run: 101, pulls: [{ repository: "peppy", number: 12 }, { repository: "private-nodes-hub", number: 7 }] }),
    );
    await harness.postRound({ ...round(102), findings: [], verdicts: [{ id: finding?.id, verdict: "addressed" }] });

    expect(harness.github.statuses.length).toBeGreaterThan(0);
    expect(harness.github.reviews.length).toBeGreaterThan(0);
    expect(harness.github.requests.length).toBeGreaterThan(20);
    for (const request of harness.github.requests) {
      for (const secret of [...Object.values(secrets), finding?.id ?? "no id"]) {
        expect(`${request.url}\n${request.text}`, `${request.method} ${request.target}`).not.toContain(secret);
      }
    }
  });

  it("writes one comment for each pull request with the badges of that pull request", async () => {
    await harness.postRound(round(100));

    const [ofPeppy] = harness.github.commentsOf("peppy", 12);
    const [ofPrivate] = harness.github.commentsOf("private-nodes-hub", 7);
    expect(harness.github.comments.size).toBe(2);
    expect(ofPeppy?.body).toContain(`"head":"${sha("a")}","open_pr":0,"open_set":1,"status":"success"`);
    expect(ofPeppy?.body).toContain("Open findings in the other pull requests of the set: 1.");
    expect(ofPrivate?.body).toContain(`"head":"${sha("b")}","open_pr":1,"open_set":1,"status":"success"`);
    expect(ofPrivate?.body).toContain(
      `[![bug · high](https://img.shields.io/badge/bug-high-red)](https://review.peppy.bot/sets/${SET_KEY}/#pull-private-nodes-hub-7)`,
    );
    expect(ofPeppy?.body).toContain("Open findings of this pull request: 0.");
    expect(ofPeppy?.body).not.toContain("img.shields.io");
    expect(ofPrivate?.body).toContain("Set `feat/gripper-force`, round 1, head `bbbbbbb`.");
  });

  it("gives the link to the page of the set, which the sign-in comes back to", async () => {
    await harness.postRound(round(100));

    const [comment] = harness.github.commentsOf("peppy", 12);
    const link = /^\*\*Full review:\*\* \[([^\]]+)\]\(([^)]+)\)/m.exec(comment?.body ?? "");
    const path = new URL(link?.[2] ?? "https://review.peppy.bot/").pathname;
    const signedOut = await harness.fetch(path);
    const signedIn = await harness.browse(WRITER, path);

    expect(link?.[1]).toBe(`https://review.peppy.bot/sets/${SET_KEY}/`);
    expect(link?.[2]).toBe(link?.[1]);
    expect(signedOut.headers.get("Location")).toBe(`/auth/login?return_to=${encodeURIComponent(`/sets/${SET_KEY}/`)}`);
    expect(signedIn.status).toBe(200);
    const page = await signedIn.text();
    expect(page).toContain('id="pull-peppy-12"');
    expect(page).toContain('id="pull-private-nodes-hub-7"');
  });

  it("links each badge to the section of its pull request on the page of the set", async () => {
    await harness.postRound(round(100));

    const [comment] = harness.github.commentsOf("private-nodes-hub", 7);
    const [link] = Array.from(comment?.body.matchAll(/\]\((https:\/\/review\.peppy\.bot[^)]*#[^)]*)\)/g) ?? [], (match) => match[1]);
    const anchor = new URL(link ?? "https://review.peppy.bot/").hash.slice(1);
    const page = await (await harness.browse(WRITER, new URL(link ?? "https://review.peppy.bot/").pathname)).text();

    expect(anchor).toBe("pull-private-nodes-hub-7");
    expect(page).toContain(`<section class="comments-section" id="${anchor}">`);
  });

  it("gives the status of each pull request the state and the description of the round, and the round as its target", async () => {
    await harness.postRound(round(100));

    expect(harness.github.statuses).toContainEqual({
      repository: "peppy",
      sha: sha("a"),
      state: "success",
      description: "The review of this head is complete.",
      context: "open-code-review",
      target_url: `https://review.peppy.bot/sets/${SET_KEY}/rounds/1/`,
    });
  });

  it("writes the comment of a failed report with the live head when the set has no round", async () => {
    harness.github.pull("peppy", 12).head = sha("e");

    await harness.postFailed(failedReport({ run: 100, pulls: [{ repository: "peppy", number: 12 }] }));

    const [comment] = harness.github.commentsOf("peppy", 12);
    expect(comment?.body).toContain("Set `feat/gripper-force`, no round, head `eeeeeee`.");
    expect(comment?.body).toContain(`{"key":"${SET_KEY}","round":0,"head":"${sha("e")}","open_pr":0,"open_set":0,"status":"failed"`);
  });

  it("writes the comment of a failed report with the head and the counts of the newest round", async () => {
    await harness.postRound(round(100));
    harness.github.pull("private-nodes-hub", 7).head = sha("e");

    await harness.postFailed(failedReport({ run: 101, pulls: [{ repository: "private-nodes-hub", number: 7 }] }));

    const [comment] = harness.github.commentsOf("private-nodes-hub", 7);
    expect(comment?.body).toContain(`"round":1,"head":"${sha("b")}","open_pr":1,"open_set":1,"status":"failed"`);
    expect(harness.github.commentsOf("private-nodes-hub", 7)).toHaveLength(1);
  });

  it("keeps one comment on a pull request that gets another key", async () => {
    await harness.postRound(setRound({ run: 100, pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));
    const [first] = harness.github.commentsOf("peppy", 12);
    harness.github.pull("peppy", 12).base = "release";

    await harness.postRound(pullRound({ run: 101, pulls: [{ repository: "peppy", number: 12, head: sha("a"), base_branch: "release" }] }));
    await harness.postRound(pullRound({ run: 102, pulls: [{ repository: "peppy", number: 12, head: sha("a"), base_branch: "release" }] }));

    const comments = harness.github.commentsOf("peppy", 12);
    expect(comments.map((comment) => comment.id)).toEqual([first?.id]);
    expect(comments[0]?.body).toContain("Pull request alone, round 2, head `aaaaaaa`.");
    expect(comments[0]?.body).toContain('"key":"pull-peppy-12","round":2');
    expect(harness.github.requestsTo("POST", /\/issues\/12\/comments$/)).toHaveLength(1);
  });

  it("writes the comment of a pull request alone", async () => {
    harness.github.addPull({ repository: "landing-page", number: 4, head: sha("c") });

    await harness.postRound(pullRound({ pulls: [{ repository: "landing-page", number: 4, head: sha("c") }] }));

    expect(harness.github.commentsOf("landing-page", 4)[0]?.body).toContain("Pull request alone, round 1, head `ccccccc`.");
  });
});

import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { CONTENT_SECURITY_POLICY } from "../src/http";
import { escapeHtml, html } from "../src/pages/html";
import { findingsOfRound } from "../src/pages/round";
import { readFindings } from "../src/store";
import {
  READ_TOKEN,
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

const HOSTILE = `<script>alert("x")</script><img src=x onerror='alert(1)'>&amp;`;
const HOSTILE_ESCAPED = "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;&lt;img src=x onerror=&#39;alert(1)&#39;&gt;&amp;amp;";

let harness: Harness;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
  harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
  harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
  harness.github.setPermission("peppy", WRITER.login, "write");
});

async function page(path: string): Promise<string> {
  const response = await harness.browse(WRITER, path);
  expect(response.status, path).toBe(200);
  return response.text();
}

describe("the HTML template", () => {
  it("escapes each value", () => {
    expect(escapeHtml(`&<>"'`)).toBe("&amp;&lt;&gt;&quot;&#39;");
    expect(html`<p title="${'"><script>'}">${"<b>"}${7}${null}${undefined}${false}</p>`.text).toBe(
      '<p title="&quot;&gt;&lt;script&gt;">&lt;b&gt;7</p>',
    );
  });

  it("keeps the HTML of a nested template and escapes the values of a list", () => {
    const items = ["<a>", "b"].map((item) => html`<li>${item}</li>`);

    expect(html`<ul>${items}${["<x>", html`<i>y</i>`]}</ul>`.text).toBe("<ul><li>&lt;a&gt;</li><li>b</li>&lt;x&gt;<i>y</i></ul>");
  });
});

describe("the pages with hostile text of a review", () => {
  beforeEach(async () => {
    await harness.postRound(
      setRound({
        pulls: [
          {
            repository: "peppy",
            number: 12,
            head: sha("a"),
            status: { state: "success", description: HOSTILE },
            warnings: [{ place: HOSTILE, kind: HOSTILE, message: HOSTILE }],
          },
        ],
        findings: [
          {
            repository: "peppy",
            number: 12,
            path: `src/"><script>alert(1)</script>.rs`,
            title: HOSTILE,
            body: HOSTILE,
            excerpt: { start_line: 1, lines: [HOSTILE, "</code></pre><script>x</script>"] },
            suggestion: { lines: [HOSTILE] },
          },
        ],
      }),
    );
    const [finding] = (await readContext(harness)).findings;
    await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${finding?.id}/mark`, [["reason", HOSTILE]]);
  });

  it.each([`/sets/${SET_KEY}/`, `/sets/${SET_KEY}/rounds/1/`, "/"])("escape each text on %s", async (path) => {
    const document = await page(path);

    expect(document).not.toContain("<script>alert");
    expect(document).not.toContain("<img");
    expect(document).not.toContain("onerror='");
    expect(document.match(/<script/g)).toEqual(["<script"]);
    expect(document).toContain('<script src="/static/review.js" defer></script>');
  });

  it("show the text of the finding, its path, its excerpt, its suggestion and the reason of its mark as text", async () => {
    const document = await page(`/sets/${SET_KEY}/`);

    expect(document.split(HOSTILE_ESCAPED).length - 1).toBeGreaterThanOrEqual(8);
    expect(document).toContain("src/&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;.rs");
    expect(document).toContain("&lt;/code&gt;&lt;/pre&gt;&lt;script&gt;x&lt;/script&gt;");
    expect(document).toContain(`Reason: ${HOSTILE_ESCAPED}`);
  });

  it("escape the error of a review that did not complete", async () => {
    await harness.postFailed({ ...failedReport({ run: 101, pulls: [{ repository: "peppy", number: 12 }] }), error: HOSTILE });

    const document = await page(`/sets/${SET_KEY}/`);

    expect(document).toContain(`<pre>${HOSTILE_ESCAPED}</pre>`);
    expect(document).toContain("The newest review did not complete. The findings on this page are those of the newest round.");
  });

  it("have no inline script, no inline style and no event attribute", async () => {
    for (const path of [`/sets/${SET_KEY}/`, `/sets/${SET_KEY}/rounds/1/`, "/"]) {
      const document = await page(path);
      expect(document).not.toMatch(/<style/i);
      expect(document).not.toMatch(/\sstyle="/i);
      expect(document).not.toMatch(/<[^>]+\son[a-z]+="/i);
      expect(document).not.toMatch(/<script>(?!alert)/i);
      expect(document).not.toContain("javascript:");
    }
  });
});

describe("the security headers", () => {
  it("are on each answer of the service", async () => {
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }], findings: [{ repository: "peppy", number: 12 }] }));
    const [finding] = (await readContext(harness)).findings;
    const answers = await Promise.all([
      harness.browse(WRITER, "/"),
      harness.browse(WRITER, `/sets/${SET_KEY}/`),
      harness.browse(WRITER, `/sets/${SET_KEY}/rounds/1/`),
      harness.browse(WRITER, `/sets/${SET_KEY}/rounds/9/`),
      harness.browse(WRITER, "/sets/set-000000000000/"),
      harness.browse(WRITER, "/no-such-page"),
      harness.browse(WRITER, "/static/review.css"),
      harness.browse(WRITER, "/static/review.js"),
      harness.fetch("/"),
      harness.fetch("/auth/login"),
      harness.fetch("/auth/callback?code=x&state=y"),
      harness.fetch("/healthz"),
      harness.api("GET", `/api/sets/${SET_KEY}/context`, READ_TOKEN),
      harness.api("GET", `/api/sets/${SET_KEY}/context`, null),
      harness.submit(WRITER, `/sets/${SET_KEY}/findings/${finding?.id}/mark`, [["reason", ""]]),
      harness.submit(WRITER, `/sets/${SET_KEY}/findings/${finding?.id}/mark`, [["reason", "Intended."]]),
      harness.browse(WRITER, "/auth/logout", { method: "POST", headers: { Origin: "https://review.peppy.bot" } }),
    ]);

    expect(answers.map((answer) => answer.status)).toEqual([200, 200, 200, 404, 404, 404, 200, 200, 302, 302, 400, 200, 200, 401, 400, 303, 200]);
    for (const answer of answers) {
      expect(answer.headers.get("Content-Security-Policy")).toBe(CONTENT_SECURITY_POLICY);
      expect(answer.headers.get("X-Content-Type-Options")).toBe("nosniff");
      expect(answer.headers.get("X-Frame-Options")).toBe("DENY");
      expect(answer.headers.get("Referrer-Policy")).toBe("same-origin");
    }
    expect(CONTENT_SECURITY_POLICY).toMatch(/^default-src 'self'(;|$)/);
    expect(CONTENT_SECURITY_POLICY).not.toContain("unsafe");
  });

  it("stop a cache from keeping a page of a review", async () => {
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));

    const set = await harness.browse(WRITER, `/sets/${SET_KEY}/`);
    const context = await harness.api("GET", `/api/sets/${SET_KEY}/context`, READ_TOKEN);

    expect(set.headers.get("Cache-Control")).toBe("no-store");
    expect(context.headers.get("Cache-Control")).toBe("no-store");
  });
});

describe("the static files", () => {
  it("are the stylesheet and the script of the Select all box and of the progress of an apply", async () => {
    const stylesheet = await harness.browse(WRITER, "/static/review.css");
    const script = await harness.browse(WRITER, "/static/review.js");

    expect(stylesheet.headers.get("Content-Type")).toBe("text/css; charset=utf-8");
    expect(await stylesheet.text()).toContain("SPDX-License-Identifier: Apache-2.0");
    expect(script.headers.get("Content-Type")).toBe("text/javascript; charset=utf-8");
    const scriptText = await script.text();
    expect(scriptText).toContain("data-select-all");
    expect(scriptText).toContain("data-progress");
  });

  it("give the badge of each severity the color of the badges in the summary comment on GitHub", async () => {
    const stylesheet = await (await harness.browse(WRITER, "/static/review.css")).text();

    expect(stylesheet).toContain(".shield-label { background-color: #555; }");
    expect(stylesheet).toContain(".shield-critical > .shield-message { background-color: #8b0000; }");
    expect(stylesheet).toContain(".shield-high > .shield-message { background-color: #e05d44; }");
    expect(stylesheet).toContain(".shield-medium > .shield-message { background-color: #fe7d37; }");
    expect(stylesheet).toContain(".shield-low > .shield-message { background-color: #97ca00; }");
  });
});

describe("the set page", () => {
  it("shows the pull requests, the counts, the warnings, the rounds and the findings of the newest round", async () => {
    await harness.postRound(
      setRound({
        run: 100,
        pulls: [
          { repository: "peppy", number: 12, head: sha("a"), warnings: [{ place: "src/a.rs:10", kind: "behavior change", message: "The default changed." }] },
          { repository: "nodes-hub", number: 7, head: sha("b"), reviewed: false },
        ],
        findings: [
          { repository: "peppy", number: 12, title: "With a suggestion", excerpt: { start_line: 1, lines: ["one", "two", "three"] }, suggestion: { lines: ["TWO"] } },
          { repository: "peppy", number: 12, title: "Whole file", start_line: 0, end_line: 0, severity: "low", category: "documentation" },
        ],
      }),
    );
    await harness.postRound(
      setRound({ run: 101, kept_from_round: 1, pulls: [{ repository: "peppy", number: 12, head: sha("a") }, { repository: "nodes-hub", number: 7, head: sha("b"), reviewed: false }] }),
    );

    const document = await page(`/sets/${SET_KEY}/`);

    expect(document).toContain("<h2>feat/gripper-force</h2>");
    expect(document).toContain('<a href="https://github.com/Peppy-bot/peppy/pull/12">peppy#12</a>');
    expect(document).toContain(`<a href="https://github.com/Peppy-bot/peppy/commit/${sha("a")}"><code>aaaaaaa</code></a>`);
    expect(document).toContain('<a href="https://github.com/Peppy-bot/peppy-superproject/actions/runs/101">GitHub Actions</a>');
    expect(document).toContain(`<a href="/sets/${SET_KEY}/rounds/2/">Round 2</a>, 2026-06-01 12:00 UTC, kept round 1`);
    expect(document).toContain(`<a href="/sets/${SET_KEY}/rounds/1/">Round 1</a>`);
    expect(document).toContain("<tr><td>Open</td><td>0</td><td>1</td><td>0</td><td>1</td><td>2</td></tr>");
    expect(document.match(/The review read no changed file of this pull request\./g)).toHaveLength(1);
    expect(document).toContain('<div class="notice">The review read no changed file of this pull request.</div>');
    expect(document).toContain("<h4>With a suggestion</h4>");
    expect(document).toContain('<span class="comment-lines">L2-L3</span>');
    expect(document).toContain('<span class="comment-lines">whole file</span>');
    expect(document).toContain(
      '<span class="shield shield-high"><span class="shield-label">bug</span><span class="shield-message">high</span></span>',
    );
    expect(document).toContain(
      '<span class="shield shield-low"><span class="shield-label">documentation</span><span class="shield-message">low</span></span>',
    );
    expect(document).toContain('<span class="code-line is-marked"><span class="line-no">2</span><span class="line-text">two</span></span>');
    expect(document).toContain('<span class="code-line"><span class="line-no">1</span><span class="line-text">one</span></span>');
    expect(document).toContain("Suggestion in place of the lines 2 to 3");
    expect(document).toContain("Apply selected suggestions");
    expect(document).toContain("<input type=\"checkbox\" data-select-all>");
    expect(document).toContain(
      `action="/sets/${SET_KEY}/pulls/peppy/12/apply-suggestions" id="apply-peppy-12" data-progress="progress-apply-peppy-12"`,
    );
    expect(document).toContain(
      '<div class="apply-progress" id="progress-apply-peppy-12" role="status" aria-live="polite" hidden></div>',
    );
    expect(document.match(/form="apply-peppy-12"/g)).toHaveLength(1);
    expect(document).not.toContain("The default changed.");
  });

  it("shows the warnings of the newest round", async () => {
    await harness.postRound(
      setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a"), warnings: [{ place: "src/a.rs:10", kind: "behavior change", message: "The default changed." }] }] }),
    );

    const document = await page(`/sets/${SET_KEY}/`);

    expect(document).toContain("peppy#12 <code>src/a.rs:10</code>");
    expect(document).toContain("The default changed.");
  });

  it("shows the controls of each finding by its state, and its history", async () => {
    await harness.postRound(
      setRound({
        run: 100,
        pulls: [{ repository: "peppy", number: 12, head: sha("a") }],
        findings: [
          { repository: "peppy", number: 12, title: "Stays open" },
          { repository: "peppy", number: 12, title: "Marked" },
          { repository: "peppy", number: 12, title: "Addressed" },
        ],
      }),
    );
    const ids = Object.fromEntries((await readContext(harness)).findings.map((finding) => [finding.title, finding.id]));
    await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${ids.Marked}/mark`, [["reason", "Intended."]]);
    await harness.postRound(
      setRound({ run: 101, pulls: [{ repository: "peppy", number: 12, head: sha("c") }], verdicts: [{ id: ids.Addressed ?? "", verdict: "addressed" }] }),
    );

    const document = await page(`/sets/${SET_KEY}/`);

    expect(document).toContain(`action="/sets/${SET_KEY}/findings/${ids["Stays open"]}/mark"`);
    expect(document).toContain(`action="/sets/${SET_KEY}/findings/${ids.Marked}/reopen"`);
    expect(document).not.toContain(`/findings/${ids.Marked}/mark`);
    expect(document).not.toContain(`/findings/${ids.Addressed}/`);
    expect(document).toContain('Marked "Will not fix" by writer at 2026-06-01 12:00 UTC. Reason: Intended.');
    expect(document).toContain("Round 2 judged this finding addressed.");
    expect(document).toContain("<li>Round 1 reported the finding.</li>");
    expect(document).toContain('writer marked the finding "Will not fix". Reason: Intended.');
    expect(document).toContain('<details class="comment-file-group"><summary class="comment-file-header">Addressed');
  });

  it("shows the findings of a pull request that left the set in their own block, with no box", async () => {
    await harness.postRound(
      setRound({
        run: 100,
        pulls: [{ repository: "peppy", number: 12, head: sha("a") }, { repository: "nodes-hub", number: 7, head: sha("b") }],
        findings: [{ repository: "nodes-hub", number: 7, title: "Left behind", suggestion: { lines: ["x"] } }],
      }),
    );
    await harness.postRound(setRound({ run: 101, pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));

    const document = await page(`/sets/${SET_KEY}/`);

    expect(document).toContain("nodes-hub#7</a> (not in the set)");
    expect(document).toContain("Out of the set");
    expect(document).toContain("The pull request of this finding is not in the set.");
    expect(document).not.toContain('name="finding"');
  });

  it("tells why the suggestions of a pull request cannot be applied", async () => {
    harness.github.pull("peppy", 12).headRepository = "someone/peppy";
    await harness.postRound(
      pullRound({
        pulls: [{ repository: "peppy", number: 12, head: sha("a") }],
        findings: [
          { repository: "peppy", number: 12, title: "A", suggestion: { lines: ["x"] } },
          { repository: "peppy", number: 12, title: "W", path: ".github/workflows/tests.yml", suggestion: { lines: ["x"] } },
        ],
      }),
    );

    const document = await page("/sets/pull-peppy-12/");

    expect(document).toContain("The suggestions of this pull request cannot be applied. The branch of the pull request is in a fork.");
    expect(document).toContain("The suggestion cannot be applied. The file is a workflow file, which the App cannot change.");
    expect(document).not.toContain('name="finding"');
    expect(document).not.toContain("Apply selected suggestions");
    expect(document).toContain("<h2>peppy#12</h2>");
  });

  it("shows the approval of the App on each pull request", async () => {
    harness.github.addPull({ repository: "infraops", number: 3, head: sha("c") });
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));
    await harness.postRound(pullRound({ pulls: [{ repository: "infraops", number: 3, head: sha("c") }] }));

    expect(await page(`/sets/${SET_KEY}/`)).toContain('<span class="comment-badge state-approved">approved</span> by the App at <code>aaaaaaa</code>');
    expect(await page("/sets/pull-infraops-3/")).toContain('<span class="comment-badge state-approved">approved</span> by the App at <code>ccccccc</code>');
  });

  it("shows a set whose first review did not complete", async () => {
    await harness.postFailed(failedReport({ run: 7, pulls: [{ repository: "peppy", number: 12 }] }));

    const document = await page(`/sets/${SET_KEY}/`);

    expect(document).toContain("<span><strong>Round</strong>none</span>");
    expect(document).toContain("The newest review did not complete. The findings on this page are those of the newest round.");
    expect(document).toContain("<pre>The Claude login is at its usage limit.</pre>");
    expect(document).toContain('<a href="https://github.com/Peppy-bot/peppy-superproject/actions/runs/7">GitHub Actions</a>');
    expect(document).toContain("The set has no round.");
    expect(document).toContain('<a href="https://github.com/Peppy-bot/peppy/pull/12">peppy#12</a></td>');
    expect(document).not.toContain("(not in the set)");
  });

  it("answers 404 for a set that the service does not hold, and sends a path with no end slash to the page", async () => {
    const unknown = await harness.browse(WRITER, "/sets/set-000000000000/");
    const badKey = await harness.browse(WRITER, "/sets/..%2F..%2Fetc/");
    const noSlash = await harness.browse(WRITER, `/sets/${SET_KEY}?x=1`);

    expect([unknown.status, badKey.status, noSlash.status]).toEqual([404, 404, 308]);
    expect(noSlash.headers.get("Location")).toBe(`/sets/${SET_KEY}/?x=1`);
  });
});

describe("the round page", () => {
  it("shows what the round read and what it did to the findings, each with its state of this time", async () => {
    await harness.postRound(
      setRound({
        run: 100,
        pulls: [{ repository: "peppy", number: 12, head: sha("a") }],
        findings: [
          { repository: "peppy", number: 12, title: "Old and open" },
          { repository: "peppy", number: 12, title: "Old and addressed" },
        ],
      }),
    );
    const ids = Object.fromEntries((await readContext(harness)).findings.map((finding) => [finding.title, finding.id]));
    harness.clock.now = new Date("2026-06-02T08:30:00.000Z");
    await harness.postRound(
      setRound({
        run: 101,
        attempt: 2,
        pulls: [{ repository: "peppy", number: 12, head: sha("c"), warnings: [{ place: "x", kind: "note", message: "A warning of round 2." }] }],
        verdicts: [{ id: ids["Old and addressed"] ?? "", verdict: "addressed" }],
        findings: [{ repository: "peppy", number: 12, title: "New in round 2" }],
      }),
    );
    const newId = (await readContext(harness)).findings.find((finding) => finding.title === "New in round 2")?.id;
    await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${newId}/mark`, [["reason", "Intended."]]);

    const second = await page(`/sets/${SET_KEY}/rounds/2/`);
    const first = await page(`/sets/${SET_KEY}/rounds/1/`);

    expect(second).toContain("<h2>feat/gripper-force, round 2</h2>");
    expect(second).toContain(`<code>ccccccc</code>`);
    expect(second).toContain("2026-06-02 08:30 UTC");
    expect(second).toContain('<a href="https://github.com/Peppy-bot/peppy-superproject/actions/runs/101">GitHub Actions, attempt 2</a>');
    expect(second).toContain("A warning of round 2.");
    expect(second).toContain("Findings of earlier rounds that stayed open in this round: 1.");
    expect(second).toContain("Findings that this round reported first <span class=\"findings-count\">(1)</span>");
    expect(second).toContain("<h4>New in round 2</h4>");
    expect(second).toContain('<span class="comment-badge state-will_not_fix">will not fix</span>');
    expect(second).toContain("Findings that this round judged addressed <span class=\"findings-count\">(1)</span>");
    expect(second).toContain("<h4>Old and addressed</h4>");
    expect(second).not.toContain("<h4>Old and open</h4>");
    expect(second).not.toContain("<form method=\"post\" action=\"/sets/");
    expect(first).toContain("<code>aaaaaaa</code>");
    expect(first).toContain("Findings of earlier rounds that stayed open in this round: 0.");
    expect(first).toContain("Findings that this round reported first <span class=\"findings-count\">(2)</span>");
    expect(first).toContain('<span class="comment-badge state-addressed">addressed</span>');
    expect(first).toContain("This round judged no finding addressed.");
    expect(first).not.toContain("A warning of round 2.");
  });

  it("tells that a round kept an earlier round", async () => {
    await harness.postRound(setRound({ run: 100, pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));
    await harness.postRound(setRound({ run: 101, kept_from_round: 1, pulls: [{ repository: "peppy", number: 12, head: sha("d") }] }));

    const document = await page(`/sets/${SET_KEY}/rounds/2/`);

    expect(document).toContain("This round kept round 1:");
    expect(await page(`/sets/${SET_KEY}/rounds/1/`)).not.toContain("This round kept");
  });

  it("counts the findings of a round from the rounds of each finding", async () => {
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }], findings: [{ repository: "peppy", number: 12 }] }));
    const [finding] = await readFindings(env.DB, SET_KEY);
    if (finding === undefined) {
      throw new Error("no finding");
    }
    const findings = [
      { ...finding, id: "a", first_round: 1, addressed_in_round: null },
      { ...finding, id: "b", first_round: 1, addressed_in_round: 2 },
      { ...finding, id: "c", first_round: 2, addressed_in_round: 3 },
      { ...finding, id: "d", first_round: 3, addressed_in_round: null },
    ];

    expect(findingsOfRound(findings, 2)).toMatchObject({ reported: [{ id: "c" }], addressed: [{ id: "b" }], stayedOpen: 1 });
    expect(findingsOfRound(findings, 3)).toMatchObject({ reported: [{ id: "d" }], addressed: [{ id: "c" }], stayedOpen: 1 });
  });

  it("answers 404 for a round that the set does not have", async () => {
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }] }));

    const answers = await Promise.all(
      [`/sets/${SET_KEY}/rounds/2/`, `/sets/${SET_KEY}/rounds/0/`, `/sets/${SET_KEY}/rounds/x/`, "/sets/set-000000000000/rounds/1/"].map((path) =>
        harness.browse(WRITER, path),
      ),
    );

    expect(answers.map((answer) => answer.status)).toEqual([404, 404, 404, 404]);
  });
});

describe("the dashboard", () => {
  async function titles(query = ""): Promise<string[]> {
    const document = await page(`/${query}`);
    return [...document.matchAll(/<td><a href="\/sets\/[^"]+\/">([^<]+)<\/a><\/td>/g)].map((match) => match[1] ?? "");
  }

  beforeEach(async () => {
    harness.github.addPull({ repository: "infraops", number: 3, head: sha("c") });
    harness.github.addPull({ repository: "mcp-hub", number: 5, head: sha("d"), state: "closed", merged: true });
    harness.github.addPull({ repository: "platform", number: 9, head: sha("e") });
    harness.clock.now = new Date("2026-06-01T10:00:00.000Z");
    await harness.postRound(
      setRound({ run: 1, pulls: [{ repository: "peppy", number: 12, head: sha("a") }, { repository: "nodes-hub", number: 7, head: sha("b") }], findings: [{ repository: "peppy", number: 12, severity: "critical" }, { repository: "nodes-hub", number: 7, severity: "low" }] }),
    );
    harness.clock.now = new Date("2026-06-01T11:00:00.000Z");
    await harness.postRound(pullRound({ run: 2, pulls: [{ repository: "infraops", number: 3, head: sha("c") }] }));
    harness.clock.now = new Date("2026-06-01T12:00:00.000Z");
    await harness.postRound(pullRound({ run: 3, pulls: [{ repository: "mcp-hub", number: 5, head: sha("d") }] }));
    harness.clock.now = new Date("2026-06-01T13:00:00.000Z");
    await harness.postFailed({ ...failedReport({ run: 4, pulls: [{ repository: "platform", number: 9 }] }), key: "pull-platform-9", kind: "pull", branch: null });
  });

  it("lists the sets that have an open pull request, the newest first", async () => {
    expect(await titles()).toEqual(["platform#9", "infraops#3", "feat/gripper-force"]);
  });

  it("shows the round, the open findings by severity, the approval and the update time of each set", async () => {
    const document = await page("/");

    expect(document).toContain(
      '<span class="shield shield-critical"><span class="shield-label">critical</span><span class="shield-message">1</span></span>' +
        '<span class="shield shield-low"><span class="shield-label">low</span><span class="shield-message">1</span></span>',
    );
    expect(document).toContain("0 of 2 approved by the App");
    expect(document).toContain("2026-06-01 10:00 UTC");
    expect(document).toContain('<td>none <span class="comment-badge state-failed">failed</span></td>');
    expect(document).toContain('<a href="https://github.com/Peppy-bot/nodes-hub/pull/7">nodes-hub#7</a> open');
  });

  it("filters by repository", async () => {
    expect(await titles("?repository=nodes-hub")).toEqual(["feat/gripper-force"]);
    expect(await titles("?repository=infraops")).toEqual(["infraops#3"]);
    expect(await titles("?repository=landing-page")).toEqual([]);
    expect(await titles("?repository=not-a-repository")).toEqual(["platform#9", "infraops#3", "feat/gripper-force"]);
  });

  it("filters by state, and a filter shows the sets with no open pull request", async () => {
    expect(await titles("?state=open-findings")).toEqual(["feat/gripper-force"]);
    expect(await titles("?state=no-open-findings")).toEqual(["platform#9", "infraops#3"]);
    expect(await titles("?state=failed")).toEqual(["platform#9"]);
    expect(await titles("?state=inactive")).toEqual(["mcp-hub#5"]);
    expect(await titles("?state=all")).toEqual(["platform#9", "mcp-hub#5", "infraops#3", "feat/gripper-force"]);
    expect(await titles("?state=all&repository=mcp-hub")).toEqual(["mcp-hub#5"]);
    expect(await titles("?state=unknown")).toEqual(["platform#9", "infraops#3", "feat/gripper-force"]);
  });

  it("keeps the selected filters in the form, and tells when no set agrees", async () => {
    const document = await page("/?state=inactive&repository=landing-page");

    expect(document).toContain('<option value="landing-page" selected>landing-page</option>');
    expect(document).toContain('<option value="inactive" selected>Sets with no open pull request</option>');
    expect(document).toContain("No set agrees with these filters.");
  });

  it("drops a set from the default list when its pull request leaves the set", async () => {
    await harness.postRound(setRound({ run: 5, pulls: [{ repository: "nodes-hub", number: 7, head: sha("b") }] }));
    harness.github.pull("nodes-hub", 7).state = "closed";
    await harness.postRound(setRound({ run: 6, pulls: [{ repository: "nodes-hub", number: 7, head: sha("b") }] }));

    expect(await titles()).toEqual(["platform#9", "infraops#3"]);
    expect(await titles("?state=inactive")).toEqual(["feat/gripper-force", "mcp-hub#5"]);
  });

  it("shows 50 sets on a page, with a link to the older sets", async () => {
    for (let number = 100; number < 151; number += 1) {
      harness.github.addPull({ repository: "landing-page", number, head: sha("f") });
      await harness.postRound(pullRound({ run: number, pulls: [{ repository: "landing-page", number, head: sha("f") }] }));
    }

    const first = await page("/?repository=landing-page");
    const second = await page("/?repository=landing-page&page=2");

    expect(first.match(/<td><a href="\/sets\//g)).toHaveLength(50);
    expect(first).toContain('<a href="/?state=active&amp;page=2&amp;repository=landing-page">Older sets</a>');
    expect(first).not.toContain("Newer sets");
    expect(second.match(/<td><a href="\/sets\//g)).toHaveLength(1);
    expect(second).toContain('<a href="/?state=active&amp;page=1&amp;repository=landing-page">Newer sets</a>');
    expect(second).not.toContain("Older sets");
  });
});

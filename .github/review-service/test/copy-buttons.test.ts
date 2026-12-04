// The copy buttons of the pages. A button names a CSS selector, and the
// script of the pages copies the text of each element that the selector
// names (test/page-script.test.mjs tests the script). These tests select the
// elements with HTMLRewriter, which takes the same selectors, so they show
// what each button of a page copies.

import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import { FINDING_STATES } from "../src/constants";
import { findingListMarkdown, findingMarkdown } from "../src/markdown";
import { COPY_SEPARATOR } from "../src/pages/script";
import { readFindings, type Finding } from "../src/store";
import { SET_KEY, WRITER, createHarness, readContext, resetStore, setRound, sha, type Harness } from "./harness";

let harness: Harness;

beforeEach(async () => {
  await resetStore();
  harness = createHarness();
  harness.github.addPull({ repository: "peppy", number: 12, head: sha("a") });
  harness.github.addPull({ repository: "nodes-hub", number: 7, head: sha("b") });
  harness.github.setPermission("peppy", WRITER.login, "write");
});

const ENTITIES: Readonly<Record<string, string>> = { "&lt;": "<", "&gt;": ">", "&quot;": '"', "&#39;": "'", "&amp;": "&" };

// The text of HTML that `escapeHtml` wrote, as a browser reads it.
function decodeEntities(text: string): string {
  return text.replace(/&(?:lt|gt|quot|#39|amp);/g, (entity) => ENTITIES[entity] ?? entity);
}

interface CopyButton {
  label: string;
  selector: string;
}

async function copyButtons(document: string): Promise<CopyButton[]> {
  const buttons: CopyButton[] = [];
  await new HTMLRewriter()
    .on("button[data-copy-selector]", {
      element(element) {
        buttons.push({ label: "", selector: decodeEntities(element.getAttribute("data-copy-selector") ?? "") });
      },
      text(chunk) {
        const button = buttons.at(-1);
        if (button !== undefined) {
          button.label += chunk.text;
        }
      },
    })
    .transform(new Response(document))
    .text();
  return buttons;
}

// What a click on the button copies: the text of each element that its
// selector names, in the order of the page, as the script joins them.
async function copiedText(document: string, selector: string): Promise<string> {
  const texts: string[] = [];
  await new HTMLRewriter()
    .on(selector, {
      element(element) {
        texts.push("");
        element.onEndTag(() => undefined);
      },
      text(chunk) {
        texts[texts.length - 1] += chunk.text;
      },
    })
    .transform(new Response(document))
    .text();
  return texts.map(decodeEntities).join(COPY_SEPARATOR);
}

async function buttonLabelled(document: string, label: string): Promise<CopyButton | undefined> {
  return (await copyButtons(document)).find((button) => button.label === label);
}

async function page(path: string): Promise<string> {
  const response = await harness.browse(WRITER, path);
  expect(response.status, path).toBe(200);
  return response.text();
}

// A round with two findings on peppy#12 and one on nodes-hub#7, then a
// "Will not fix" mark on the second finding of peppy#12.
async function postRoundAndMark(): Promise<Finding[]> {
  await harness.postRound(
    setRound({
      pulls: [
        { repository: "peppy", number: 12, head: sha("a") },
        { repository: "nodes-hub", number: 7, head: sha("b") },
      ],
      findings: [
        {
          repository: "peppy",
          number: 12,
          title: "Fence",
          body: "A ``` fence & <tags> in the \"text\".",
          excerpt: { start_line: 1, lines: ["let a = `b`;", "```"] },
          suggestion: { lines: ["let a = 'c';"] },
        },
        { repository: "peppy", number: 12, severity: "low", title: "To mark" },
        { repository: "nodes-hub", number: 7, severity: "medium", title: "Hub" },
      ],
    }),
  );
  const toMark = (await readContext(harness)).findings.find((finding) => finding.title === "To mark");
  const mark = await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${toMark?.id}/mark`, [["reason", "Intended."]]);
  expect(mark.status).toBe(303);
  return readFindings(env.DB, SET_KEY);
}

describe("the copy button of a finding", () => {
  it("copies the Markdown of that finding alone, with the text of the review as it is", async () => {
    const findings = await postRoundAndMark();
    const document = await page(`/sets/${SET_KEY}/`);
    const buttons = (await copyButtons(document)).filter((button) => button.label === "Copy");

    expect(buttons).toHaveLength(findings.length);
    for (const finding of findings) {
      const button = buttons.find((candidate) => candidate.selector.includes(finding.id));
      expect(button, finding.id).toBeDefined();
      expect(await copiedText(document, button?.selector ?? "")).toBe(findingMarkdown(finding));
    }
    const fence = findings.find((finding) => finding.title === "Fence");
    expect(fence === undefined ? "" : findingMarkdown(fence)).toContain("A ``` fence & <tags> in the \"text\".\n\nCode at the head");
  });

  it("is on each card of the round page too", async () => {
    const findings = await postRoundAndMark();
    const document = await page(`/sets/${SET_KEY}/rounds/1/`);
    const [finding] = findings;
    const button = (await copyButtons(document)).find((candidate) => candidate.label === "Copy" && candidate.selector.includes(finding?.id ?? "-"));

    expect(await copiedText(document, button?.selector ?? "")).toBe(finding === undefined ? "-" : findingMarkdown(finding));
  });
});

describe("the copy buttons of a list of findings", () => {
  it("copy each open finding of the set, in the order of the page", async () => {
    const findings = await postRoundAndMark();
    const document = await page(`/sets/${SET_KEY}/`);
    const button = await buttonLabelled(document, "Copy all open findings");
    const open = findings.filter((finding) => finding.state === "open");

    expect(open.map((finding) => finding.title)).toEqual(["Hub", "Fence"]);
    expect(await copiedText(document, button?.selector ?? "")).toBe(findingListMarkdown(open));
  });

  it("copy each finding of a pull request, or its open findings", async () => {
    const findings = await postRoundAndMark();
    const document = await page(`/sets/${SET_KEY}/`);
    const ofPeppy = findings.filter((finding) => finding.repository === "peppy");
    const byState = FINDING_STATES.flatMap((state) => ofPeppy.filter((finding) => finding.state === state));
    const buttons = await copyButtons(document);
    const pullButtons = (label: string): CopyButton[] => buttons.filter((button) => button.label === label);

    expect(pullButtons("Copy all findings").map((button) => button.selector)).toEqual([
      "#pull-nodes-hub-7 .comment-card > template.finding-markdown",
      "#pull-peppy-12 .comment-card > template.finding-markdown",
    ]);
    expect(await copiedText(document, pullButtons("Copy all findings")[1]?.selector ?? "")).toBe(findingListMarkdown(byState));
    expect(await copiedText(document, pullButtons("Copy open findings")[1]?.selector ?? "")).toBe(
      findingListMarkdown(byState.filter((finding) => finding.state === "open")),
    );
  });

  it("are absent when there is nothing to copy", async () => {
    await harness.postRound(setRound({ pulls: [{ repository: "peppy", number: 12, head: sha("a") }], findings: [{ repository: "peppy", number: 12 }] }));
    const [finding] = (await readContext(harness)).findings;
    await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${finding?.id}/mark`, [["reason", "Intended."]]);

    const labels = (await copyButtons(await page(`/sets/${SET_KEY}/`))).map((button) => button.label);

    expect(labels).toEqual(["Copy all findings", "Copy"]);
  });

  it("copy the findings of each list of the round page", async () => {
    const findings = await postRoundAndMark();
    const document = await page(`/sets/${SET_KEY}/rounds/1/`);
    const button = await buttonLabelled(document, "Copy these findings");

    expect(button?.selector).toBe("#reported-findings .comment-card > template.finding-markdown");
    expect(await copiedText(document, button?.selector ?? "")).toBe(findingListMarkdown(findings));
    expect((await copyButtons(document)).filter((candidate) => candidate.label === "Copy these findings")).toHaveLength(1);
  });
});

describe("the pages with copy buttons", () => {
  it("have no inline script, no inline style and no event attribute", async () => {
    await postRoundAndMark();
    const created = await (await harness.submit(WRITER, "/tokens", [["name", "laptop"]])).text();

    for (const document of [await page(`/sets/${SET_KEY}/`), await page(`/sets/${SET_KEY}/rounds/1/`), await page("/tokens"), created]) {
      expect(document).not.toMatch(/<style/i);
      expect(document).not.toMatch(/\sstyle="/i);
      expect(document).not.toMatch(/<[^>]+\son[a-z]+="/i);
      expect(document.match(/<script/g)).toEqual(["<script"]);
      expect(document).toContain('<script src="/static/review.js" defer></script>');
    }
  });
});

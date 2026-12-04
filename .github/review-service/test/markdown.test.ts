import { describe, expect, it } from "vitest";
import type { SetKey } from "../src/keys";
import { codeBlock, findingListMarkdown, findingMarkdown, inlineCode, setMarkdown } from "../src/markdown";
import type { Finding, PullRow, Round, SetRow, SetView } from "../src/store";
import { sha } from "./harness";

const KEY = "set-feat-gripper-force-0123456789ab" as SetKey;

function finding(overrides: Partial<Finding> = {}): Finding {
  return {
    id: "f_aaaaaaaaaaaaaaaaaaaa",
    set_key: KEY,
    repository: "peppy",
    pr_number: 12,
    first_round: 1,
    last_round: 1,
    path: "src/a.rs",
    start_line: 2,
    end_line: 3,
    original_commit: sha("a"),
    severity: "high",
    category: "bug",
    title: "Short title",
    body: "Text of the finding.",
    suggestion: null,
    excerpt: null,
    state: "open",
    addressed_in_round: null,
    marked_by: null,
    marked_at: null,
    mark_reason: null,
    ...overrides,
  };
}

function pull(overrides: Partial<PullRow> = {}): PullRow {
  return {
    set_key: KEY,
    repository: "peppy",
    number: 12,
    in_set: true,
    in_failed_report: false,
    head_sha: sha("a"),
    base_branch: "dev",
    draft: false,
    reviewed: true,
    status_state: "success",
    status_description: "The review of this head is complete.",
    github_state: "open",
    head_branch: "feat/gripper-force",
    head_is_fork: false,
    state_checked_at: null,
    summary_comment_id: null,
    approved_sha: null,
    approved_review_id: null,
    ...overrides,
  };
}

function setRow(overrides: Partial<SetRow> = {}): SetRow {
  return {
    key: KEY,
    kind: "set",
    branch: "feat/gripper-force",
    latest_round_number: 2,
    status: "completed",
    last_error: null,
    last_run_url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/7",
    failed_run_id: null,
    failed_run_attempt: null,
    report_revision: 2,
    created_at: "2026-06-01T12:00:00.000Z",
    updated_at: "2026-06-01T13:00:00.000Z",
    last_report_at: "2026-06-01T13:00:00.000Z",
    last_round_at: "2026-06-01T13:00:00.000Z",
    ...overrides,
  };
}

function round(overrides: Partial<Round> = {}): Round {
  return {
    set_key: KEY,
    round_number: 2,
    run: { id: 7, attempt: 1, url: "https://github.com/Peppy-bot/peppy-superproject/actions/runs/7" },
    kept_from_round: null,
    heads: [],
    warnings: [],
    model: "claude-opus-5-5",
    created_at: "2026-06-01T13:00:00.000Z",
    ...overrides,
  };
}

describe("the inline code", () => {
  it("puts a text with no backtick between single backticks", () => {
    expect(inlineCode("src/a.rs")).toBe("`src/a.rs`");
  });

  it("uses a fence longer than each run of backticks of the text", () => {
    expect(inlineCode("a`b``c")).toBe("```a`b``c```");
  });

  it("adds one space at each end of a text that starts or ends with a backtick or a space", () => {
    expect(inlineCode("`a")).toBe("`` `a ``");
    expect(inlineCode("a ")).toBe("` a  `");
  });
});

describe("the code block", () => {
  it("has a fence of three backticks for code with no backtick", () => {
    expect(codeBlock(["let a = 1;", "  let b = 2;"])).toBe("```\nlet a = 1;\n  let b = 2;\n```");
  });

  it("has a fence longer than each run of backticks of the code, so that no line closes it", () => {
    expect(codeBlock(["```rust", "x", "```"])).toBe("````\n```rust\nx\n```\n````");
    expect(codeBlock(["`````"])).toBe("``````\n`````\n``````");
  });
});

describe("the Markdown of a finding", () => {
  it("gives the pull request, the identifier, the state, the severity, the category, the file, the lines and the text", () => {
    expect(findingMarkdown(finding({ body: "Text of the finding.\n\nA second paragraph.\n" }))).toBe(
      [
        "### peppy#12: Short title",
        [
          `- Finding: \`f_aaaaaaaaaaaaaaaaaaaa\` (https://review.peppy.bot/sets/${KEY}/#finding-f_aaaaaaaaaaaaaaaaaaaa)`,
          "- State: open",
          "- Severity: high",
          "- Category: bug",
          "- File: `src/a.rs`, L2-L3",
          `- Commit that the review read: \`${sha("a")}\``,
        ].join("\n"),
        "Text of the finding.\n\nA second paragraph.",
      ].join("\n\n"),
    );
  });

  it("gives the excerpt and the suggestion in code blocks, after the text", () => {
    const markdown = findingMarkdown(
      finding({
        excerpt: { start_line: 1, lines: ["fn a() {", "    b()", "}"] },
        suggestion: { lines: ["    c()", "    d()"] },
      }),
    );

    expect(markdown).toMatch(
      /Text of the finding\.\n\nCode at the head that the review read, from line 1:\n\n```\nfn a\(\) \{\n {4}b\(\)\n\}\n```\n\nSuggestion in place of the lines 2 to 3:\n\n```\n {4}c\(\)\n {4}d\(\)\n```$/,
    );
  });

  it("gives no empty part for a text of white space alone", () => {
    expect(findingMarkdown(finding({ body: " \n " }))).toMatch(/- Commit that the review read: `a{40}`$/);
  });

  it("gives no block for an excerpt with no line", () => {
    expect(findingMarkdown(finding({ excerpt: { start_line: 1, lines: [] } }))).not.toContain("Code at the head");
  });

  it("names a finding of a whole file", () => {
    expect(findingMarkdown(finding({ start_line: 0, end_line: 0 }))).toContain("- File: `src/a.rs`, whole file");
  });

  it("gives the user and the reason of a \"Will not fix\" mark", () => {
    const marked = finding({
      state: "will_not_fix",
      marked_by: "writer",
      marked_at: "2026-06-01T12:30:00.000Z",
      mark_reason: "Intended:\nthe crate needs it.",
    });

    expect(findingMarkdown(marked)).toContain('- State: will not fix\n- Severity: high');
    expect(findingMarkdown(marked)).toContain('- Marked "Will not fix" by writer: Intended: the crate needs it.');
  });

  it("puts a title on one line, so that it stays the heading", () => {
    expect(findingMarkdown(finding({ title: "Two\nlines" }))).toMatch(/^### peppy#12: Two lines\n/);
  });
});

describe("the Markdown of a list of findings", () => {
  it("is the Markdown of each finding, with one empty line between two of them", () => {
    const first = finding();
    const second = finding({ id: "f_bbbbbbbbbbbbbbbbbbbb", repository: "nodes-hub", pr_number: 7 });

    expect(findingListMarkdown([first, second])).toBe(`${findingMarkdown(first)}\n\n${findingMarkdown(second)}`);
  });
});

describe("the Markdown of a set", () => {
  const open = finding();
  const marked = finding({
    id: "f_bbbbbbbbbbbbbbbbbbbb",
    state: "will_not_fix",
    marked_by: "writer",
    marked_at: "2026-06-01T12:30:00.000Z",
    mark_reason: "Intended.",
  });
  const view: SetView = {
    set: setRow(),
    pulls: [
      pull({ approved_sha: null }),
      pull({
        repository: "nodes-hub",
        number: 7,
        head_sha: sha("b"),
        base_branch: "main",
        approved_sha: sha("b"),
        status_state: "failure",
        status_description: "The review skipped each of the 2 file(s) to review.",
      }),
      pull({ repository: "mcp-hub", number: 3, in_set: false, draft: true, github_state: "closed" }),
    ],
    findings: [open, marked],
    newestRound: round({ warnings: [{ repository: "peppy", number: 12, place: "src/a.rs", kind: "parse", message: "One\nwarning." }] }),
  };

  it("gives the set, its newest report, its pull requests, the warnings of its newest round and its open findings", () => {
    expect(setMarkdown(view, "open")).toBe(
      [
        "# OpenCodeReview of feat/gripper-force",
        [
          `- Set: \`${KEY}\` (https://review.peppy.bot/sets/${KEY}/)`,
          `- Newest round: 2 (https://review.peppy.bot/sets/${KEY}/rounds/2/)`,
          "- Newest report: a complete round",
          "- Run of the newest report: https://github.com/Peppy-bot/peppy-superproject/actions/runs/7",
          "- Open findings of the set: 1",
        ].join("\n"),
        "## Pull requests",
        [
          `- peppy#12 (https://github.com/Peppy-bot/peppy/pull/12): head \`${sha("a")}\`, base \`dev\`, status success (The review of this head is complete.), open on GitHub, open findings: 1`,
          `- nodes-hub#7 (https://github.com/Peppy-bot/nodes-hub/pull/7): head \`${sha("b")}\`, base \`main\`, status failure (The review skipped each of the 2 file(s) to review.), open on GitHub, open findings: 0, approved by the App`,
          `- mcp-hub#3 (not in the set) (https://github.com/Peppy-bot/mcp-hub/pull/3): head \`${sha("a")}\`, base \`dev\`, status success (The review of this head is complete.), closed on GitHub, draft, open findings: 0`,
        ].join("\n"),
        "## Warnings of the newest round",
        "- peppy#12, `src/a.rs`, parse: One warning.",
        "## Open findings (1)",
        findingMarkdown(open),
      ].join("\n\n") + "\n",
    );
  });

  it("gives each finding when the selection is all", () => {
    expect(setMarkdown(view, "all")).toContain(`## Findings (2)\n\n${findingListMarkdown([open, marked])}\n`);
  });

  it("tells when no finding is selected", () => {
    const empty = { ...view, findings: [] };

    expect(setMarkdown(empty, "open")).toMatch(/## Open findings \(0\)\n\nNo finding of the set is open\.\n$/);
    expect(setMarkdown(empty, "all")).toMatch(/## Findings \(0\)\n\nThe set has no finding\.\n$/);
  });

  it("gives the error of a review that did not complete, and a set with no round", () => {
    const failed: SetView = {
      set: setRow({ status: "failed", last_error: "The Claude login is\nat its usage limit.", latest_round_number: 0, branch: null, kind: "pull", key: "pull-peppy-12" as SetKey }),
      pulls: [pull({ set_key: "pull-peppy-12" as SetKey, in_set: false, in_failed_report: true, head_sha: null, base_branch: null, status_state: null, status_description: null })],
      findings: [],
      newestRound: null,
    };

    const markdown = setMarkdown(failed, "open");

    expect(markdown).toMatch(/^# OpenCodeReview of peppy#12\n/);
    expect(markdown).toContain("- Newest round: none\n- Newest report: a review that did not complete: The Claude login is at its usage limit.\n");
    expect(markdown).toContain("- peppy#12 (https://github.com/Peppy-bot/peppy/pull/12): no round read it, open on GitHub, open findings: 0\n");
    expect(markdown).not.toContain("## Warnings");
  });
});

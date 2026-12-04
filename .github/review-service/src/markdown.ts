// The Markdown of the findings: of one finding, of a list of findings, and
// of a set. The copy buttons of the pages copy the Markdown of the findings,
// and the read-only API gives the Markdown of a set. The Markdown of a list
// of findings is the Markdown of each finding, with COPY_SEPARATOR between
// two of them, as the copy buttons join them.
//
// The text of a finding comes from the review, so the code of a finding
// goes in a fence that is longer than each run of backticks in it, and the
// one-line values have no line break.

import { findingUrl, pullRequestUrl, roundUrl, setUrl } from "./constants";
import {
  EXCERPT_LABEL,
  FINDING_STATE_LABELS,
  lineSpan,
  pullLabel,
  setTitle,
  suggestionLabel,
} from "./pages/format";
import { COPY_SEPARATOR } from "./pages/script";
import { selectFindings, type Finding, type FindingSelection, type PullRow, type SetView } from "./store";

function longestBacktickRun(text: string): number {
  let longest = 0;
  for (const run of text.match(/`+/g) ?? []) {
    longest = Math.max(longest, run.length);
  }
  return longest;
}

// Inline code that shows the text as it is, with the backticks that it has.
// A text that starts or ends with a backtick or a space gets one space at
// each end, which CommonMark removes.
export function inlineCode(text: string): string {
  const fence = "`".repeat(longestBacktickRun(text) + 1);
  const padding = /^[` ]|[` ]$/.test(text) ? " " : "";
  return `${fence}${padding}${text}${padding}${fence}`;
}

// A fenced code block that shows the lines as they are: its fence is longer
// than each run of backticks in the lines, so no line closes it.
export function codeBlock(lines: readonly string[]): string {
  const fence = "`".repeat(Math.max(3, longestBacktickRun(lines.join("\n")) + 1));
  return [fence, ...lines, fence].join("\n");
}

// The text on one line: each run of white space becomes one space.
function oneLine(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

function markNote(finding: Finding): string[] {
  if (finding.state !== "will_not_fix" || finding.marked_by === null) {
    return [];
  }
  return [`- Marked "Will not fix" by ${finding.marked_by}: ${oneLine(finding.mark_reason ?? "")}`];
}

function excerptBlock(finding: Finding): string[] {
  const { excerpt } = finding;
  if (excerpt === null || excerpt.lines.length === 0) {
    return [];
  }
  return [`${EXCERPT_LABEL}, from line ${excerpt.start_line}:`, codeBlock(excerpt.lines)];
}

function suggestionBlock(finding: Finding): string[] {
  if (finding.suggestion === null) {
    return [];
  }
  return [`${suggestionLabel(finding)}:`, codeBlock(finding.suggestion.lines)];
}

export function findingMarkdown(finding: Finding): string {
  const facts = [
    `- Finding: ${inlineCode(finding.id)} (${findingUrl(finding.set_key, finding.id)})`,
    `- State: ${FINDING_STATE_LABELS[finding.state]}`,
    `- Severity: ${finding.severity}`,
    `- Category: ${finding.category}`,
    `- File: ${inlineCode(finding.path)}, ${lineSpan(finding)}`,
    `- Commit that the review read: ${inlineCode(finding.original_commit)}`,
    ...markNote(finding),
  ];
  const body = finding.body.trim();
  return [
    `### ${pullLabel(finding.repository, finding.pr_number)}: ${oneLine(finding.title)}`,
    facts.join("\n"),
    ...(body === "" ? [] : [body]),
    ...excerptBlock(finding),
    ...suggestionBlock(finding),
  ].join("\n\n");
}

export function findingListMarkdown(findings: readonly Finding[]): string {
  return findings.map(findingMarkdown).join(COPY_SEPARATOR);
}

function openCountOfPull(view: SetView, pull: PullRow): number {
  return view.findings.filter(
    (finding) => finding.state === "open" && finding.repository === pull.repository && finding.pr_number === pull.number,
  ).length;
}

function pullLine(view: SetView, pull: PullRow): string {
  const isOutOfSet = !pull.in_set && view.set.latest_round_number > 0;
  const facts = [
    pull.head_sha === null ? "no round read it" : `head ${inlineCode(pull.head_sha)}`,
    pull.base_branch === null ? null : `base ${inlineCode(pull.base_branch)}`,
    pull.status_state === null ? null : `status ${pull.status_state} (${oneLine(pull.status_description ?? "")})`,
    `${pull.github_state} on GitHub${pull.draft === true ? ", draft" : ""}`,
    `open findings: ${openCountOfPull(view, pull)}`,
    pull.approved_sha !== null && pull.approved_sha === pull.head_sha ? "approved by the App" : null,
  ].filter((fact) => fact !== null);
  const label = `${pullLabel(pull.repository, pull.number)}${isOutOfSet ? " (not in the set)" : ""}`;
  return `- ${label} (${pullRequestUrl(pull.repository, pull.number)}): ${facts.join(", ")}`;
}

function reportFact(view: SetView): string {
  const { set } = view;
  if (set.status === "completed") {
    return "- Newest report: a complete round";
  }
  return `- Newest report: a review that did not complete: ${oneLine(set.last_error ?? "")}`;
}

function warningsSection(view: SetView): string[] {
  const warnings = view.newestRound?.warnings ?? [];
  if (warnings.length === 0) {
    return [];
  }
  const lines = warnings.map((warning) => {
    const subject = [pullLabel(warning.repository, warning.number), warning.place === "" ? null : inlineCode(warning.place), warning.kind]
      .filter((part) => part !== null && part !== "")
      .join(", ");
    return `- ${subject}: ${oneLine(warning.message)}`;
  });
  return ["## Warnings of the newest round", lines.join("\n")];
}

function findingsSection(view: SetView, selection: FindingSelection): string[] {
  const findings = selectFindings(view.findings, selection);
  const heading = `## ${selection === "open" ? "Open findings" : "Findings"} (${findings.length})`;
  if (findings.length === 0) {
    return [heading, selection === "open" ? "No finding of the set is open." : "The set has no finding."];
  }
  return [heading, findingListMarkdown(findings)];
}

// The Markdown of a set: what its newest report gave, its pull requests, the
// warnings of its newest round, and the selected findings.
export function setMarkdown(view: SetView, selection: FindingSelection): string {
  const { set } = view;
  const round = view.newestRound;
  const facts = [
    `- Set: ${inlineCode(set.key)} (${setUrl(set.key)})`,
    round === null ? "- Newest round: none" : `- Newest round: ${round.round_number} (${roundUrl(set.key, round.round_number)})`,
    reportFact(view),
    `- Run of the newest report: ${set.last_run_url}`,
    `- Open findings of the set: ${selectFindings(view.findings, "open").length}`,
  ];
  const sections = [
    `# OpenCodeReview of ${oneLine(setTitle(set, view.pulls))}`,
    facts.join("\n"),
    "## Pull requests",
    view.pulls.map((pull) => pullLine(view, pull)).join("\n"),
    ...warningsSection(view),
    ...findingsSection(view, selection),
  ];
  return `${sections.join("\n\n")}\n`;
}

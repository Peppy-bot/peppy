// Small texts that more than one page shows.

import { SEVERITIES, commitUrl, pullRequestUrl, type Category, type FindingState, type Severity } from "../constants";
import type { PullRow, SetRow, SeverityCounts } from "../store";
import { html, type Html, type HtmlValue } from "./html";

export const FINDING_STATE_LABELS: Readonly<Record<FindingState, string>> = {
  open: "open",
  will_not_fix: "will not fix",
  addressed: "addressed",
  out_of_set: "out of the set",
};

export function shortSha(sha: string): string {
  return sha.slice(0, 7);
}

// A stored time, which is ISO 8601 in UTC, as `2026-12-02 03:00 UTC`.
export function formatTime(time: string): string {
  return `${time.slice(0, 10)} ${time.slice(11, 16)} UTC`;
}

export function pullLabel(repository: string, number: number): string {
  return `${repository}#${number}`;
}

// The labels of the two blocks of code of a finding, on its card and in its
// Markdown.
export const EXCERPT_LABEL = "Code at the head that the review read";

export function suggestionLabel(finding: { start_line: number; end_line: number }): string {
  return `Suggestion in place of the lines ${finding.start_line} to ${finding.end_line}`;
}

// A button that copies the text of each element that the CSS selector
// names, in the order of the page (see src/pages/script.ts).
export function copyButton(label: string, selector: string): Html {
  return html`<button type="button" class="mark-btn copy-btn" data-copy-selector="${selector}">${label}</button>`;
}

// The name of a set for a person: its branch, or its pull request when the
// pull request is alone.
export function setTitle(set: SetRow, pulls: readonly PullRow[]): string {
  if (set.branch !== null) {
    return set.branch;
  }
  const [pull] = pulls;
  return pull === undefined ? set.key : pullLabel(pull.repository, pull.number);
}

// The lines of a finding: `whole file`, `L12` or `L12-L20`.
export function lineSpan(finding: { start_line: number; end_line: number }): string {
  if (finding.start_line === 0) {
    return "whole file";
  }
  return finding.start_line === finding.end_line
    ? `L${finding.start_line}`
    : `L${finding.start_line}-L${finding.end_line}`;
}

// The name of a pull request, as a link to the pull request on GitHub.
export function pullLink(repository: string, number: number): Html {
  return html`<a href="${pullRequestUrl(repository, number)}">${pullLabel(repository, number)}</a>`;
}

// The short name of a commit, as a link to the commit on GitHub.
export function commitLink(repository: string, sha: string): Html {
  return html`<a href="${commitUrl(repository, sha)}"><code>${shortSha(sha)}</code></a>`;
}

// One labelled value of the header card of a page.
export function metaItem(label: string, value: HtmlValue): Html {
  return html`<span><strong>${label}</strong>${value}</span>`;
}

export function tableHead(columns: readonly string[]): Html {
  return html`<thead><tr>${columns.map((column) => html`<th scope="col">${column}</th>`)}</tr></thead>`;
}

// A block with a title and a count that the user can open and close.
export function collapsible(block: { title: string; count: number; isOpen: boolean; content: HtmlValue }): Html {
  const count = html`<span class="file-count-badge">${block.count}</span>`;
  const summary = html`<summary class="comment-file-header">${block.title} ${count}</summary>`;
  const body = html`<div class="comment-file-body">${block.content}</div>`;
  return block.isOpen
    ? html`<details class="comment-file-group" open>${summary}${body}</details>`
    : html`<details class="comment-file-group">${summary}${body}</details>`;
}

export function badge(label: string, style: string): Html {
  return html`<span class="comment-badge ${style}">${label}</span>`;
}

// A badge in the look of a flat badge of shields.io: a label on gray, then
// a message in the color of a severity.
function shield(label: string, message: string, severity: Severity): Html {
  return html`<span class="shield shield-${severity}"><span class="shield-label">${label}</span><span class="shield-message">${message}</span></span>`;
}

// The badge of OpenCodeReview for a finding: its category, then its
// severity, as the summary comment on GitHub shows it.
export function findingBadge(finding: { category: Category; severity: Severity }): Html {
  return shield(finding.category, finding.severity, finding.severity);
}

// One badge for each severity that has open findings: the severity, then
// the count.
export function severityBadges(counts: SeverityCounts): Html {
  const badges = SEVERITIES.filter((severity) => counts[severity] > 0).map((severity) =>
    shield(severity, String(counts[severity]), severity),
  );
  return badges.length === 0 ? html`0` : html`${badges}`;
}

// Small texts that more than one page shows.

import { SEVERITIES, commitUrl, pullRequestUrl } from "../constants";
import type { SeverityCounts } from "../store";
import { html, type Html, type HtmlValue } from "./html";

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

export function severityBadges(counts: SeverityCounts): Html {
  const badges = SEVERITIES.filter((severity) => counts[severity] > 0).map((severity) =>
    badge(`${counts[severity]} ${severity}`, `severity-${severity}`),
  );
  return badges.length === 0 ? html`0` : html`${badges}`;
}

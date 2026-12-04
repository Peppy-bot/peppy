// The card of one finding, on the set page and on the round page.

import { findingAnchor, type FindingState } from "../constants";
import type { SetKey } from "../keys";
import { findingMarkdown } from "../markdown";
import type { Finding, FindingEvent } from "../store";
import { REFUSAL_TEXTS, findingRefusalReason, type RefusalReason } from "../suggestions";
import {
  EXCERPT_LABEL,
  FINDING_STATE_LABELS,
  badge,
  commitLink,
  copyButton,
  findingBadge,
  formatTime,
  lineSpan,
  suggestionLabel,
} from "./format";
import { html, type Html, type HtmlValue } from "./html";

// What the set page needs to show the controls of a finding. The round page
// shows a finding with no control.
export interface FindingControls {
  key: SetKey;
  // The identifier of the form that applies the suggestions of the pull
  // request of the finding.
  applyFormId: string;
  // The reason that stops each suggestion of the pull request, or null.
  pullRefusal: RefusalReason | null;
  // The commit of each finding whose suggestion is applied.
  applied: ReadonlyMap<string, string>;
}

// The reason that stops the suggestion of the finding, or null when its card
// has a box that selects the suggestion.
export function suggestionRefusal(finding: Finding, controls: FindingControls): RefusalReason | null {
  return findingRefusalReason(finding, controls.applied) ?? controls.pullRefusal;
}

// One line of code with the text of its gutter. The line and its parts are
// in one line of HTML, because white space shows in a `pre` element.
function codeLine(gutter: number | string, line: string, style: string): Html {
  return html`<span class="${style}"><span class="line-no">${gutter}</span><span class="line-text">${line}</span></span>`;
}

function codePanel(style: string, label: string, lines: readonly Html[]): Html {
  return html`<div class="code-panel ${style}">
<div class="code-panel-label">${label}</div>
<pre><code>${lines}</code></pre>
</div>`;
}

function renderExcerpt(finding: Finding): HtmlValue {
  const excerpt = finding.excerpt;
  if (excerpt === null || excerpt.lines.length === 0) {
    return null;
  }
  const lines = excerpt.lines.map((line, index) => {
    const number = excerpt.start_line + index;
    const isMarked = number >= finding.start_line && number <= finding.end_line;
    return codeLine(number, line, isMarked ? "code-line is-marked" : "code-line");
  });
  return codePanel("code-existing", EXCERPT_LABEL, lines);
}

function renderSuggestion(finding: Finding): HtmlValue {
  if (finding.suggestion === null) {
    return null;
  }
  const lines = finding.suggestion.lines.map((line) => codeLine("+", line, "code-line"));
  return codePanel("code-suggestion", suggestionLabel(finding), lines);
}

function renderCode(finding: Finding): HtmlValue {
  const excerpt = renderExcerpt(finding);
  const suggestion = renderSuggestion(finding);
  if (excerpt === null && suggestion === null) {
    return null;
  }
  return html`<div class="comment-code-diff">${excerpt}${suggestion}</div>`;
}

function renderStateNote(finding: Finding): HtmlValue {
  const note = (text: HtmlValue): Html => html`<p class="finding-note">${text}</p>`;
  if (finding.state === "will_not_fix" && finding.marked_at !== null) {
    const mark = html`Marked "Will not fix" by ${finding.marked_by} at ${formatTime(finding.marked_at)}.`;
    return note(html`${mark} Reason: ${finding.mark_reason}`);
  }
  if (finding.state === "addressed") {
    return note(html`Round ${finding.addressed_in_round} judged this finding addressed.`);
  }
  if (finding.state === "out_of_set") {
    return note("The pull request of this finding is not in the set.");
  }
  return null;
}

function describeEvent(finding: Finding, event: FindingEvent): HtmlValue {
  switch (event.event_type) {
    case "addressed":
      return html`Round ${event.round_number} judged the finding addressed.`;
    case "will_not_fix":
      return html`${event.actor} marked the finding "Will not fix". Reason: ${event.reason}`;
    case "reopened":
      return event.reason === null
        ? html`${event.actor} reopened the finding.`
        : html`${event.actor} reopened the finding. Reason: ${event.reason}`;
    case "out_of_set":
      return html`Round ${event.round_number} did not hold the pull request of the finding.`;
    case "rejoined":
      return html`Round ${event.round_number} held the pull request of the finding again.`;
    case "suggestion_applied":
      return event.commit_sha === null
        ? html`${event.actor} applied the suggestion.`
        : html`${event.actor} applied the suggestion in ${commitLink(finding.repository, event.commit_sha)}.`;
  }
}

function renderHistory(finding: Finding, events: readonly FindingEvent[]): Html {
  const entries = events.map(
    (event) => html`<li>${formatTime(event.created_at)}: ${describeEvent(finding, event)}</li>`,
  );
  return html`<details class="finding-history">
<summary>History</summary>
<ul><li>Round ${finding.first_round} reported the finding.</li>${entries}</ul>
</details>`;
}

function renderSuggestionControl(finding: Finding, controls: FindingControls): HtmlValue {
  const appliedCommit = controls.applied.get(finding.id);
  if (appliedCommit !== undefined) {
    const commit = commitLink(finding.repository, appliedCommit);
    return html`<span>Suggestion applied in ${commit}. The next round judges the finding.</span>`;
  }
  const reason = suggestionRefusal(finding, controls);
  if (reason === "no_suggestion" || reason === "not_open") {
    return null;
  }
  if (reason !== null) {
    return html`<span>The suggestion cannot be applied. ${REFUSAL_TEXTS[reason]}</span>`;
  }
  const box = html`<input type="checkbox" name="finding" value="${finding.id}" form="${controls.applyFormId}">`;
  return html`<label>${box} Apply this suggestion</label>`;
}

// The form of one action on a finding: the reason, and the button that
// sends it.
function renderReasonForm(
  finding: Finding,
  form: { action: string; label: string; button: string; isRequired: boolean },
): Html {
  const reasonId = `reason-${finding.id}`;
  const input = form.isRequired
    ? html`<input type="text" id="${reasonId}" name="reason" required maxlength="2000">`
    : html`<input type="text" id="${reasonId}" name="reason" maxlength="2000">`;
  return html`<form method="post" action="${form.action}">
<label for="${reasonId}">${form.label}</label>
${input}
<button type="submit" class="mark-btn">${form.button}</button>
</form>`;
}

function renderControls(finding: Finding, controls: FindingControls): HtmlValue {
  const actionPath = `/sets/${controls.key}/findings/${finding.id}`;
  if (finding.state === "open") {
    const form = { action: `${actionPath}/mark`, label: "Reason", button: "Will not fix", isRequired: true };
    return html`<div class="comment-actions">
${renderReasonForm(finding, form)}
${renderSuggestionControl(finding, controls)}
</div>`;
  }
  if (finding.state === "will_not_fix") {
    const form = { action: `${actionPath}/reopen`, label: "Reason (optional)", button: "Reopen", isRequired: false };
    return html`<div class="comment-actions">
${renderReasonForm(finding, form)}
</div>`;
  }
  return null;
}

// The element that holds the Markdown of a finding in its card. A copy
// button copies the content of such elements (src/pages/script.ts).
const MARKDOWN_TEMPLATE = "template.finding-markdown";

// The CSS selector of the Markdown of one finding.
export function findingMarkdownSelector(findingId: string): string {
  return `#${findingAnchor(findingId)} > ${MARKDOWN_TEMPLATE}`;
}

// The CSS selector of the Markdown of the finding cards in the element of the
// identifier: of each card, or of the cards of one state.
export function cardsMarkdownSelector(containerId: string, state: FindingState | null): string {
  const card = state === null ? ".comment-card" : `.comment-card[data-state="${state}"]`;
  return `#${containerId} ${card} > ${MARKDOWN_TEMPLATE}`;
}

export function renderFindingCard(
  finding: Finding,
  events: readonly FindingEvent[],
  controls: FindingControls | null,
): Html {
  return html`<article class="comment-card" id="${findingAnchor(finding.id)}" data-state="${finding.state}">
<template class="finding-markdown">${findingMarkdown(finding)}</template>
<div class="comment-meta">
${findingBadge(finding)}
${badge(FINDING_STATE_LABELS[finding.state], `state-${finding.state}`)}
<span class="file-path">${finding.path}</span>
<span class="comment-lines">${lineSpan(finding)}</span>
${copyButton("Copy", findingMarkdownSelector(finding.id))}
</div>
<h4>${finding.title}</h4>
<div class="comment-content">${finding.body}</div>
${renderCode(finding)}
${renderStateNote(finding)}
${renderHistory(finding, events)}
${controls === null ? null : renderControls(finding, controls)}
</article>`;
}

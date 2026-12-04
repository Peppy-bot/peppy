// The page of a set: its newest round, its pull requests, and its findings
// with their controls.

import { FINDING_STATES, SEVERITIES, pullAnchor, type FindingState } from "../constants";
import type { Finding, FindingEvent, PullRow, Round, RoundListEntry, RoundWarning, SetRow } from "../store";
import { REFUSAL_TEXTS, appliedCommits, pullRefusalReason } from "../suggestions";
import { UNREVIEWED_NOTE } from "../summary";
import { cardsMarkdownSelector, renderFindingCard, suggestionRefusal, type FindingControls } from "./finding";
import {
  badge,
  collapsible,
  commitLink,
  copyButton,
  formatTime,
  metaItem,
  pullLabel,
  pullLink,
  setTitle,
  severityBadges,
  shortSha,
  tableHead,
} from "./format";
import { html, type Html, type HtmlValue } from "./html";
import type { Page } from "./layout";


export interface SetPageData {
  set: SetRow;
  pulls: readonly PullRow[];
  findings: readonly Finding[];
  events: readonly FindingEvent[];
  rounds: readonly RoundListEntry[];
  newestRound: Round | null;
  login: string;
}

const STATE_HEADINGS: Readonly<Record<FindingState, string>> = {
  open: "Open",
  will_not_fix: "Will not fix",
  addressed: "Addressed",
  out_of_set: "Out of the set",
};

function countBySeverity(findings: readonly Finding[]): Record<(typeof SEVERITIES)[number], number> {
  const counts = { critical: 0, high: 0, medium: 0, low: 0 };
  for (const finding of findings) {
    counts[finding.severity] += 1;
  }
  return counts;
}

// The note of a pull request that an earlier round read and that the newest
// round does not hold.
function leftSetNote(set: SetRow, pull: PullRow): HtmlValue {
  return pull.in_set || set.latest_round_number === 0 ? null : " (not in the set)";
}

function findingsOfPull(findings: readonly Finding[], pull: PullRow): Finding[] {
  return findings.filter((finding) => finding.repository === pull.repository && finding.pr_number === pull.number);
}

function renderHeader(data: SetPageData): Html {
  const { set, newestRound } = data;
  const round =
    newestRound === null
      ? [metaItem("Round", "none")]
      : [
          metaItem("Round", html`<a href="/sets/${set.key}/rounds/${newestRound.round_number}/">${newestRound.round_number}</a>`),
          metaItem("Model", newestRound.model),
          metaItem("Reviewed", formatTime(newestRound.created_at)),
        ];
  return html`<div class="session-header">
<h2>${setTitle(set, data.pulls)}</h2>
<div class="meta">
${round}
${metaItem("Newest report", badge(set.status, `state-${set.status}`))}
${metaItem("Run", html`<a href="${set.last_run_url}">GitHub Actions</a>`)}
${metaItem("Updated", formatTime(set.updated_at))}
</div>
</div>`;
}

function renderFailure(set: SetRow): HtmlValue {
  if (set.status === "completed") {
    return null;
  }
  return html`<div class="notice notice-error">
The newest review did not complete. The findings on this page are those of the newest round.
<pre>${set.last_error}</pre>
</div>`;
}

function renderApproval(pull: PullRow): HtmlValue {
  if (pull.approved_sha !== null && pull.approved_sha === pull.head_sha) {
    return html`${badge("approved", "state-approved")} by the App at <code>${shortSha(pull.approved_sha)}</code>`;
  }
  return "Not approved by the App.";
}

function renderPullRow(data: SetPageData, pull: PullRow): Html {
  const open = countBySeverity(findingsOfPull(data.findings, pull).filter((finding) => finding.state === "open"));
  const head = pull.head_sha === null ? "no round" : commitLink(pull.repository, pull.head_sha);
  const status =
    pull.status_state === null
      ? "no round"
      : html`${badge(pull.status_state, `state-${pull.status_state}`)} ${pull.status_description}`;
  return html`<tr>
<td>${pullLink(pull.repository, pull.number)}${leftSetNote(data.set, pull)}</td>
<td>${head}</td>
<td>${pull.base_branch}</td>
<td>${status}</td>
<td>${pull.github_state}${pull.draft === true ? ", draft" : null}</td>
<td>${renderApproval(pull)}</td>
<td>${severityBadges(open)}</td>
</tr>`;
}

function renderPulls(data: SetPageData): Html {
  return html`<h3>Pull requests</h3>
<div class="table-scroll"><table class="table">
${tableHead(["Pull request", "Head", "Base", "Status", "GitHub", "Approval", "Open findings"])}
<tbody>${data.pulls.map((pull) => renderPullRow(data, pull))}</tbody>
</table></div>`;
}

function renderCounts(findings: readonly Finding[]): Html {
  const rows = FINDING_STATES.map((state) => {
    const ofState = findings.filter((finding) => finding.state === state);
    const counts = countBySeverity(ofState);
    const cells = SEVERITIES.map((severity) => html`<td>${counts[severity]}</td>`);
    return html`<tr><td>${STATE_HEADINGS[state]}</td>${cells}<td>${ofState.length}</td></tr>`;
  });
  return html`<h3>Findings by state and severity</h3>
<div class="table-scroll"><table class="table">
${tableHead(["State", ...SEVERITIES, "Total"])}
<tbody>${rows}</tbody>
</table></div>`;
}

export function renderWarnings(warnings: readonly RoundWarning[]): HtmlValue {
  if (warnings.length === 0) {
    return null;
  }
  const entries = warnings.map((warning) => {
    const pull = pullLabel(warning.repository, warning.number);
    return html`<li>${pull} <code>${warning.place}</code> ${badge(warning.kind, "")} ${warning.message}</li>`;
  });
  return collapsible({
    title: "Warnings of the round",
    count: warnings.length,
    isOpen: true,
    content: html`<ul class="plain-list">${entries}</ul>`,
  });
}

function renderRounds(data: SetPageData): HtmlValue {
  if (data.rounds.length === 0) {
    return html`<p>The set has no round.</p>`;
  }
  const entries = data.rounds.map((round) => {
    const link = html`<a href="/sets/${data.set.key}/rounds/${round.round_number}/">Round ${round.round_number}</a>`;
    const keptNote = round.kept_from_round === null ? null : `, kept round ${round.kept_from_round}`;
    return html`<li>${link}, ${formatTime(round.created_at)}${keptNote}</li>`;
  });
  return html`<h3>Rounds</h3><ul class="plain-list">${entries}</ul>`;
}

function renderCards(
  findings: readonly Finding[],
  events: readonly FindingEvent[],
  controls: FindingControls,
): Html[] {
  return findings.map((finding) =>
    renderFindingCard(
      finding,
      events.filter((event) => event.finding_id === finding.id),
      controls,
    ),
  );
}

// The findings of one state in a block that the user can close. The block
// of the addressed findings starts closed.
function renderStateGroup(
  state: FindingState,
  findings: readonly Finding[],
  events: readonly FindingEvent[],
  controls: FindingControls,
): HtmlValue {
  const ofState = findings.filter((finding) => finding.state === state);
  if (ofState.length === 0) {
    return null;
  }
  return collapsible({
    title: STATE_HEADINGS[state],
    count: ofState.length,
    isOpen: state !== "addressed",
    content: renderCards(ofState, events, controls),
  });
}

function renderApplyToolbar(
  data: SetPageData,
  pull: PullRow,
  findings: readonly Finding[],
  controls: FindingControls,
): HtmlValue {
  const openSuggestions = findings.filter((finding) => finding.state === "open" && finding.suggestion !== null);
  if (openSuggestions.length === 0) {
    return null;
  }
  if (controls.pullRefusal !== null) {
    const reason = REFUSAL_TEXTS[controls.pullRefusal];
    return html`<div class="notice notice-warning">The suggestions of this pull request cannot be applied. ${reason}</div>`;
  }
  if (!openSuggestions.some((finding) => suggestionRefusal(finding, controls) === null)) {
    return null;
  }
  const action = `/sets/${data.set.key}/pulls/${pull.repository}/${pull.number}/apply-suggestions`;
  // The script of the page shows the steps and the result of the apply in
  // the panel (src/pages/script.ts).
  const panelId = `progress-${controls.applyFormId}`;
  return html`<form class="section-toolbar" method="post" action="${action}" id="${controls.applyFormId}" data-progress="${panelId}">
<label><input type="checkbox" data-select-all> Select all</label>
<button type="submit" class="mark-btn is-primary">Apply selected suggestions</button>
</form>
<div class="apply-progress" id="${panelId}" role="status" aria-live="polite" hidden></div>`;
}

// The element that holds the sections of the pull requests.
const FINDINGS_ID = "findings";

// The buttons that copy the Markdown of the findings of a pull request: of
// each one, and of the open ones.
function renderPullCopyToolbar(sectionId: string, findingCount: number, openCount: number): HtmlValue {
  if (findingCount === 0) {
    return null;
  }
  const copyOpen = openCount === 0 ? null : copyButton("Copy open findings", cardsMarkdownSelector(sectionId, "open"));
  return html`<div class="copy-toolbar">
${copyButton("Copy all findings", cardsMarkdownSelector(sectionId, null))}
${copyOpen}
</div>`;
}

// The button that copies the Markdown of each open finding of the set.
function renderSetCopyToolbar(findings: readonly Finding[]): HtmlValue {
  if (!findings.some((finding) => finding.state === "open")) {
    return null;
  }
  return html`<div class="copy-toolbar">
${copyButton("Copy all open findings", cardsMarkdownSelector(FINDINGS_ID, "open"))}
</div>`;
}

function renderPullSection(data: SetPageData, pull: PullRow): HtmlValue {
  const findings = findingsOfPull(data.findings, pull);
  if (findings.length === 0 && !pull.in_set) {
    return null;
  }
  const controls: FindingControls = {
    key: data.set.key,
    applyFormId: `apply-${pull.repository}-${pull.number}`,
    pullRefusal: pullRefusalReason(pull.repository, {
      state: pull.github_state,
      head_is_fork: pull.head_is_fork,
      head_branch: pull.head_branch,
    }),
    applied: appliedCommits(data.events),
  };
  const openCount = findings.filter((finding) => finding.state === "open").length;
  const counts = html`<span class="findings-count">(${openCount} open of ${findings.length} findings)</span>`;
  const sectionId = pullAnchor(pull.repository, pull.number);
  return html`<section class="comments-section" id="${sectionId}">
<h3>${pullLink(pull.repository, pull.number)}${leftSetNote(data.set, pull)} ${counts}</h3>
${renderPullCopyToolbar(sectionId, findings.length, openCount)}
${pull.reviewed === false ? html`<div class="notice">${UNREVIEWED_NOTE}</div>` : null}
${renderApplyToolbar(data, pull, findings, controls)}
${findings.length === 0 ? html`<p class="empty">The review has no finding for this pull request.</p>` : null}
${FINDING_STATES.map((state) => renderStateGroup(state, findings, data.events, controls))}
</section>`;
}

export function renderSetPage(data: SetPageData): Page {
  const title = setTitle(data.set, data.pulls);
  return {
    title,
    crumbs: [{ label: title, path: null }],
    login: data.login,
    content: html`${renderHeader(data)}
${renderFailure(data.set)}
${renderPulls(data)}
${renderCounts(data.findings)}
${data.newestRound === null ? null : renderWarnings(data.newestRound.warnings)}
${renderRounds(data)}
${renderSetCopyToolbar(data.findings)}
<div id="${FINDINGS_ID}">
${data.pulls.map((pull) => renderPullSection(data, pull))}
</div>`,
  };
}

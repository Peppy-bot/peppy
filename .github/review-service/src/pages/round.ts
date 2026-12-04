// The page of one round of a set: what the round read, and what it did to
// the findings.

import type { Finding, FindingEvent, PullRow, Round, RoundHead, SetRow } from "../store";
import { UNREVIEWED_NOTE } from "../summary";
import { cardsMarkdownSelector, renderFindingCard } from "./finding";
import { badge, commitLink, copyButton, formatTime, metaItem, pullLink, setTitle, tableHead } from "./format";
import { html, type Html, type HtmlValue } from "./html";
import type { Page } from "./layout";
import { renderWarnings } from "./set";

export interface RoundPageData {
  set: SetRow;
  pulls: readonly PullRow[];
  round: Round;
  findings: readonly Finding[];
  events: readonly FindingEvent[];
  login: string;
}

// The findings of a set, as one round changed them.
export interface RoundFindings {
  // The findings that the round reported first.
  reported: Finding[];
  // The findings that the round judged addressed.
  addressed: Finding[];
  // The number of the findings of earlier rounds that the round did not
  // judge addressed.
  stayedOpen: number;
}

export function findingsOfRound(findings: readonly Finding[], roundNumber: number): RoundFindings {
  const isOlder = (finding: Finding): boolean => finding.first_round < roundNumber;
  const isAddressedByThen = (finding: Finding): boolean =>
    finding.addressed_in_round !== null && finding.addressed_in_round <= roundNumber;
  return {
    reported: findings.filter((finding) => finding.first_round === roundNumber),
    addressed: findings.filter((finding) => finding.addressed_in_round === roundNumber),
    stayedOpen: findings.filter((finding) => isOlder(finding) && !isAddressedByThen(finding)).length,
  };
}

function renderHeadRow(head: RoundHead): Html {
  return html`<tr>
<td>${pullLink(head.repository, head.number)}</td>
<td>${commitLink(head.repository, head.head)}</td>
<td>${head.base_branch}${head.draft ? ", draft" : null}</td>
<td>${badge(head.status.state, `state-${head.status.state}`)} ${head.status.description}</td>
<td>${head.reviewed ? "The review read the changed files." : UNREVIEWED_NOTE}</td>
</tr>`;
}

function renderFindingList(list: {
  id: string;
  heading: string;
  findings: readonly Finding[];
  events: readonly FindingEvent[];
  emptyText: string;
}): Html {
  const { id, heading, findings, events, emptyText } = list;
  if (findings.length === 0) {
    return html`<section class="comments-section" id="${id}">
<h3>${heading} <span class="findings-count">(0)</span></h3>
<p class="empty">${emptyText}</p>
</section>`;
  }
  const cards = findings.map((finding) =>
    renderFindingCard(
      finding,
      events.filter((event) => event.finding_id === finding.id),
      null,
    ),
  );
  return html`<section class="comments-section" id="${id}">
<h3>${heading} <span class="findings-count">(${findings.length})</span></h3>
<div class="copy-toolbar">${copyButton("Copy these findings", cardsMarkdownSelector(id, null))}</div>
${cards}
</section>`;
}

function renderKeptNote(round: Round): HtmlValue {
  if (round.kept_from_round === null) {
    return null;
  }
  return html`<div class="notice">
This round kept round ${round.kept_from_round}: each head differs from the head of that round by a clean merge of its
base branch alone. No review ran.
</div>`;
}

export function renderRoundPage(data: RoundPageData): Page {
  const { set, round } = data;
  const title = setTitle(set, data.pulls);
  const ofRound = findingsOfRound(data.findings, round.round_number);
  const reported = renderFindingList({
    id: "reported-findings",
    heading: "Findings that this round reported first",
    findings: ofRound.reported,
    events: data.events,
    emptyText: "This round reported no new finding.",
  });
  const addressed = renderFindingList({
    id: "addressed-findings",
    heading: "Findings that this round judged addressed",
    findings: ofRound.addressed,
    events: data.events,
    emptyText: "This round judged no finding addressed.",
  });
  return {
    title: `${title}, round ${round.round_number}`,
    crumbs: [
      { label: title, path: `/sets/${set.key}/` },
      { label: `Round ${round.round_number}`, path: null },
    ],
    login: data.login,
    content: html`<div class="session-header">
<h2>${title}, round ${round.round_number}</h2>
<div class="meta">
${metaItem("Reviewed", formatTime(round.created_at))}
${metaItem("Model", round.model)}
${metaItem("Run", html`<a href="${round.run.url}">GitHub Actions, attempt ${round.run.attempt}</a>`)}
${metaItem("Set", html`<a href="/sets/${set.key}/">newest round</a>`)}
</div>
</div>
${renderKeptNote(round)}
<h3>Heads that the round read</h3>
<div class="table-scroll"><table class="table">
${tableHead(["Pull request", "Head", "Base", "Status", "Review"])}
<tbody>${round.heads.map(renderHeadRow)}</tbody>
</table></div>
${renderWarnings(round.warnings)}
<p>Findings of earlier rounds that stayed open in this round: ${ofRound.stayedOpen}.</p>
${reported}
${addressed}`,
  };
}

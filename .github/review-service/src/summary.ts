// The summary comment that the App keeps on each pull request. It holds the
// link to the full review on the page of the set, under the subject line,
// the count of the open findings of the pull request and of the set, a badge
// for each open finding of the pull request (MAX_BADGES at most) and a state
// marker for the merge-set bot. A badge shows the category and the severity
// of its finding alone. The comment never holds the text of a finding, a file
// path, a code excerpt, a suggestion or the identifier of a finding.

import { CATEGORIES, SEVERITIES, SEVERITY_COLORS, TEAM_SLUGS, pullOfSetUrl, setUrl } from "./constants";
import type { SetKey } from "./keys";
import type { KindCount } from "./store";

export const SUMMARY_MARKER = "<!-- ocr-summary -->";

// The note on a pull request of which the newest round read no changed file:
// OCR does not review the kinds of files that it changes, such as lockfiles
// and Markdown. Such a pull request has nothing to review, and the App
// approves it as a pull request with no finding.
export const UNREVIEWED_NOTE = "The review read no changed file of this pull request.";

// The state of the status that the newest round gave the pull request, or
// `failed` when the newest report of the set is a review that did not
// complete.
export type SummaryStatus = "success" | "failure" | "failed";

// The most badges that the comment shows. GitHub refuses a comment of more
// than 65 536 characters, and 100 badges are less than 25 000 characters.
export const MAX_BADGES = 100;

export interface SummaryInput {
  key: SetKey;
  repository: string;
  number: number;
  kind: "set" | "pull";
  branch: string | null;
  // The number of the newest round. 0 while the set has no round.
  round: number;
  // The head that the newest round read for this pull request, or the live
  // head while no round read the pull request.
  head: string;
  status: SummaryStatus;
  // False when the review read no changed file of this pull request.
  reviewed: boolean;
  openOfPull: readonly KindCount[];
  openOfSet: number;
}

// A Markdown code span that holds any text. The span starts and ends with
// one backtick more than the longest run of backticks of the text.
export function codeSpan(text: string): string {
  const longestRun = Math.max(0, ...Array.from(text.matchAll(/`+/g), (run) => run[0].length));
  const fence = "`".repeat(longestRun + 1);
  const padding = text.startsWith("`") || text.endsWith("`") ? " " : "";
  return `${fence}${padding}${text}${padding}${fence}`;
}

// The link to the page of the set, which holds the full review of each pull
// request of the set. The text of the link is its address.
function reviewLinkLine(key: SetKey): string {
  const teams = TEAM_SLUGS.map(codeSpan).join(" and ");
  return `**Full review:** [${setUrl(key)}](${setUrl(key)}). Only members of the teams ${teams} can open it.`;
}

function subjectLine(input: SummaryInput): string {
  const subject = input.kind === "set" && input.branch !== null ? `Set ${codeSpan(input.branch)}` : "Pull request alone";
  const round = input.round === 0 ? "no round" : `round ${input.round}`;
  return `${subject}, ${round}, head ${codeSpan(input.head.slice(0, 7))}.`;
}

// The badge of OpenCodeReview for a finding of this kind: a shields.io
// badge with the category and the severity, in the color of the severity.
// The values of CATEGORIES and SEVERITIES are lower-case letters alone, so
// they need no escape in the text of the image or in the address.
export function badgeImage(kind: Omit<KindCount, "count">): string {
  const { category, severity } = kind;
  return `![${category} · ${severity}](https://img.shields.io/badge/${category}-${severity}-${SEVERITY_COLORS[severity].shields})`;
}

function countOf(kinds: readonly KindCount[]): number {
  return kinds.reduce((sum, kind) => sum + kind.count, 0);
}

// The most severe first, then in the order of CATEGORIES.
function compareKinds(first: KindCount, second: KindCount): number {
  return (
    SEVERITIES.indexOf(first.severity) - SEVERITIES.indexOf(second.severity) ||
    CATEGORIES.indexOf(first.category) - CATEGORIES.indexOf(second.category)
  );
}

// One badge for each open finding of the pull request, at most MAX_BADGES.
// Each badge is a link to the pull request on the page of its set.
function badgeParagraphs(input: SummaryInput): string[] {
  const total = countOf(input.openOfPull);
  const link = pullOfSetUrl(input.key, input.repository, input.number);
  const badges = [...input.openOfPull]
    .sort(compareKinds)
    .flatMap((kind) => Array.from({ length: kind.count }, () => `[${badgeImage(kind)}](${link})`))
    .slice(0, MAX_BADGES);
  const hidden = total - badges.length;
  return [
    `Open findings of this pull request: ${total}.`,
    ...(badges.length === 0 ? [] : [badges.join(" ")]),
    ...(hidden === 0 ? [] : [`The review shows the other ${hidden} open findings of this pull request.`]),
  ];
}

export function stateMarker(input: SummaryInput): string {
  const state = {
    key: input.key,
    round: input.round,
    head: input.head,
    open_pr: countOf(input.openOfPull),
    open_set: input.openOfSet,
    status: input.status,
    url: setUrl(input.key),
  };
  return `<!-- ocr-state:v1 ${JSON.stringify(state)} -->`;
}

export function renderSummaryComment(input: SummaryInput): string {
  const openOfPull = countOf(input.openOfPull);
  const paragraphs = [
    `${SUMMARY_MARKER}\n### OpenCodeReview`,
    subjectLine(input),
    reviewLinkLine(input.key),
    input.status === "failed" ? "The newest review did not complete. Open the full review to see the cause." : null,
    ...(input.round === 0 ? [] : badgeParagraphs(input)),
    input.round === 0 ? null : `Open findings in the other pull requests of the set: ${input.openOfSet - openOfPull}.`,
    input.reviewed ? null : UNREVIEWED_NOTE,
    stateMarker(input),
  ];
  return paragraphs.filter((paragraph) => paragraph !== null).join("\n\n");
}

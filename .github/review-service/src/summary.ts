// The summary comment that the App keeps on each pull request. It holds the
// link to the review, the counts of the open findings and a state marker for
// the merge-set bot. It never holds the text of a finding, a file path, a
// code excerpt or a suggestion.

import { SEVERITIES, TEAM_SLUGS, setUrl } from "./constants";
import type { SetKey } from "./keys";
import { totalOf, type SeverityCounts } from "./store";

export const SUMMARY_MARKER = "<!-- ocr-summary -->";

// The state of the status that the newest round gave the pull request, or
// the result of the newest report when the review did not complete.
export type SummaryStatus = "success" | "failure" | "failed" | "cancelled";

export interface SummaryInput {
  key: SetKey;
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
  openOfPull: SeverityCounts;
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

function subjectLine(input: SummaryInput): string {
  const subject = input.kind === "set" && input.branch !== null ? `Set ${codeSpan(input.branch)}` : "Pull request alone";
  const round = input.round === 0 ? "no round" : `round ${input.round}`;
  return `${subject}, ${round}, head ${codeSpan(input.head.slice(0, 7))}.`;
}

function countsTable(counts: SeverityCounts): string {
  return [
    "| Severity | Open findings of this pull request |",
    "| --- | --- |",
    ...SEVERITIES.map((severity) => `| ${severity} | ${counts[severity]} |`),
  ].join("\n");
}

export function stateMarker(input: SummaryInput): string {
  const state = {
    key: input.key,
    round: input.round,
    head: input.head,
    open_pr: totalOf(input.openOfPull),
    open_set: input.openOfSet,
    status: input.status,
    url: setUrl(input.key),
  };
  return `<!-- ocr-state:v1 ${JSON.stringify(state)} -->`;
}

export function renderSummaryComment(input: SummaryInput): string {
  const openOfPull = totalOf(input.openOfPull);
  const teams = TEAM_SLUGS.map(codeSpan).join(" and ");
  const didComplete = input.status === "success" || input.status === "failure";
  const paragraphs = [
    `${SUMMARY_MARKER}\n### OpenCodeReview`,
    subjectLine(input),
    didComplete ? null : "The newest review did not complete. Open the review to see the cause.",
    input.round === 0 ? null : countsTable(input.openOfPull),
    input.round === 0 ? null : `Open findings in the other pull requests of the set: ${input.openOfSet - openOfPull}.`,
    input.reviewed ? null : "The App does not approve this pull request. A person approves it.",
    `[Open the review](${setUrl(input.key)}). Only members of the teams ${teams} can open it.`,
    stateMarker(input),
  ];
  return paragraphs.filter((paragraph) => paragraph !== null).join("\n\n");
}

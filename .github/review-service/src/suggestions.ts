// The apply of suggestions: one commit on the branch of a pull request, as
// the App, with the suggestions that a user selected. The decisions are
// functions of their inputs. The calls to GitHub are in `applySuggestions`.

import { decodeUtf8, utf8 } from "./codec";
import { integrationBranchOf, setUrl, type RepositoryName } from "./constants";
import type { Context } from "./env";
import { installationClient, type GitHubClient, type LivePull, type TreeEntry } from "./github";
import type { SetKey } from "./keys";
import {
  readEvents,
  readFindings,
  recordSuggestionsApplied,
  type Finding,
  type FindingEvent,
  type GitHubPullState,
} from "./store";

export type RefusalReason =
  | "unknown_finding"
  | "not_open"
  | "no_suggestion"
  | "already_applied"
  | "pull_closed"
  | "fork"
  | "integration_branch"
  | "workflow_file"
  | "overlap"
  | "file_missing"
  | "not_regular_file"
  | "not_utf8"
  | "lines_changed";

export const REFUSAL_TEXTS: Readonly<Record<RefusalReason, string>> = {
  unknown_finding: "The finding is not a finding of this pull request.",
  not_open: "The finding is not open.",
  no_suggestion: "The finding has no suggestion.",
  already_applied: "The suggestion is applied already.",
  pull_closed: "The pull request is not open.",
  fork: "The branch of the pull request is in a fork.",
  integration_branch: "The branch of the pull request is the integration branch of its repository.",
  workflow_file: "The file is a workflow file, which the App cannot change.",
  overlap: "The lines overlap the lines of another selected suggestion of the same file.",
  file_missing: "The file is not at the head of the branch.",
  not_regular_file: "The file is not a regular file.",
  not_utf8: "The file is not a UTF-8 text file.",
  lines_changed: "The file changed at these lines, or above them, after the review read them.",
};

export interface Refusal {
  finding_id: string;
  reason: RefusalReason;
}

// The steps of an apply, in their order. The set page shows each step when
// the service starts it.
export type ApplyStep = "check_access" | "read_pull" | "check_lines" | "write_commit" | "move_branch";

export const APPLY_STEP_TEXTS: Readonly<Record<ApplyStep, string>> = {
  check_access: "Check your write access to the repository",
  read_pull: "Read the pull request and its branch",
  check_lines: "Compare the lines of each suggestion with the head of the branch",
  write_commit: "Write the commit",
  move_branch: "Move the branch to the commit",
};

// `1 suggestion`, `2 suggestions`.
export function suggestionCount(count: number): string {
  return count === 1 ? "1 suggestion" : `${count} suggestions`;
}

const WORKFLOW_DIRECTORY = ".github/workflows/";
const REGULAR_FILE_MODES: readonly string[] = ["100644", "100755"];

export function isWorkflowPath(path: string): boolean {
  return path.toLowerCase().startsWith(WORKFLOW_DIRECTORY);
}

// The reason that stops each suggestion of a pull request, from the state of
// the pull request alone, or null.
export function pullRefusalReason(
  repository: RepositoryName,
  pull: { state: GitHubPullState; head_is_fork: boolean | null; head_branch: string | null },
): RefusalReason | null {
  if (pull.state !== "open") {
    return "pull_closed";
  }
  if (pull.head_is_fork === true) {
    return "fork";
  }
  if (pull.head_branch === integrationBranchOf(repository)) {
    return "integration_branch";
  }
  return null;
}

// The commit of each finding whose suggestion is applied.
export function appliedCommits(events: readonly FindingEvent[]): Map<string, string> {
  const commits = new Map<string, string>();
  for (const event of events) {
    if (event.event_type === "suggestion_applied" && event.commit_sha !== null) {
      commits.set(event.finding_id, event.commit_sha);
    }
  }
  return commits;
}

// The reason that stops the suggestion of one finding, from the finding
// alone, or null.
export function findingRefusalReason(finding: Finding, applied: ReadonlyMap<string, string>): RefusalReason | null {
  if (finding.state !== "open") {
    return "not_open";
  }
  if (finding.suggestion === null) {
    return "no_suggestion";
  }
  if (applied.has(finding.id)) {
    return "already_applied";
  }
  if (isWorkflowPath(finding.path)) {
    return "workflow_file";
  }
  return null;
}

interface LineSpan {
  id: string;
  path: string;
  start_line: number;
  end_line: number;
}

// The findings whose lines overlap the lines of another one in the same file.
export function overlappingIds(spans: readonly LineSpan[]): Set<string> {
  const overlapping = new Set<string>();
  for (const [index, first] of spans.entries()) {
    for (const second of spans.slice(index + 1)) {
      const overlap =
        first.path === second.path && first.start_line <= second.end_line && second.start_line <= first.end_line;
      if (overlap) {
        overlapping.add(first.id);
        overlapping.add(second.id);
      }
    }
  }
  return overlapping;
}

// The lines of a text. A line feed at the end of the text ends the last line
// and starts no new line. A line keeps its carriage return.
function linesOf(content: string): string[] {
  const lines = content.split("\n");
  if (content.endsWith("\n")) {
    lines.pop();
  }
  return lines;
}

export interface Edit {
  id: string;
  start_line: number;
  end_line: number;
  lines: readonly string[];
}

// True when the edit replaces, in the head, the lines that the review read:
// the two texts are the same from their first line to the last line of the
// edit. The same text at the line numbers of the edit alone is not a proof.
// When lines above the edit are added or removed, another line with the same
// text (a closing brace, an empty line) can be at those numbers, and the
// edit would replace it.
export function linesAreInPlace(head: string, original: string, edit: Edit): boolean {
  const headLines = linesOf(head);
  const originalLines = linesOf(original);
  if (edit.end_line > headLines.length || edit.end_line > originalLines.length) {
    return false;
  }
  for (let index = 0; index < edit.end_line; index += 1) {
    if (headLines[index] !== originalLines[index]) {
      return false;
    }
  }
  return true;
}

// Replaces the lines of each edit in the text. The edits go from the bottom
// of the file to the top, so that an edit does not move the lines of the
// edits that come after it. A replaced line that ends with a carriage return
// gives a carriage return to the lines that replace it. The edits must not
// overlap, and their lines must be in the text.
export function applyEdits(content: string, edits: readonly Edit[]): string {
  const lines = linesOf(content);
  const endsWithLineFeed = content.endsWith("\n");
  const fromBottom = [...edits].sort((first, second) => second.start_line - first.start_line);
  for (const edit of fromBottom) {
    const usesCarriageReturn = lines[edit.start_line - 1]?.endsWith("\r") === true;
    const replacement = edit.lines.map((line) => (usesCarriageReturn && !line.endsWith("\r") ? `${line}\r` : line));
    lines.splice(edit.start_line - 1, edit.end_line - edit.start_line + 1, ...replacement);
  }
  return lines.join("\n") + (endsWithLineFeed ? "\n" : "");
}

export function commitMessage(input: { count: number; key: SetKey; login: string; userId: number }): string {
  const subject = `Apply ${suggestionCount(input.count)} of OpenCodeReview`;
  const trailer = `Co-authored-by: ${input.login} <${input.userId}+${input.login}@users.noreply.github.com>`;
  return `${subject}\n\nReview: ${setUrl(input.key)}\n\n${trailer}\n`;
}

// Reads the files of the commits of one repository. It reads each directory
// one time, so the files of one directory, and the directories that two
// commits share, cost one call.
class RepositoryFiles {
  private readonly trees = new Map<string, Promise<TreeEntry[]>>();
  private readonly rootTrees = new Map<string, Promise<string>>();
  private readonly texts = new Map<string, Promise<string | null>>();

  constructor(
    private readonly client: GitHubClient,
    private readonly repository: string,
  ) {}

  rootTreeOf(commitSha: string): Promise<string> {
    const known = this.rootTrees.get(commitSha);
    if (known !== undefined) {
      return known;
    }
    const tree = this.client.getTreeOfCommit(this.repository, commitSha);
    this.rootTrees.set(commitSha, tree);
    return tree;
  }

  private entriesOf(treeSha: string): Promise<TreeEntry[]> {
    const known = this.trees.get(treeSha);
    if (known !== undefined) {
      return known;
    }
    const entries = this.client.getTree(this.repository, treeSha);
    this.trees.set(treeSha, entries);
    return entries;
  }

  // The entry of the path in the commit, or null when the commit has no such
  // path.
  async entryAt(commitSha: string, path: string): Promise<TreeEntry | null> {
    let treeSha = await this.rootTreeOf(commitSha);
    const names = path.split("/");
    for (const [depth, name] of names.entries()) {
      const entry = (await this.entriesOf(treeSha)).find((candidate) => candidate.path === name);
      if (entry === undefined) {
        return null;
      }
      if (depth === names.length - 1) {
        return entry;
      }
      if (entry.type !== "tree") {
        return null;
      }
      treeSha = entry.sha;
    }
    return null;
  }

  // The text of a file, or null when the file is not UTF-8.
  textOf(blobSha: string): Promise<string | null> {
    const known = this.texts.get(blobSha);
    if (known !== undefined) {
      return known;
    }
    const content = this.client.getBlob(this.repository, blobSha).then(decodeUtf8);
    this.texts.set(blobSha, content);
    return content;
  }
}

// The plan of one file: the new text with the suggestions that are applied,
// or no change, and the refusals of the other suggestions.
interface FilePlan {
  path: string;
  change: { mode: string; content: string; applied: Finding[] } | null;
  refusals: Refusal[];
}

function editOf(finding: Finding): Edit {
  return {
    id: finding.id,
    start_line: finding.start_line,
    end_line: finding.end_line,
    lines: finding.suggestion?.lines ?? [],
  };
}

function refuseAll(path: string, findings: readonly Finding[], reason: RefusalReason): FilePlan {
  return { path, change: null, refusals: findings.map((finding) => ({ finding_id: finding.id, reason })) };
}

// The text of the file at the commit that the finding was made on, or null
// when that commit has no such UTF-8 file.
async function originalTextOf(files: RepositoryFiles, finding: Finding): Promise<string | null> {
  const originalEntry = await files.entryAt(finding.original_commit, finding.path);
  if (originalEntry === null || originalEntry.type !== "blob") {
    return null;
  }
  return files.textOf(originalEntry.sha);
}

// Plans the change of one file: the suggestions whose lines are in place at
// the head, as they were at the commit of their finding, are applied to the
// text of the head, and each other one is refused with its reason.
async function planFile(
  files: RepositoryFiles,
  headSha: string,
  path: string,
  findings: readonly Finding[],
): Promise<FilePlan> {
  const headEntry = await files.entryAt(headSha, path);
  if (headEntry === null) {
    return refuseAll(path, findings, "file_missing");
  }
  if (headEntry.type !== "blob" || !REGULAR_FILE_MODES.includes(headEntry.mode)) {
    return refuseAll(path, findings, "not_regular_file");
  }
  const headText = await files.textOf(headEntry.sha);
  if (headText === null) {
    return refuseAll(path, findings, "not_utf8");
  }
  const applied: Finding[] = [];
  const refusals: Refusal[] = [];
  for (const finding of findings) {
    const originalText = await originalTextOf(files, finding);
    if (originalText !== null && linesAreInPlace(headText, originalText, editOf(finding))) {
      applied.push(finding);
    } else {
      refusals.push({ finding_id: finding.id, reason: "lines_changed" });
    }
  }
  if (applied.length === 0) {
    return { path, change: null, refusals };
  }
  return { path, change: { mode: headEntry.mode, content: applyEdits(headText, applied.map(editOf)), applied }, refusals };
}

export type ApplyOutcome =
  | { outcome: "applied"; commit_sha: string; applied: Finding[]; refusals: Refusal[] }
  | { outcome: "nothing_applied"; refusals: Refusal[] }
  | { outcome: "branch_moved"; refusals: Refusal[] };

export interface ApplyRequest {
  key: SetKey;
  repository: RepositoryName;
  number: number;
  findingIds: readonly string[];
  user: { login: string; id: number };
}

function groupByPath(findings: readonly Finding[]): Map<string, Finding[]> {
  const groups = new Map<string, Finding[]>();
  for (const finding of findings) {
    groups.set(finding.path, [...(groups.get(finding.path) ?? []), finding]);
  }
  return groups;
}

// Splits the selected findings into the ones that can be applied, as far as
// the store and the pull request tell, and the refusals of the others.
function selectCandidates(
  request: ApplyRequest,
  findings: readonly Finding[],
  applied: ReadonlyMap<string, string>,
  live: LivePull,
): { candidates: Finding[]; refusals: Refusal[] } {
  const ofPull = new Map(
    findings
      .filter((finding) => finding.repository === request.repository && finding.pr_number === request.number)
      .map((finding) => [finding.id, finding]),
  );
  const pullReason = pullRefusalReason(request.repository, live);
  const candidates: Finding[] = [];
  const refusals: Refusal[] = [];
  for (const id of request.findingIds) {
    const finding = ofPull.get(id);
    if (finding === undefined) {
      refusals.push({ finding_id: id, reason: "unknown_finding" });
      continue;
    }
    const reason = findingRefusalReason(finding, applied) ?? pullReason;
    if (reason !== null) {
      refusals.push({ finding_id: id, reason });
      continue;
    }
    candidates.push(finding);
  }
  const overlapping = overlappingIds(candidates);
  return {
    candidates: candidates.filter((finding) => !overlapping.has(finding.id)),
    refusals: [...refusals, ...[...overlapping].map((id) => ({ finding_id: id, reason: "overlap" as const }))],
  };
}

// Applies the selected suggestions of one pull request in one commit on its
// branch. The commit has the live head as its parent, and the branch moves
// without force, so GitHub refuses the move when the branch has another
// commit by then. It gives each step to `onStep` when it starts the step. A
// fault of GitHub throws a GitHubError.
export async function applySuggestions(
  context: Context,
  request: ApplyRequest,
  onStep: (step: ApplyStep) => void,
): Promise<ApplyOutcome> {
  const { fetch, now } = context.dependencies;
  onStep("read_pull");
  const [findings, events] = await Promise.all([readFindings(context.db, request.key), readEvents(context.db, request.key)]);
  const client = await installationClient(fetch, context.config.app, now(), {
    repositories: [request.repository],
    permissions: { contents: "write", pull_requests: "read" },
  });
  const live = await client.getPull(request.repository, request.number);
  const selection = selectCandidates(request, findings, appliedCommits(events), live);
  onStep("check_lines");
  const files = new RepositoryFiles(client, request.repository);
  const plans = await Promise.all(
    [...groupByPath(selection.candidates)].map(([path, ofFile]) => planFile(files, live.head_sha, path, ofFile)),
  );
  const refusals = [...selection.refusals, ...plans.flatMap((plan) => plan.refusals)];
  const changes = plans.flatMap((plan) => (plan.change === null ? [] : [{ path: plan.path, ...plan.change }]));
  const applied = changes.flatMap((change) => change.applied);
  if (applied.length === 0) {
    return { outcome: "nothing_applied", refusals };
  }
  onStep("write_commit");
  const blobs = await Promise.all(
    changes.map(async (change) => ({
      path: change.path,
      mode: change.mode,
      sha: await client.createBlob(request.repository, utf8(change.content)),
    })),
  );
  const tree = await client.createTree(request.repository, await files.rootTreeOf(live.head_sha), blobs);
  const commitSha = await client.createCommit(request.repository, {
    message: commitMessage({ count: applied.length, key: request.key, login: request.user.login, userId: request.user.id }),
    tree,
    parent: live.head_sha,
  });
  onStep("move_branch");
  if (!(await client.advanceBranch(request.repository, live.head_branch, { from: live.head_sha, to: commitSha }))) {
    return { outcome: "branch_moved", refusals };
  }
  await recordSuggestionsApplied(context.db, {
    key: request.key,
    findingIds: applied.map((finding) => finding.id),
    actor: request.user.login,
    commitSha,
    now: now().toISOString(),
  });
  return { outcome: "applied", commit_sha: commitSha, applied, refusals };
}

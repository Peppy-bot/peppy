// The GitHub updates of the service, as the App: the commit status, the
// summary comment and the approval of each pull request. The pull requests
// of a set are updated in parallel, and the calls of one pull request are in
// order. A fault of one update does not stop the others: each fault becomes
// one text of the result, with no content of a finding.

import {
  CHANGED_SET_MESSAGE,
  appApprovalsOf,
  decideApproval,
  goesIntoIntegrationBranch,
  isApprovable,
  type AppApproval,
} from "./approval";
import { isSetRepository, roundUrl, setUrl } from "./constants";
import type { Context } from "./env";
import { GitHubError, installationClient, type GitHubClient, type LivePull, type TokenScope } from "./github";
import type { SetKey } from "./keys";
import {
  readOpenCounts,
  readPulls,
  readSet,
  readSummaryCommentOfPull,
  recordApproval,
  recordPullObservation,
  recordSummaryComment,
  type OpenCounts,
  type PullRow,
  type SetRow,
} from "./store";
import { renderSummaryComment, type SummaryStatus } from "./summary";

export const FAILED_REVIEW_DESCRIPTION = "The review did not complete.";

// What starts the updates: a report (a round or a review that did not
// complete, stored or sent again), or a change of a finding by a user. The
// updates of a report are the updates of the newest report of the set at
// this time, as the store holds it.
export type SyncTrigger = "report" | "finding_change";

// What the store holds for a set at one time.
interface SetState {
  set: SetRow;
  pulls: PullRow[];
  openCounts: OpenCounts;
  // True when the newest report of the set is a round that gave the status
  // `success` to each of its pull requests.
  roundIsComplete: boolean;
}

async function readSetState(context: Context, key: SetKey): Promise<SetState | null> {
  const [set, pulls, openCounts] = await Promise.all([
    readSet(context.db, key),
    readPulls(context.db, key),
    readOpenCounts(context.db, key),
  ]);
  if (set === null) {
    return null;
  }
  const roundPulls = pulls.filter((pull) => pull.in_set);
  const roundIsComplete = set.status === "completed" && roundPulls.every((pull) => pull.status_state === "success");
  return { set, pulls, openCounts, roundIsComplete };
}

// True when the store, at this time, still allows the approval of the
// commit of the pull request: the set has no open finding, its newest round
// is complete, and that round read this commit of the pull request.
async function approvalStillHolds(context: Context, key: SetKey, pull: PullRow, commitId: string): Promise<boolean> {
  const state = await readSetState(context, key);
  const current = state?.pulls.find((row) => row.repository === pull.repository && row.number === pull.number);
  return (
    state !== null &&
    current !== undefined &&
    state.openCounts.total() === 0 &&
    state.roundIsComplete &&
    current.in_set &&
    current.reviewed !== false &&
    current.head_sha === commitId
  );
}

// The updates of a failed report go to the pull requests of that report.
// The other updates go to the pull requests of the newest round.
function isTarget(trigger: SyncTrigger, set: SetRow, pull: PullRow): boolean {
  return trigger === "report" && set.status === "failed" ? pull.in_failed_report : pull.in_set;
}

function scopeOf(trigger: SyncTrigger, targets: readonly PullRow[]): TokenScope {
  const repositories = targets.map((pull) => pull.repository);
  if (trigger === "finding_change") {
    return { repositories, permissions: { pull_requests: "write" } };
  }
  return { repositories, permissions: { pull_requests: "write", statuses: "write" } };
}

// An approval of the App that GitHub did not dismiss after each call. The
// pull request stays approved, so the text tells the user that, and how to
// try again.
class ApprovalNotDismissed extends Error {
  constructor(pull: PullRow, cause: GitHubError) {
    super(
      `The App could not dismiss its approval of ${pull.repository}#${pull.number}. The pull request is still ` +
        `approved. ${cause.message} To try again, dismiss the approval of the App on the pull request in GitHub, ` +
        "or start a new review of the set with the comment /open-code-review on the pull request.",
    );
    this.name = "ApprovalNotDismissed";
  }
}

function describeFault(error: unknown, pull: PullRow | null): string {
  if (error instanceof GitHubError || error instanceof ApprovalNotDismissed) {
    return error.message;
  }
  console.error("fault in a GitHub update", error instanceof Error ? error.name : typeof error);
  const subject = pull === null ? "the set" : `${pull.repository}#${pull.number}`;
  return `The service had an internal fault in the GitHub updates of ${subject}.`;
}

function summaryStatusOf(set: SetRow, pull: PullRow): SummaryStatus {
  if (set.status === "failed") {
    return "failed";
  }
  if (pull.status_state === null) {
    throw new Error("A pull request of the newest round has no status.");
  }
  return pull.status_state;
}

async function writeStatus(
  client: GitHubClient,
  state: SetState,
  pull: PullRow,
  live: LivePull,
  trigger: SyncTrigger,
): Promise<void> {
  if (trigger === "finding_change" || !goesIntoIntegrationBranch(pull.repository, live)) {
    return;
  }
  if (state.set.status === "failed") {
    await client.setStatus(pull.repository, live.head_sha, {
      state: "failure",
      description: FAILED_REVIEW_DESCRIPTION,
      target_url: state.set.last_run_url,
    });
    return;
  }
  if (pull.head_sha === null || pull.status_state === null || pull.status_description === null) {
    throw new Error("A pull request of the newest round has no head or no status.");
  }
  await client.setStatus(pull.repository, pull.head_sha, {
    state: pull.status_state,
    description: pull.status_description,
    target_url: roundUrl(state.set.key, state.set.latest_round_number),
  });
}

// Writes the one summary comment of the pull request: it updates the comment
// that the service holds for the pull request, in this set or in another
// one, and it makes a new comment when GitHub does not hold that one.
async function writeSummaryComment(
  context: Context,
  client: GitHubClient,
  state: SetState,
  pull: PullRow,
  live: LivePull,
): Promise<void> {
  const body = renderSummaryComment({
    key: state.set.key,
    kind: state.set.kind,
    branch: state.set.branch,
    round: state.set.latest_round_number,
    head: pull.head_sha ?? live.head_sha,
    status: summaryStatusOf(state.set, pull),
    reviewed: pull.reviewed !== false,
    openOfPull: state.openCounts.ofPull(pull.repository, pull.number),
    openOfSet: state.openCounts.total(),
  });
  const knownId =
    pull.summary_comment_id ?? (await readSummaryCommentOfPull(context.db, pull.repository, pull.number));
  const isUpdated = knownId !== null && (await client.updateComment(pull.repository, knownId, body));
  const commentId = isUpdated ? knownId : await client.createComment(pull.repository, pull.number, body);
  if (commentId !== pull.summary_comment_id) {
    await recordSummaryComment(context.db, pull, commentId);
  }
}

// The approval of the App that stands on the pull request: the one at the
// live head when there is one, else the newest one.
function standingApproval(approvals: readonly AppApproval[], live: LivePull): { sha: string; review_id: number } | null {
  const approval = approvals.find((entry) => entry.commit_id === live.head_sha) ?? approvals.at(-1);
  if (approval === undefined || approval.commit_id === null) {
    return null;
  }
  return { sha: approval.commit_id, review_id: approval.review_id };
}

// Dismisses each of the approvals. Gives the approvals that GitHub did not
// dismiss, and the fault of the last of them.
async function dismissApprovals(
  client: GitHubClient,
  pull: PullRow,
  approvals: readonly AppApproval[],
  message: string,
): Promise<{ notDismissed: AppApproval[]; fault: GitHubError | null }> {
  const notDismissed: AppApproval[] = [];
  let fault: GitHubError | null = null;
  for (const approval of approvals) {
    try {
      await client.dismissReview(pull.repository, pull.number, approval.review_id, message);
    } catch (error) {
      if (!(error instanceof GitHubError)) {
        throw error;
      }
      notDismissed.push(approval);
      fault = error;
    }
  }
  return { notDismissed, fault };
}

// Approves the pull request, or dismisses approvals of the App, as
// `decideApproval` tells. The reviews come from GitHub at this time. The App
// approves in the set repositories only, so the other repositories have no
// approval of the App to read.
//
// The decision uses the state of the set that the updates started with. A
// user or a report can change the set while the calls to GitHub run, so the
// store is read again after an approval, and the approval is dismissed when
// the store does not allow it any more. The updates of that other change
// read the reviews after its write: they dismiss an approval that was there
// before, and this check dismisses an approval that came after.
//
// The store records the approval that stands after the calls, also when
// GitHub did not dismiss an approval.
async function writeApproval(
  context: Context,
  client: GitHubClient,
  state: SetState,
  pull: PullRow,
  live: LivePull,
): Promise<void> {
  if (!isSetRepository(pull.repository)) {
    return;
  }
  const approvals = appApprovalsOf(await client.listReviews(pull.repository, pull.number));
  const decision = decideApproval({
    repository: pull.repository,
    live,
    roundHead: pull.head_sha,
    reviewed: pull.reviewed !== false,
    openFindings: state.openCounts.total(),
    roundIsComplete: state.roundIsComplete,
    approvals,
  });
  if (decision.action === "approve") {
    const body = `No finding of the review is open. [Open the review](${setUrl(state.set.key)}).`;
    const reviewId = await client.approve(pull.repository, pull.number, decision.commit_id, body);
    if (await approvalStillHolds(context, state.set.key, pull, decision.commit_id)) {
      await recordApproval(context.db, pull, { sha: decision.commit_id, review_id: reviewId });
      return;
    }
    const newApproval = { review_id: reviewId, commit_id: decision.commit_id };
    const { notDismissed, fault } = await dismissApprovals(client, pull, [newApproval], CHANGED_SET_MESSAGE);
    await recordApproval(context.db, pull, standingApproval([...approvals, ...notDismissed], live));
    if (fault !== null) {
      throw new ApprovalNotDismissed(pull, fault);
    }
    return;
  }
  if (decision.action === "dismiss") {
    const { notDismissed, fault } = await dismissApprovals(client, pull, decision.approvals, decision.message);
    const kept = approvals.filter(
      (approval) => !decision.approvals.includes(approval) || notDismissed.includes(approval),
    );
    await recordApproval(context.db, pull, standingApproval(kept, live));
    if (fault !== null) {
      throw new ApprovalNotDismissed(pull, fault);
    }
    return;
  }
  await recordApproval(context.db, pull, standingApproval(approvals, live));
}

async function syncPull(
  context: Context,
  client: GitHubClient,
  state: SetState,
  pull: PullRow,
  trigger: SyncTrigger,
): Promise<string[]> {
  let live: LivePull;
  try {
    live = await client.getPull(pull.repository, pull.number);
  } catch (error) {
    return [describeFault(error, pull)];
  }
  const steps = [
    () =>
      recordPullObservation(context.db, pull, {
        github_state: live.state,
        head_branch: live.head_branch,
        head_is_fork: live.head_is_fork,
        approvable: isApprovable(pull.repository, live, pull.head_sha),
        checked_at: context.dependencies.now().toISOString(),
      }),
    () => writeStatus(client, state, pull, live, trigger),
    () => writeSummaryComment(context, client, state, pull, live),
    () => writeApproval(context, client, state, pull, live),
  ];
  const faults: string[] = [];
  for (const step of steps) {
    try {
      await step();
    } catch (error) {
      faults.push(describeFault(error, pull));
    }
  }
  return faults;
}

// Does the GitHub updates of the set and gives the faults, one text for each
// update that failed.
export async function syncGitHub(context: Context, key: SetKey, trigger: SyncTrigger): Promise<string[]> {
  const state = await readSetState(context, key);
  if (state === null) {
    return [];
  }
  const targets = state.pulls.filter((pull) => isTarget(trigger, state.set, pull));
  if (targets.length === 0) {
    return [];
  }
  let client: GitHubClient;
  try {
    const { fetch, now } = context.dependencies;
    client = await installationClient(fetch, context.config.app, now(), scopeOf(trigger, targets));
  } catch (error) {
    return [describeFault(error, null)];
  }
  const faults = await Promise.all(targets.map((pull) => syncPull(context, client, state, pull, trigger)));
  return faults.flat();
}

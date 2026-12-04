// The decisions on the approval of the App. They are functions of their
// inputs alone: the pull request as GitHub holds it, the reviews that GitHub
// gave, and the state of the set in the store. The App approves a pull request
// of which the review read no changed file too. The review reads no submodule
// (a gitlink) and no .gitmodules, so the CODEOWNERS of peppy-superproject, the
// one reviewed repository with submodules, gives each gitlink and .gitmodules
// an owner: the approval of the App does not count for a change of a
// submodule, nor for a new submodule. Its suite submodule-owners checks that
// each gitlink of its tree has an owner.

import { APP_BOT_LOGIN, integrationBranchOf, type RepositoryName } from "./constants";
import type { LivePull, Review } from "./github";

export const OPEN_FINDINGS_MESSAGE = "The review of the set has open findings.";
export const MOVED_HEAD_MESSAGE = "The review did not complete on the head of this pull request.";
export const CHANGED_SET_MESSAGE = "The review of the set changed while the App approved this pull request.";

export interface AppApproval {
  review_id: number;
  commit_id: string | null;
}

// The reviews of the App that approve the pull request at this time.
export function appApprovalsOf(reviews: readonly Review[]): AppApproval[] {
  return reviews
    .filter((review) => review.author === APP_BOT_LOGIN && review.state === "APPROVED")
    .map((review) => ({ review_id: review.id, commit_id: review.commit_id }));
}

export function goesIntoIntegrationBranch(repository: RepositoryName, live: LivePull): boolean {
  return live.base_branch === integrationBranchOf(repository);
}

// A pull request that the App can approve: open, not a draft, into the
// integration branch of its repository, and with the head that the newest
// round read.
export function isApprovable(repository: RepositoryName, live: LivePull, roundHead: string | null): boolean {
  return (
    live.state === "open" &&
    !live.draft &&
    goesIntoIntegrationBranch(repository, live) &&
    live.head_sha === roundHead
  );
}

export interface ApprovalInput {
  repository: RepositoryName;
  live: LivePull;
  // The head that the newest round read. null while no round read the pull
  // request.
  roundHead: string | null;
  // The open findings of all the pull requests of the set.
  openFindings: number;
  // True when the newest report of the set is a round that gave the status
  // `success` to each of its pull requests.
  roundIsComplete: boolean;
  approvals: readonly AppApproval[];
}

export type ApprovalDecision =
  | { action: "approve"; commit_id: string }
  | { action: "keep"; approval: AppApproval }
  | { action: "dismiss"; approvals: readonly AppApproval[]; message: string }
  | { action: "none" };

function dismissal(approvals: readonly AppApproval[], message: string): ApprovalDecision {
  return approvals.length === 0 ? { action: "none" } : { action: "dismiss", approvals, message };
}

export function decideApproval(input: ApprovalInput): ApprovalDecision {
  if (input.live.state !== "open") {
    return { action: "none" };
  }
  if (input.openFindings > 0) {
    return dismissal(input.approvals, OPEN_FINDINGS_MESSAGE);
  }
  if (!input.roundIsComplete) {
    const stale = input.approvals.filter((approval) => approval.commit_id !== input.live.head_sha);
    return dismissal(stale, MOVED_HEAD_MESSAGE);
  }
  if (!isApprovable(input.repository, input.live, input.roundHead)) {
    return { action: "none" };
  }
  const standing = input.approvals.find((approval) => approval.commit_id === input.live.head_sha);
  if (standing !== undefined) {
    return { action: "keep", approval: standing };
  }
  return { action: "approve", commit_id: input.live.head_sha };
}

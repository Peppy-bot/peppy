// The daily work of the service: it deletes the sets that are too old and
// the API tokens that expired, and it reads from GitHub the state of the pull
// requests that it holds as open.

import { RETENTION_DAYS, STATE_REFRESH_LIMIT } from "./constants";
import type { Context } from "./env";
import { GitHubError, installationClient, type GitHubClient } from "./github";
import {
  deleteExpiredSets,
  listPullsToRefresh,
  recordPullStateChecks,
  type PullStateCheck,
  type PullToRefresh,
} from "./store";
import { deleteExpiredApiTokens } from "./tokens";

const MILLISECONDS_PER_DAY = 24 * 60 * 60 * 1000;
// The runtime opens 6 connections at one time at most.
const PARALLEL_READS = 6;

export interface MaintenanceResult {
  deletedSets: number;
  deletedTokens: number;
  checkedPulls: number;
}

export function retentionCutoff(scheduledTime: Date): string {
  return new Date(scheduledTime.getTime() - RETENTION_DAYS * MILLISECONDS_PER_DAY).toISOString();
}

// Reads one pull request. A fault of GitHub gives a check with no state, so
// that the pull request goes to the end of the queue as the others do.
async function checkPullState(client: GitHubClient, pull: PullToRefresh): Promise<PullStateCheck> {
  try {
    const live = await client.getPull(pull.repository, pull.number);
    return { pull, state: live.state };
  } catch (error) {
    if (error instanceof GitHubError) {
      return { pull, state: null };
    }
    throw error;
  }
}

async function refreshPullStates(context: Context): Promise<number> {
  const { fetch, now } = context.dependencies;
  const pulls = await listPullsToRefresh(context.db, STATE_REFRESH_LIMIT);
  if (pulls.length === 0) {
    return 0;
  }
  const client = await installationClient(fetch, context.config.app, now(), {
    repositories: pulls.map((pull) => pull.repository),
    permissions: { pull_requests: "read" },
  });
  const checks: PullStateCheck[] = [];
  for (let start = 0; start < pulls.length; start += PARALLEL_READS) {
    const group = pulls.slice(start, start + PARALLEL_READS);
    checks.push(...(await Promise.all(group.map((pull) => checkPullState(client, pull)))));
  }
  await recordPullStateChecks(context.db, checks, now().toISOString());
  return checks.length;
}

export async function runDailyMaintenance(context: Context, scheduledTime: Date): Promise<MaintenanceResult> {
  const deletedSets = await deleteExpiredSets(context.db, retentionCutoff(scheduledTime));
  const deletedTokens = await deleteExpiredApiTokens(context.db, scheduledTime);
  const checkedPulls = await refreshPullStates(context);
  return { deletedSets, deletedTokens, checkedPulls };
}

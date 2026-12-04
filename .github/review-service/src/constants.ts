// The names that the review service shares with the review job, the merge-set
// bot and the Terraform stack of the service.

export const ORGANIZATION = "Peppy-bot";
export const ORIGIN = "https://review.peppy.bot";
export const APP_BOT_LOGIN = "peppy-open-code-review[bot]";
export const STATUS_CONTEXT = "open-code-review";
export const RUN_URL_PREFIX = "https://github.com/Peppy-bot/peppy-superproject/actions/runs/";
export const GITHUB_API = "https://api.github.com";
export const GITHUB_WEB = "https://github.com";

// A member of one of these teams of the organization can open the site.
export const TEAM_SLUGS: readonly string[] = ["peppy-devs", "peppy-super-admin"];

interface RepositoryRule {
  // The branch that a pull request must go into to get the commit status.
  readonly integrationBranch: string;
  // A set of several pull requests holds pull requests of set repositories
  // alone. A pull request of another repository is always alone.
  readonly isSetRepository: boolean;
}

// The 13 reviewed repositories. A set holds pull requests of the 9 set
// repositories. A pull request of the 4 others is always alone.
export const REPOSITORIES = {
  peppy: { integrationBranch: "dev", isSetRepository: true },
  "public-peppy-libs": { integrationBranch: "main", isSetRepository: true },
  "contracts-hub": { integrationBranch: "main", isSetRepository: true },
  "launchers-hub": { integrationBranch: "main", isSetRepository: true },
  "mcp-hub": { integrationBranch: "main", isSetRepository: true },
  "nodes-hub": { integrationBranch: "main", isSetRepository: true },
  "pairings-hub": { integrationBranch: "main", isSetRepository: true },
  "private-nodes-hub": { integrationBranch: "main", isSetRepository: true },
  platform: { integrationBranch: "main", isSetRepository: true },
  honez: { integrationBranch: "main", isSetRepository: false },
  infraops: { integrationBranch: "main", isSetRepository: false },
  "landing-page": { integrationBranch: "main", isSetRepository: false },
  "peppy-superproject": { integrationBranch: "main", isSetRepository: false },
} as const satisfies Record<string, RepositoryRule>;

export type RepositoryName = keyof typeof REPOSITORIES;

export const REPOSITORY_NAMES = Object.keys(REPOSITORIES) as RepositoryName[];

export function isRepositoryName(name: string): name is RepositoryName {
  return Object.hasOwn(REPOSITORIES, name);
}

export function integrationBranchOf(repository: RepositoryName): string {
  return REPOSITORIES[repository].integrationBranch;
}

export function isSetRepository(repository: RepositoryName): boolean {
  return REPOSITORIES[repository].isSetRepository;
}

export const SEVERITIES = ["critical", "high", "medium", "low"] as const;
export type Severity = (typeof SEVERITIES)[number];

export const CATEGORIES = [
  "bug",
  "security",
  "performance",
  "maintainability",
  "test",
  "style",
  "documentation",
  "other",
] as const;
export type Category = (typeof CATEGORIES)[number];

// The color of each severity in the badges of OpenCodeReview: the name that
// shields.io takes in the address of a badge, and the same color in CSS.
export const SEVERITY_COLORS: Readonly<Record<Severity, { shields: string; css: string }>> = {
  critical: { shields: "darkred", css: "#8b0000" },
  high: { shields: "red", css: "#e05d44" },
  medium: { shields: "orange", css: "#fe7d37" },
  low: { shields: "green", css: "#97ca00" },
};

export const FINDING_STATES = ["open", "will_not_fix", "addressed", "out_of_set"] as const;
export type FindingState = (typeof FINDING_STATES)[number];

// The service deletes a set this long after its last round.
export const RETENTION_DAYS = 180;

// The scheduled handler reads at most this number of pull requests from
// GitHub in one run. A read is GITHUB_CALL_ATTEMPTS calls at most, and the
// installation token is GITHUB_CALL_ATTEMPTS + 1 calls at most (see
// src/github.ts), so a run stays below the limit of 1000 subrequests of one
// invocation.
export const STATE_REFRESH_LIMIT = 200;

export const SESSION_LIFETIME_SECONDS = 24 * 60 * 60;
export const LOGIN_LIFETIME_SECONDS = 10 * 60;

export const MAX_REPORT_BYTES = 4 * 1024 * 1024;
export const MAX_FORM_BYTES = 64 * 1024;
// An event of a pull request holds its title and its body, which GitHub keeps
// below 65 536 characters, and the objects of its repositories and users.
export const MAX_WEBHOOK_BYTES = 1024 * 1024;

// D1 refuses a text value or a row above 2 000 000 bytes. A finding and the
// warnings of a round stay below this bound, with room for the other columns.
export const MAX_STORED_FINDING_BYTES = 1_000_000;
export const MAX_STORED_WARNINGS_BYTES = 1_000_000;

export function setUrl(key: string): string {
  return `${ORIGIN}/sets/${key}/`;
}

// The identifier of the section of a pull request on the page of its set.
export function pullAnchor(repository: string, number: number): string {
  return `pull-${repository}-${number}`;
}

export function pullOfSetUrl(key: string, repository: string, number: number): string {
  return `${setUrl(key)}#${pullAnchor(repository, number)}`;
}

// The identifier of the card of a finding on the page of its set.
export function findingAnchor(findingId: string): string {
  return `finding-${findingId}`;
}

export function findingUrl(key: string, findingId: string): string {
  return `${setUrl(key)}#${findingAnchor(findingId)}`;
}

export function roundUrl(key: string, round: number): string {
  return `${ORIGIN}/sets/${key}/rounds/${round}/`;
}

export function pullRequestUrl(repository: string, number: number): string {
  return `${GITHUB_WEB}/${ORGANIZATION}/${repository}/pull/${number}`;
}

export function commitUrl(repository: string, sha: string): string {
  return `${GITHUB_WEB}/${ORGANIZATION}/${repository}/commit/${sha}`;
}

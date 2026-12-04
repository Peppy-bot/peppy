// The calls of the service to GitHub. Each answer is parsed into a typed
// value here. A call that GitHub refuses, or that gives an answer of another
// form, throws a GitHubError whose text holds the name of the operation and
// the status alone.
//
// A call that gets an answer of 500 or more, or no answer, is sent again at
// once when its method is safe to repeat, GITHUB_CALL_ATTEMPTS calls in total
// at most. A POST is never sent again: a second comment or a second approval
// is worse than a fault that the caller shows.

import { base64Decode, base64Encode } from "./codec";
import { GITHUB_API, GITHUB_WEB, ORGANIZATION, STATUS_CONTEXT } from "./constants";
import { importAppPrivateKey, signAppToken } from "./crypto";
import {
  ParseError,
  anyText,
  boolean,
  integer,
  list,
  looseObject,
  nullable,
  oneOf,
  pattern,
  type Parser,
} from "./parse";
import type { GitHubPullState } from "./store";

export interface HttpRequest {
  method: string;
  headers: Record<string, string>;
  body?: string;
}

// The outbound HTTP of the service. The Worker gives the `fetch` of the
// runtime, and a test gives a fake of GitHub.
export type HttpFetch = (url: string, request: HttpRequest) => Promise<Response>;

// A call that GitHub did not do. `isRateLimit` is true when GitHub refused it
// because the token used up its rate limit, for which a later call can pass.
export class GitHubError extends Error {
  constructor(
    readonly operation: string,
    readonly status: number | null,
    readonly isRateLimit = false,
  ) {
    super(
      status === null
        ? `GitHub gave no usable answer to: ${operation}.`
        : `GitHub answered HTTP ${status} to: ${operation}.`,
    );
    this.name = "GitHubError";
  }
}

interface Answer {
  status: number;
  body: unknown;
  nextPage: string | null;
  isRateLimit: boolean;
}

const MAX_PAGES = 50;
const PAGE_SIZE = 100;

export const GITHUB_CALL_ATTEMPTS = 3;
const REPEATABLE_METHODS: readonly string[] = ["GET", "PUT", "PATCH", "DELETE"];

// The URL of the next page of a list, from the `Link` header of GitHub. A
// URL of another host is not followed, so that the token goes to GitHub only.
function nextPageOf(response: Response): string | null {
  const link = response.headers.get("Link") ?? "";
  const next = /<([^<>]+)>;\s*rel="next"/.exec(link)?.[1];
  return next !== undefined && next.startsWith(`${GITHUB_API}/`) ? next : null;
}

const GITHUB_API_MEDIA_TYPE = "application/vnd.github+json";
// The token endpoint of the OAuth sign-in answers JSON for this type alone.
const JSON_MEDIA_TYPE = "application/json";

function parseJsonOrNull(text: string): unknown {
  try {
    return JSON.parse(text) as unknown;
  } catch {
    return null;
  }
}

// True for the answer of GitHub to a token that used up its rate limit: HTTP
// 429, or HTTP 403 with no request left (the primary rate limit) or with a
// time to wait (a secondary rate limit).
function isRateLimitAnswer(response: Response, body: unknown): boolean {
  if (response.status === 429) {
    return true;
  }
  if (response.status !== 403) {
    return false;
  }
  const { headers } = response;
  // GitHub does not always send a header with a secondary rate limit: its
  // message alone names it then.
  const message = typeof body === "object" && body !== null && "message" in body ? String(body.message) : "";
  return headers.get("x-ratelimit-remaining") === "0" || headers.has("retry-after") || /rate limit/i.test(message);
}

// Sends the request one time. Gives the status and the JSON of the answer,
// or null when the request got no answer. An answer whose body is not JSON
// has the body null, so that a refusal of GitHub keeps its status.
async function sendOnce(fetcher: HttpFetch, url: string, request: HttpRequest): Promise<Answer | null> {
  try {
    const response = await fetcher(url, request);
    const body = parseJsonOrNull(await response.text());
    return {
      status: response.status,
      body,
      nextPage: nextPageOf(response),
      isRateLimit: isRateLimitAnswer(response, body),
    };
  } catch {
    return null;
  }
}

function isFaultOfGitHub(answer: Answer | null): boolean {
  return answer === null || answer.status >= 500;
}

// Sends the request, and sends it again after a fault of GitHub when its
// method is safe to repeat. Gives the last answer.
async function send(
  fetcher: HttpFetch,
  operation: string,
  url: string,
  request: { method: string; token: string | null; accept: string; body?: unknown },
): Promise<Answer> {
  const headers: Record<string, string> = {
    Accept: request.accept,
    "User-Agent": "peppy-open-code-review-service",
    "X-GitHub-Api-Version": "2022-11-28",
  };
  if (request.token !== null) {
    headers.Authorization = `Bearer ${request.token}`;
  }
  if (request.body !== undefined) {
    headers["Content-Type"] = "application/json";
  }
  const httpRequest: HttpRequest = {
    method: request.method,
    headers,
    ...(request.body === undefined ? {} : { body: JSON.stringify(request.body) }),
  };
  const maxCalls = REPEATABLE_METHODS.includes(request.method) ? GITHUB_CALL_ATTEMPTS : 1;
  let answer = await sendOnce(fetcher, url, httpRequest);
  for (let call = 2; call <= maxCalls && isFaultOfGitHub(answer); call += 1) {
    answer = await sendOnce(fetcher, url, httpRequest);
  }
  if (answer === null) {
    throw new GitHubError(operation, null);
  }
  return answer;
}

function parseAnswer<T>(operation: string, answer: Answer, expectedStatus: number, parser: Parser<T>): T {
  if (answer.status !== expectedStatus) {
    throw new GitHubError(operation, answer.status, answer.isRateLimit);
  }
  try {
    return parser(answer.body, "answer");
  } catch (error) {
    if (error instanceof ParseError) {
      throw new GitHubError(operation, null);
    }
    throw error;
  }
}

const commitSha = pattern(/^[0-9a-f]{40}$/, "a commit of 40 hexadecimal characters");
const identifier = integer({ min: 1 });
const withId = looseObject({ id: identifier });
const withSha = looseObject({ sha: commitSha });

const pullAnswer = looseObject({
  state: oneOf(["open", "closed"]),
  merged: boolean,
  draft: boolean,
  head: looseObject({
    sha: commitSha,
    ref: anyText,
    repo: nullable(looseObject({ full_name: anyText })),
  }),
  base: looseObject({ ref: anyText }),
});

// A pull request as GitHub holds it at the time of the call.
export interface LivePull {
  state: GitHubPullState;
  draft: boolean;
  head_sha: string;
  head_branch: string;
  // True when the head branch is in another repository, or when that
  // repository is deleted.
  head_is_fork: boolean;
  base_branch: string;
}

const reviewAnswer = looseObject({
  id: identifier,
  user: nullable(looseObject({ login: anyText })),
  state: anyText,
  commit_id: nullable(anyText),
});

export interface Review {
  id: number;
  author: string | null;
  state: string;
  commit_id: string | null;
}

const permissionAnswer = looseObject({ permission: anyText });
const WRITE_PERMISSIONS: readonly string[] = ["admin", "maintain", "write"];

const treeAnswer = looseObject({
  truncated: boolean,
  tree: list(looseObject({ path: anyText, mode: anyText, type: anyText, sha: commitSha }), {
    min: 0,
    max: Number.MAX_SAFE_INTEGER,
  }),
});

export interface TreeEntry {
  path: string;
  mode: string;
  type: string;
  sha: string;
}

const blobAnswer = looseObject({ content: anyText, encoding: oneOf(["base64"]) });
const commitAnswer = looseObject({ tree: withSha });
const userAnswer = looseObject({ login: anyText, id: identifier });
const teamAnswer = looseObject({ slug: anyText, organization: looseObject({ login: anyText }) });
const installationTokenAnswer = looseObject({ token: anyText });
const oauthTokenAnswer = looseObject({ access_token: anyText });

export interface GitHubUser {
  login: string;
  id: number;
}

export interface Team {
  slug: string;
  organization: string;
}

export interface CommitStatus {
  state: "success" | "failure";
  description: string;
  target_url: string;
}

function encodeBranch(branch: string): string {
  return branch.split("/").map(encodeURIComponent).join("/");
}

// The GitHub API with one token: an installation token of the App, or the
// token of a user who signs in.
export class GitHubClient {
  constructor(
    private readonly fetcher: HttpFetch,
    private readonly token: string,
  ) {}

  private repositoryUrl(repository: string, path: string): string {
    return `${GITHUB_API}/repos/${ORGANIZATION}/${repository}/${path}`;
  }

  private call(operation: string, method: string, url: string, body?: unknown): Promise<Answer> {
    return send(this.fetcher, operation, url, { method, token: this.token, accept: GITHUB_API_MEDIA_TYPE, body });
  }

  private async readList<T>(operation: string, url: string, parser: Parser<T>): Promise<T[]> {
    const entries: T[] = [];
    let page: string | null = `${url}?per_page=${PAGE_SIZE}`;
    for (let count = 0; page !== null; count += 1) {
      if (count === MAX_PAGES) {
        throw new GitHubError(operation, null);
      }
      const answer: Answer = await this.call(operation, "GET", page);
      entries.push(...parseAnswer(operation, answer, 200, list(parser, { min: 0, max: PAGE_SIZE })));
      page = answer.nextPage;
    }
    return entries;
  }

  async getPull(repository: string, number: number): Promise<LivePull> {
    const operation = `read the pull request ${repository}#${number}`;
    const answer = await this.call(operation, "GET", this.repositoryUrl(repository, `pulls/${number}`));
    const pull = parseAnswer(operation, answer, 200, pullAnswer);
    return {
      state: pull.merged ? "merged" : pull.state,
      draft: pull.draft,
      head_sha: pull.head.sha,
      head_branch: pull.head.ref,
      head_is_fork: pull.head.repo?.full_name !== `${ORGANIZATION}/${repository}`,
      base_branch: pull.base.ref,
    };
  }

  async setStatus(repository: string, sha: string, status: CommitStatus): Promise<void> {
    const operation = `set the status of ${repository} at ${sha.slice(0, 7)}`;
    const answer = await this.call(operation, "POST", this.repositoryUrl(repository, `statuses/${sha}`), {
      ...status,
      context: STATUS_CONTEXT,
    });
    parseAnswer(operation, answer, 201, withId);
  }

  async createComment(repository: string, number: number, body: string): Promise<number> {
    const operation = `create the summary comment of ${repository}#${number}`;
    const answer = await this.call(operation, "POST", this.repositoryUrl(repository, `issues/${number}/comments`), {
      body,
    });
    return parseAnswer(operation, answer, 201, withId).id;
  }

  // Gives false when GitHub does not hold the comment.
  async updateComment(repository: string, commentId: number, body: string): Promise<boolean> {
    const operation = `update the summary comment ${commentId} of ${repository}`;
    const answer = await this.call(operation, "PATCH", this.repositoryUrl(repository, `issues/comments/${commentId}`), {
      body,
    });
    if (answer.status === 404) {
      return false;
    }
    parseAnswer(operation, answer, 200, withId);
    return true;
  }

  async listReviews(repository: string, number: number): Promise<Review[]> {
    const reviews = await this.readList(
      `read the reviews of ${repository}#${number}`,
      this.repositoryUrl(repository, `pulls/${number}/reviews`),
      reviewAnswer,
    );
    return reviews.map((review) => ({
      id: review.id,
      author: review.user?.login ?? null,
      state: review.state,
      commit_id: review.commit_id,
    }));
  }

  async approve(repository: string, number: number, commitId: string, body: string): Promise<number> {
    const operation = `approve ${repository}#${number}`;
    const answer = await this.call(operation, "POST", this.repositoryUrl(repository, `pulls/${number}/reviews`), {
      commit_id: commitId,
      event: "APPROVE",
      body,
    });
    return parseAnswer(operation, answer, 200, withId).id;
  }

  async dismissReview(repository: string, number: number, reviewId: number, message: string): Promise<void> {
    const operation = `dismiss the approval ${reviewId} of ${repository}#${number}`;
    const answer = await this.call(
      operation,
      "PUT",
      this.repositoryUrl(repository, `pulls/${number}/reviews/${reviewId}/dismissals`),
      { message, event: "DISMISS" },
    );
    parseAnswer(operation, answer, 200, withId);
  }

  // True when the user can push to the repository. GitHub answers 404 for a
  // user who is not a collaborator.
  async userCanWrite(repository: string, login: string): Promise<boolean> {
    const operation = `read the permission of a user on ${repository}`;
    const answer = await this.call(
      operation,
      "GET",
      this.repositoryUrl(repository, `collaborators/${encodeURIComponent(login)}/permission`),
    );
    if (answer.status === 404) {
      return false;
    }
    return WRITE_PERMISSIONS.includes(parseAnswer(operation, answer, 200, permissionAnswer).permission);
  }

  async getTreeOfCommit(repository: string, commitSha: string): Promise<string> {
    const operation = `read the commit ${commitSha.slice(0, 7)} of ${repository}`;
    const answer = await this.call(operation, "GET", this.repositoryUrl(repository, `git/commits/${commitSha}`));
    return parseAnswer(operation, answer, 200, commitAnswer).tree.sha;
  }

  // The entries of one directory. The call is not recursive, so GitHub gives
  // the whole directory.
  async getTree(repository: string, treeSha: string): Promise<TreeEntry[]> {
    const operation = `read a directory of ${repository}`;
    const answer = await this.call(operation, "GET", this.repositoryUrl(repository, `git/trees/${treeSha}`));
    const tree = parseAnswer(operation, answer, 200, treeAnswer);
    if (tree.truncated) {
      throw new GitHubError(operation, null);
    }
    return tree.tree;
  }

  async getBlob(repository: string, blobSha: string): Promise<Uint8Array> {
    const operation = `read a file of ${repository}`;
    const answer = await this.call(operation, "GET", this.repositoryUrl(repository, `git/blobs/${blobSha}`));
    const bytes = base64Decode(parseAnswer(operation, answer, 200, blobAnswer).content);
    if (bytes === null) {
      throw new GitHubError(operation, null);
    }
    return bytes;
  }

  async createBlob(repository: string, content: Uint8Array): Promise<string> {
    const operation = `write a file of ${repository}`;
    const answer = await this.call(operation, "POST", this.repositoryUrl(repository, "git/blobs"), {
      content: base64Encode(content),
      encoding: "base64",
    });
    return parseAnswer(operation, answer, 201, withSha).sha;
  }

  async createTree(
    repository: string,
    baseTree: string,
    files: readonly { path: string; mode: string; sha: string }[],
  ): Promise<string> {
    const operation = `write the tree of a commit of ${repository}`;
    const answer = await this.call(operation, "POST", this.repositoryUrl(repository, "git/trees"), {
      base_tree: baseTree,
      tree: files.map((file) => ({ ...file, type: "blob" })),
    });
    return parseAnswer(operation, answer, 201, withSha).sha;
  }

  async createCommit(repository: string, commit: { message: string; tree: string; parent: string }): Promise<string> {
    const operation = `write a commit of ${repository}`;
    const answer = await this.call(operation, "POST", this.repositoryUrl(repository, "git/commits"), {
      message: commit.message,
      tree: commit.tree,
      parents: [commit.parent],
    });
    return parseAnswer(operation, answer, 201, withSha).sha;
  }

  // Moves a branch from the commit `from` to the commit `to`, with no force.
  // True when the branch is at `to` after the call. False when the branch is
  // on another commit than `from` and `to`: a push came first. GitHub also
  // refuses a move for other causes (a ruleset, a protection of the branch,
  // a deleted branch), and each of them is a GitHubError with the status of
  // the refusal.
  //
  // When GitHub does not answer 200, the head of the branch tells the
  // outcome, because a call whose answer is lost can move the branch. `send`
  // sends such a call again, and GitHub answers 200 to a move to the commit
  // that the branch has already. But each call can lose its answer, and a
  // call can get a refusal. A push that comes on top of `to` before the read
  // of the head hides the move, and the outcome is then false.
  async advanceBranch(repository: string, branch: string, move: { from: string; to: string }): Promise<boolean> {
    const operation = `move a branch of ${repository}`;
    const fault = await this.moveFault(operation, repository, branch, move.to);
    if (fault === null) {
      return true;
    }
    const head = await this.getBranchHead(repository, branch);
    if (head === move.to) {
      return true;
    }
    if (head !== null && head !== move.from) {
      return false;
    }
    throw fault;
  }

  // Sends the move of the branch. Gives null when GitHub answers 200, else
  // the fault: the status of the answer, or no status when each call got no
  // answer.
  private async moveFault(operation: string, repository: string, branch: string, to: string): Promise<GitHubError | null> {
    let answer: Answer;
    try {
      answer = await this.call(operation, "PATCH", this.repositoryUrl(repository, `git/refs/heads/${encodeBranch(branch)}`), {
        sha: to,
        force: false,
      });
    } catch (error) {
      if (error instanceof GitHubError) {
        return error;
      }
      throw error;
    }
    return answer.status === 200 ? null : new GitHubError(operation, answer.status, answer.isRateLimit);
  }

  // The commit of a branch; null when the repository has no such branch.
  async getBranchHead(repository: string, branch: string): Promise<string | null> {
    const operation = `read a branch of ${repository}`;
    const answer = await this.call(operation, "GET", this.repositoryUrl(repository, `git/ref/heads/${encodeBranch(branch)}`));
    if (answer.status === 404) {
      return null;
    }
    return parseAnswer(operation, answer, 200, looseObject({ object: withSha })).object.sha;
  }

  async getAuthenticatedUser(): Promise<GitHubUser> {
    const operation = "read the user who signs in";
    const answer = await this.call(operation, "GET", `${GITHUB_API}/user`);
    return parseAnswer(operation, answer, 200, userAnswer);
  }

  // True when the token can read the code of the repository. GitHub answers
  // 404 to a token that cannot see a private repository, and 403 to a token
  // whose permissions do not include its contents.
  async canReadCode(repository: string): Promise<boolean> {
    const operation = `read the newest commit of ${repository}`;
    const answer = await this.call(operation, "GET", `${this.repositoryUrl(repository, "commits")}?per_page=1`);
    if (answer.status === 200) {
      return true;
    }
    if (answer.status === 404 || (answer.status === 403 && !answer.isRateLimit)) {
      return false;
    }
    throw new GitHubError(operation, answer.status, answer.isRateLimit);
  }

  async listTeamsOfAuthenticatedUser(): Promise<Team[]> {
    const teams = await this.readList("read the teams of the user who signs in", `${GITHUB_API}/user/teams`, teamAnswer);
    return teams.map((team) => ({ slug: team.slug, organization: team.organization.login }));
  }
}

export interface AppCredentials {
  clientId: string;
  privateKey: string;
}

type PermissionLevel = "read" | "write";

// What one action of the service needs: the repositories that it touches and
// the permissions that it uses, and nothing more.
export interface TokenScope {
  repositories: readonly string[];
  permissions: Readonly<Record<string, PermissionLevel>>;
}

// Signs in as the App, finds its installation on the organization, and makes
// an installation token for the scope.
export async function installationClient(
  fetcher: HttpFetch,
  credentials: AppCredentials,
  now: Date,
  scope: TokenScope,
): Promise<GitHubClient> {
  const privateKey = await importAppPrivateKey(credentials.privateKey);
  const appToken = await signAppToken(credentials.clientId, privateKey, now);
  const findOperation = "find the installation of the App";
  const installation = parseAnswer(
    findOperation,
    await send(fetcher, findOperation, `${GITHUB_API}/orgs/${ORGANIZATION}/installation`, {
      method: "GET",
      token: appToken,
      accept: GITHUB_API_MEDIA_TYPE,
    }),
    200,
    withId,
  );
  const tokenOperation = "make an installation token of the App";
  const token = parseAnswer(
    tokenOperation,
    await send(fetcher, tokenOperation, `${GITHUB_API}/app/installations/${installation.id}/access_tokens`, {
      method: "POST",
      token: appToken,
      accept: GITHUB_API_MEDIA_TYPE,
      body: { repositories: [...new Set(scope.repositories)], permissions: scope.permissions },
    }),
    201,
    installationTokenAnswer,
  );
  return new GitHubClient(fetcher, token.token);
}

export interface OAuthExchange {
  clientId: string;
  clientSecret: string;
  code: string;
  codeVerifier: string;
  redirectUri: string;
}

// Changes the code of the OAuth callback into the token of the user. GitHub
// answers 200 with an error object, and no token, for a code that it refuses.
export async function exchangeOAuthCode(fetcher: HttpFetch, exchange: OAuthExchange): Promise<string> {
  const operation = "change the sign-in code into a token";
  const answer = await send(fetcher, operation, `${GITHUB_WEB}/login/oauth/access_token`, {
    method: "POST",
    token: null,
    accept: JSON_MEDIA_TYPE,
    body: {
      client_id: exchange.clientId,
      client_secret: exchange.clientSecret,
      code: exchange.code,
      code_verifier: exchange.codeVerifier,
      redirect_uri: exchange.redirectUri,
    },
  });
  return parseAnswer(operation, answer, 200, oauthTokenAnswer).access_token;
}

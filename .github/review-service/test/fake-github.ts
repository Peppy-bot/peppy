// A fake of GitHub in the test process. It holds pull requests, comments,
// statuses, reviews, permissions, users and Git objects, answers the calls
// of the service as GitHub does, and records each request.

import { base64Decode, base64Encode, base64UrlDecode, utf8 } from "../src/codec";
import type { HttpFetch, HttpRequest } from "../src/github";

export const BOT_LOGIN = "peppy-open-code-review[bot]";
export const INSTALLATION_ID = 4242;
const API = "https://api.github.com";
const ORGANIZATION = "Peppy-bot";

export interface RecordedRequest {
  method: string;
  url: string;
  // The path and the query of the URL.
  target: string;
  authorization: string | null;
  accept: string | null;
  text: string;
  json: unknown;
}

export interface FakePull {
  repository: string;
  number: number;
  state: "open" | "closed";
  merged: boolean;
  draft: boolean;
  // The login of the user who opened the pull request.
  author: string;
  head: string;
  headBranch: string;
  // The full name of the repository of the head branch. null for a deleted fork.
  headRepository: string | null;
  base: string;
}

export interface FakeComment {
  id: number;
  repository: string;
  number: number;
  body: string;
}

export interface FakeStatus {
  repository: string;
  sha: string;
  state: string;
  description: string;
  context: string;
  target_url: string;
}

export interface FakeReview {
  id: number;
  repository: string;
  number: number;
  login: string;
  state: string;
  commit_id: string;
  body: string;
  dismissal: string | null;
}

export interface FakeUser {
  login: string;
  id: number;
  teams: { slug: string; organization: string }[];
  // The repositories whose code a token of the user reads, or undefined for
  // each repository.
  readableRepositories?: string[];
}

interface TreeEntry {
  path: string;
  mode: string;
  type: "blob" | "tree" | "commit";
  sha: string;
}

interface FakeCommit {
  tree: string;
  parent: string | null;
  message: string;
}

export interface FileContent {
  content: string | Uint8Array;
  mode?: string;
}

interface PlannedAction {
  method: string;
  pattern: RegExp;
  action: () => Promise<void>;
}

interface PlannedFault {
  method: string;
  pattern: RegExp;
  // The status of the answer, or null for a call that gets no answer.
  status: number | null;
  remaining: number;
  // True when GitHub does the work of the call before the fault replaces its
  // answer.
  afterWork: boolean;
  // The body of the answer. GitHub answers a fault of its front end with HTML.
  body: string;
  headers: Record<string, string>;
}

function json(status: number, body: unknown, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json", ...headers } });
}

function notFound(): Response {
  return json(404, { message: "Not Found" });
}

// A hash of 40 hexadecimal characters. The same text gives the same hash, as
// the name of a Git object does.
function objectName(text: string): string {
  const parts: string[] = [];
  for (let seed = 0; seed < 5; seed += 1) {
    let hash = 0x811c9dc5 ^ (seed * 0x9e3779b1);
    for (let index = 0; index < text.length; index += 1) {
      hash = Math.imul(hash ^ text.charCodeAt(index), 0x01000193);
    }
    parts.push((hash >>> 0).toString(16).padStart(8, "0"));
  }
  return parts.join("");
}

// The Git objects of one repository.
export class FakeRepository {
  readonly blobs = new Map<string, Uint8Array>();
  readonly trees = new Map<string, TreeEntry[]>();
  readonly commits = new Map<string, FakeCommit>();
  readonly branches = new Map<string, string>();

  addBlob(content: string | Uint8Array): string {
    const bytes = typeof content === "string" ? utf8(content) : content;
    const sha = objectName(`blob ${base64Encode(bytes)}`);
    this.blobs.set(sha, bytes);
    return sha;
  }

  addTree(entries: TreeEntry[]): string {
    const sorted = [...entries].sort((first, second) => first.path.localeCompare(second.path));
    const sha = objectName(`tree ${JSON.stringify(sorted)}`);
    this.trees.set(sha, sorted);
    return sha;
  }

  // Gives the tree that has the entry at the path, in place of what the base
  // tree has there.
  treeWithEntry(baseTree: string | null, path: string[], entry: Omit<TreeEntry, "path">): string {
    const entries = baseTree === null ? [] : (this.trees.get(baseTree) ?? []);
    const [name, ...rest] = path;
    if (name === undefined) {
      throw new Error("empty path");
    }
    const others = entries.filter((candidate) => candidate.path !== name);
    if (rest.length === 0) {
      return this.addTree([...others, { ...entry, path: name }]);
    }
    const child = entries.find((candidate) => candidate.path === name && candidate.type === "tree");
    const subtree = this.treeWithEntry(child?.sha ?? null, rest, entry);
    return this.addTree([...others, { path: name, mode: "040000", type: "tree", sha: subtree }]);
  }

  addCommit(commit: FakeCommit): string {
    const sha = objectName(`commit ${JSON.stringify(commit)}`);
    this.commits.set(sha, commit);
    return sha;
  }

  // Makes a commit that changes the files on top of the parent, and gives
  // its name.
  commit(parent: string | null, files: Record<string, FileContent>, message = "change"): string {
    let tree = parent === null ? null : (this.commits.get(parent)?.tree ?? null);
    for (const [path, file] of Object.entries(files)) {
      tree = this.treeWithEntry(tree, path.split("/"), {
        mode: file.mode ?? "100644",
        type: "blob",
        sha: this.addBlob(file.content),
      });
    }
    return this.addCommit({ tree: tree ?? this.addTree([]), parent, message });
  }

  entryAt(commitSha: string, path: string): TreeEntry | null {
    let tree = this.commits.get(commitSha)?.tree;
    const names = path.split("/");
    for (const [depth, name] of names.entries()) {
      const entry = tree === undefined ? undefined : this.trees.get(tree)?.find((candidate) => candidate.path === name);
      if (entry === undefined) {
        return null;
      }
      if (depth === names.length - 1) {
        return entry;
      }
      tree = entry.sha;
    }
    return null;
  }

  textAt(commitSha: string, path: string): string | null {
    const entry = this.entryAt(commitSha, path);
    const bytes = entry === null ? undefined : this.blobs.get(entry.sha);
    return bytes === undefined ? null : new TextDecoder().decode(bytes);
  }
}

export class FakeGitHub {
  readonly requests: RecordedRequest[] = [];
  readonly pulls = new Map<string, FakePull>();
  readonly comments = new Map<number, FakeComment>();
  readonly statuses: FakeStatus[] = [];
  readonly reviews: FakeReview[] = [];
  readonly permissions = new Map<string, string>();
  readonly usersByToken = new Map<string, FakeUser>();
  readonly usersByCode = new Map<string, FakeUser>();
  readonly codeChallenges = new Map<string, string>();
  readonly installationTokens: { token: string; repositories: string[]; permissions: Record<string, string> }[] = [];
  readonly repositories = new Map<string, FakeRepository>();
  // The lists of the fake have this number of entries on one page.
  pageSize = 100;
  private readonly faults: PlannedFault[] = [];
  private readonly actions: PlannedAction[] = [];
  private nextId = 1000;

  constructor(private readonly appPublicKey: CryptoKey) {}

  readonly fetch: HttpFetch = async (url, request) => {
    const parsed = new URL(url);
    const record: RecordedRequest = {
      method: request.method,
      url,
      target: `${parsed.pathname}${parsed.search}`,
      authorization: request.headers.Authorization ?? null,
      accept: request.headers.Accept ?? null,
      text: request.body ?? "",
      json: request.body === undefined ? null : (JSON.parse(request.body) as unknown),
    };
    this.requests.push(record);
    const planned = this.actions.findIndex(
      (candidate) => candidate.method === request.method && candidate.pattern.test(record.target),
    );
    if (planned !== -1) {
      const [{ action }] = this.actions.splice(planned, 1) as [PlannedAction];
      await action();
    }
    const fault = this.faults.find(
      (candidate) => candidate.remaining > 0 && candidate.method === request.method && candidate.pattern.test(record.target),
    );
    if (fault !== undefined) {
      fault.remaining -= 1;
      if (fault.afterWork) {
        await this.answer(parsed, request, record);
      }
      if (fault.status === null) {
        throw new TypeError("Network connection lost.");
      }
      return new Response(fault.body, { status: fault.status, headers: fault.headers });
    }
    return this.answer(parsed, request, record);
  };

  private async answer(url: URL, request: HttpRequest, record: RecordedRequest): Promise<Response> {
    if (url.origin === "https://github.com") {
      return this.answerOAuth(url, record);
    }
    if (url.origin !== API) {
      throw new Error(`The service called an unknown host: ${url.origin}`);
    }
    return this.answerApi(url, request, record);
  }

  // Makes the next `times` calls that agree with the method and the pattern
  // fail with the status.
  failNext(
    method: string,
    pattern: RegExp,
    status: number,
    times = 1,
    body = '{"message":"planned fault"}',
    headers: Record<string, string> = {},
  ): void {
    this.faults.push({ method, pattern, status, remaining: times, body, headers, afterWork: false });
  }

  // Makes the next `times` calls that agree with the method and the pattern
  // get no answer, as when the connection to GitHub is lost.
  dropNext(method: string, pattern: RegExp, times = 1): void {
    this.faults.push({ method, pattern, status: null, remaining: times, body: "", headers: {}, afterWork: false });
  }

  // Makes the next `times` calls that agree with the method and the pattern
  // lose their answer after GitHub did their work: the move of a branch
  // occurs, and the service gets no answer.
  loseAnswerOfNext(method: string, pattern: RegExp, times = 1): void {
    this.faults.push({ method, pattern, status: null, remaining: times, body: "", headers: {}, afterWork: true });
  }

  // Runs the action when the next call that agrees with the method and the
  // pattern arrives, before the fake answers it. A test uses it to change the
  // store while the service waits for GitHub.
  runBefore(method: string, pattern: RegExp, action: () => Promise<void>): void {
    this.actions.push({ method, pattern, action });
  }

  repository(name: string): FakeRepository {
    const known = this.repositories.get(name);
    if (known !== undefined) {
      return known;
    }
    const created = new FakeRepository();
    this.repositories.set(name, created);
    return created;
  }

  addPull(pull: Partial<FakePull> & { repository: string; number: number; head: string }): FakePull {
    const complete: FakePull = {
      state: "open",
      merged: false,
      draft: false,
      author: "author",
      headBranch: "feat/gripper-force",
      headRepository: `${ORGANIZATION}/${pull.repository}`,
      base: pull.repository === "peppy" ? "dev" : "main",
      ...pull,
    };
    this.pulls.set(`${pull.repository}#${pull.number}`, complete);
    return complete;
  }

  pull(repository: string, number: number): FakePull {
    const pull = this.pulls.get(`${repository}#${number}`);
    if (pull === undefined) {
      throw new Error(`The fake has no pull request ${repository}#${number}`);
    }
    return pull;
  }

  addReview(review: Pick<FakeReview, "repository" | "number" | "login" | "state" | "commit_id">): FakeReview {
    const complete: FakeReview = { ...review, id: this.newId(), body: "", dismissal: null };
    this.reviews.push(complete);
    return complete;
  }

  setPermission(repository: string, login: string, permission: string): void {
    this.permissions.set(`${repository}/${login}`, permission);
  }

  // Makes a user that signs in with the code.
  addUser(code: string, user: FakeUser): void {
    this.usersByCode.set(code, user);
  }

  // Gives a token that acts for the user, as `gh auth token` gives. The fake
  // reads the teams of the user at each request, so a test changes them on
  // the object of the user.
  addUserToken(token: string, user: FakeUser): void {
    this.usersByToken.set(token, user);
  }

  commentsOf(repository: string, number: number): FakeComment[] {
    return [...this.comments.values()].filter((comment) => comment.repository === repository && comment.number === number);
  }

  standingApprovals(repository: string, number: number): FakeReview[] {
    return this.reviews.filter(
      (review) =>
        review.repository === repository && review.number === number && review.login === BOT_LOGIN && review.state === "APPROVED",
    );
  }

  // The requests that the service sent to GitHub with a token of the App or
  // of a user, without the requests that sign in as the App.
  requestsTo(method: string, pattern: RegExp): RecordedRequest[] {
    return this.requests.filter((request) => request.method === method && pattern.test(request.target));
  }

  private newId(): number {
    this.nextId += 1;
    return this.nextId;
  }

  private answerOAuth(url: URL, record: RecordedRequest): Response {
    if (url.pathname !== "/login/oauth/access_token" || record.method !== "POST") {
      return notFound();
    }
    const body = record.json as { code: string; code_verifier: string; client_id: string; client_secret: string };
    const user = this.usersByCode.get(body.code);
    if (user === undefined || body.client_id !== "oauth-client-id" || body.client_secret !== "oauth-client-secret") {
      return json(200, { error: "bad_verification_code" });
    }
    this.codeChallenges.set(body.code, body.code_verifier);
    this.usersByCode.delete(body.code);
    const token = `gho_user_${user.login}`;
    this.usersByToken.set(token, user);
    return json(200, { access_token: token, token_type: "bearer", scope: "read:org" });
  }

  private async isAppToken(authorization: string | null): Promise<boolean> {
    const [header, claims, signature] = (authorization ?? "").replace(/^Bearer /, "").split(".");
    const signatureBytes = signature === undefined ? null : base64UrlDecode(signature);
    if (header === undefined || claims === undefined || signatureBytes === null) {
      return false;
    }
    return crypto.subtle.verify("RSASSA-PKCS1-v1_5", this.appPublicKey, signatureBytes, utf8(`${header}.${claims}`));
  }

  private page<T>(url: URL, entries: T[]): Response {
    const page = Number(url.searchParams.get("page") ?? "1");
    const start = (page - 1) * this.pageSize;
    const headers: Record<string, string> = {};
    if (start + this.pageSize < entries.length) {
      const next = new URL(url);
      next.searchParams.set("page", String(page + 1));
      headers.Link = `<${next.toString()}>; rel="next"`;
    }
    return json(200, entries.slice(start, start + this.pageSize), headers);
  }

  private async answerApi(url: URL, request: HttpRequest, record: RecordedRequest): Promise<Response> {
    const { method } = request;
    const path = url.pathname;
    if (path === `/orgs/${ORGANIZATION}/installation` && method === "GET") {
      return (await this.isAppToken(record.authorization)) ? json(200, { id: INSTALLATION_ID }) : json(401, { message: "Bad credentials" });
    }
    if (path === `/app/installations/${INSTALLATION_ID}/access_tokens` && method === "POST") {
      if (!(await this.isAppToken(record.authorization))) {
        return json(401, { message: "Bad credentials" });
      }
      const body = record.json as { repositories: string[]; permissions: Record<string, string> };
      const token = `ghs_installation_${this.installationTokens.length + 1}`;
      this.installationTokens.push({ token, repositories: body.repositories, permissions: body.permissions });
      return json(201, { token });
    }
    const userToken = (record.authorization ?? "").replace(/^Bearer /, "");
    const user = this.usersByToken.get(userToken);
    if (path === "/user" && method === "GET") {
      return user === undefined ? json(401, { message: "Bad credentials" }) : json(200, { login: user.login, id: user.id });
    }
    if (path === "/user/teams" && method === "GET") {
      if (user === undefined) {
        return json(401, { message: "Bad credentials" });
      }
      return this.page(url, user.teams.map((team) => ({ slug: team.slug, organization: { login: team.organization } })));
    }
    const commitsMatch = new RegExp(`^/repos/${ORGANIZATION}/([^/]+)/commits$`).exec(path);
    if (commitsMatch !== null && method === "GET" && !this.installationTokens.some((entry) => entry.token === userToken)) {
      if (user === undefined) {
        return json(401, { message: "Bad credentials" });
      }
      const repository = commitsMatch[1] ?? "";
      const isReadable = user.readableRepositories?.includes(repository) ?? true;
      return isReadable ? json(200, [{ sha: "0".repeat(40) }]) : notFound();
    }
    const repositoryMatch = new RegExp(`^/repos/${ORGANIZATION}/([^/]+)/(.+)$`).exec(path);
    if (repositoryMatch === null || !this.installationTokens.some((entry) => entry.token === userToken)) {
      return notFound();
    }
    const [, repository = "", rest = ""] = repositoryMatch;
    return this.answerRepository(url, method, repository, rest, record);
  }

  private answerRepository(url: URL, method: string, repository: string, rest: string, record: RecordedRequest): Response {
    const body = (record.json ?? {}) as Record<string, unknown>;
    const pullMatch = /^pulls\/(\d+)$/.exec(rest);
    if (pullMatch !== null && method === "GET") {
      const pull = this.pulls.get(`${repository}#${pullMatch[1]}`);
      if (pull === undefined) {
        return notFound();
      }
      return json(200, {
        number: pull.number,
        state: pull.state,
        merged: pull.merged,
        draft: pull.draft,
        user: { login: pull.author },
        head: { sha: pull.head, ref: pull.headBranch, repo: pull.headRepository === null ? null : { full_name: pull.headRepository } },
        base: { ref: pull.base },
      });
    }
    const statusMatch = /^statuses\/([0-9a-f]{40})$/.exec(rest);
    if (statusMatch !== null && method === "POST") {
      this.statuses.push({ repository, sha: statusMatch[1] ?? "", ...(body as Omit<FakeStatus, "repository" | "sha">) });
      return json(201, { id: this.newId() });
    }
    const newCommentMatch = /^issues\/(\d+)\/comments$/.exec(rest);
    if (newCommentMatch !== null && method === "POST") {
      const comment = { id: this.newId(), repository, number: Number(newCommentMatch[1]), body: String(body.body) };
      this.comments.set(comment.id, comment);
      return json(201, { id: comment.id });
    }
    const commentMatch = /^issues\/comments\/(\d+)$/.exec(rest);
    if (commentMatch !== null && method === "PATCH") {
      const comment = this.comments.get(Number(commentMatch[1]));
      if (comment === undefined || comment.repository !== repository) {
        return notFound();
      }
      comment.body = String(body.body);
      return json(200, { id: comment.id });
    }
    const reviewsMatch = /^pulls\/(\d+)\/reviews$/.exec(rest);
    if (reviewsMatch !== null && method === "GET") {
      const reviews = this.reviews.filter((review) => review.repository === repository && review.number === Number(reviewsMatch[1]));
      return this.page(
        url,
        reviews.map((review) => ({ id: review.id, user: { login: review.login }, state: review.state, commit_id: review.commit_id })),
      );
    }
    if (reviewsMatch !== null && method === "POST") {
      const review: FakeReview = {
        id: this.newId(),
        repository,
        number: Number(reviewsMatch[1]),
        login: BOT_LOGIN,
        state: body.event === "APPROVE" ? "APPROVED" : String(body.event),
        commit_id: String(body.commit_id),
        body: String(body.body),
        dismissal: null,
      };
      this.reviews.push(review);
      return json(200, { id: review.id });
    }
    const dismissalMatch = /^pulls\/(\d+)\/reviews\/(\d+)\/dismissals$/.exec(rest);
    if (dismissalMatch !== null && method === "PUT") {
      const review = this.reviews.find((candidate) => candidate.id === Number(dismissalMatch[2]));
      if (review === undefined) {
        return notFound();
      }
      review.state = "DISMISSED";
      review.dismissal = String(body.message);
      return json(200, { id: review.id });
    }
    const permissionMatch = /^collaborators\/([^/]+)\/permission$/.exec(rest);
    if (permissionMatch !== null && method === "GET") {
      const permission = this.permissions.get(`${repository}/${decodeURIComponent(permissionMatch[1] ?? "")}`);
      return permission === undefined ? notFound() : json(200, { permission });
    }
    return this.answerGit(method, repository, rest, body);
  }

  private answerGit(method: string, repositoryName: string, rest: string, body: Record<string, unknown>): Response {
    const repository = this.repository(repositoryName);
    const commitMatch = /^git\/commits\/([0-9a-f]{40})$/.exec(rest);
    if (commitMatch !== null && method === "GET") {
      const commit = repository.commits.get(commitMatch[1] ?? "");
      return commit === undefined ? notFound() : json(200, { sha: commitMatch[1], tree: { sha: commit.tree } });
    }
    const treeMatch = /^git\/trees\/([0-9a-f]{40})$/.exec(rest);
    if (treeMatch !== null && method === "GET") {
      const tree = repository.trees.get(treeMatch[1] ?? "");
      return tree === undefined ? notFound() : json(200, { sha: treeMatch[1], tree, truncated: false });
    }
    const blobMatch = /^git\/blobs\/([0-9a-f]{40})$/.exec(rest);
    if (blobMatch !== null && method === "GET") {
      const blob = repository.blobs.get(blobMatch[1] ?? "");
      return blob === undefined ? notFound() : json(200, { content: base64Encode(blob), encoding: "base64" });
    }
    if (rest === "git/blobs" && method === "POST") {
      const bytes = base64Decode(String(body.content));
      return bytes === null ? json(422, { message: "bad content" }) : json(201, { sha: repository.addBlob(bytes) });
    }
    if (rest === "git/trees" && method === "POST") {
      let tree: string | null = String(body.base_tree);
      for (const entry of body.tree as { path: string; mode: string; type: "blob"; sha: string }[]) {
        tree = repository.treeWithEntry(tree, entry.path.split("/"), { mode: entry.mode, type: entry.type, sha: entry.sha });
      }
      return json(201, { sha: tree });
    }
    if (rest === "git/commits" && method === "POST") {
      const [parent = null] = body.parents as string[];
      return json(201, { sha: repository.addCommit({ tree: String(body.tree), parent, message: String(body.message) }) });
    }
    const readRefMatch = /^git\/ref\/heads\/(.+)$/.exec(rest);
    if (readRefMatch !== null && method === "GET") {
      const branch = decodeURIComponent(readRefMatch[1] ?? "");
      const current = repository.branches.get(branch);
      return current === undefined ? notFound() : json(200, { ref: `refs/heads/${branch}`, object: { sha: current, type: "commit" } });
    }
    const refMatch = /^git\/refs\/heads\/(.+)$/.exec(rest);
    if (refMatch !== null && method === "PATCH") {
      const branch = decodeURIComponent(refMatch[1] ?? "");
      const current = repository.branches.get(branch);
      const commit = repository.commits.get(String(body.sha));
      if (current === undefined || commit === undefined) {
        return notFound();
      }
      // GitHub answers 200 to a move to the commit that the branch has.
      const isFastForward = body.sha === current || commit.parent === current;
      if (!isFastForward || body.force !== false) {
        return json(422, { message: "Update is not a fast forward" });
      }
      repository.branches.set(branch, String(body.sha));
      for (const pull of this.pulls.values()) {
        if (pull.repository === repositoryName && pull.headBranch === branch) {
          pull.head = String(body.sha);
        }
      }
      return json(200, { ref: `refs/heads/${branch}` });
    }
    return notFound();
  }
}

// The service with a fixed clock, a fixed random source and the fake of
// GitHub, and helpers that send it requests as the report job and as a
// browser do.

import { createExecutionContext, createScheduledController } from "cloudflare:test";
import { env as testEnv } from "cloudflare:workers";
import { sessionCookie } from "../src/auth";
import { base64Encode, hexEncode, utf8 } from "../src/codec";
import { ORIGIN } from "../src/constants";
import { parseConfig, type Config, type Env } from "../src/env";
import { createService } from "../src/index";
import { keyOfBranch, keyOfPull, type SetKey } from "../src/keys";
import { WEBHOOK_PATH } from "../src/webhook";
import { FakeGitHub } from "./fake-github";

export const START_TIME = "2026-06-01T12:00:00.000Z";
export const READ_TOKEN = "read-token-of-the-tests";
export const WRITE_TOKEN = "write-token-of-the-tests";
export const WEBHOOK_SECRET = "webhook-secret-of-the-tests";
export const BRANCH = "feat/gripper-force";
export const RUN_URL = "https://github.com/Peppy-bot/peppy-superproject/actions/runs/";

const appKeyPair = (await crypto.subtle.generateKey(
  { name: "RSASSA-PKCS1-v1_5", modulusLength: 2048, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
  true,
  ["sign", "verify"],
)) as CryptoKeyPair;

function pem(label: string, der: Uint8Array): string {
  const lines = base64Encode(der).match(/.{1,64}/g) ?? [];
  return `-----BEGIN ${label}-----\n${lines.join("\n")}\n-----END ${label}-----\n`;
}

// The private key of the App of the tests, as DER of PKCS#8.
export const APP_PRIVATE_KEY_PKCS8 = new Uint8Array(
  (await crypto.subtle.exportKey("pkcs8", appKeyPair.privateKey)) as ArrayBuffer,
);
export const APP_PUBLIC_KEY = appKeyPair.publicKey;
export { pem };

export function sha(character: string): string {
  return character.repeat(40);
}

// The header `X-Hub-Signature-256` that GitHub sends with a delivery of the
// body, signed with the secret.
export async function githubSignature(body: string, secret: string): Promise<string> {
  const key = await crypto.subtle.importKey("raw", utf8(secret), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
  return `sha256=${hexEncode(new Uint8Array(await crypto.subtle.sign("HMAC", key, utf8(body))))}`;
}

export interface TestRequest {
  method?: string;
  headers?: Record<string, string>;
  body?: string;
}

export interface Harness {
  github: FakeGitHub;
  env: Env;
  config: Config;
  clock: { now: Date };
  fetch(path: string, init?: TestRequest): Promise<Response>;
  // Sends a request with the session cookie of the user.
  browse(user: { login: string; id: number }, path: string, init?: TestRequest): Promise<Response>;
  // Sends a form as a page of the site does.
  submit(user: { login: string; id: number }, path: string, form: [string, string][]): Promise<Response>;
  api(method: string, path: string, token: string | null, body?: unknown): Promise<Response>;
  postRound(body: unknown): Promise<Response>;
  postFailed(body: unknown): Promise<Response>;
  // Sends an event of the App as GitHub does, signed with the webhook secret.
  deliver(event: string, payload: unknown): Promise<Response>;
  runSchedule(scheduledTime: string): Promise<void>;
}

export function createHarness(): Harness {
  const github = new FakeGitHub(APP_PUBLIC_KEY);
  const clock = { now: new Date(START_TIME) };
  let randomCounter = 0;
  const service = createService({
    now: () => new Date(clock.now),
    // Each call gives other bytes, and the same calls give the same bytes.
    randomBytes: (length) => {
      randomCounter += 1;
      return Uint8Array.from({ length }, (_, index) => Math.floor(randomCounter / 32 ** (index % 6)) % 256);
    },
    fetch: github.fetch,
  });
  const env: Env = {
    DB: testEnv.DB,
    GITHUB_OAUTH_CLIENT_ID: "oauth-client-id",
    GITHUB_OAUTH_CLIENT_SECRET: "oauth-client-secret",
    SESSION_SIGNING_KEY: "session-signing-key-of-the-tests",
    GITHUB_APP_CLIENT_ID: "Iv23appclientid",
    GITHUB_APP_PRIVATE_KEY: pem("PRIVATE KEY", APP_PRIVATE_KEY_PKCS8),
    GITHUB_APP_WEBHOOK_SECRET: WEBHOOK_SECRET,
    REVIEW_SERVICE_READ_TOKEN: READ_TOKEN,
    REVIEW_SERVICE_WRITE_TOKEN: WRITE_TOKEN,
  };
  const config = parseConfig(env);
  if (config === null) {
    throw new Error("The environment of the tests has no configuration.");
  }
  const fetch = async (path: string, init?: TestRequest): Promise<Response> => {
    if (service.fetch === undefined) {
      throw new Error("The service has no fetch handler.");
    }
    const request = new Request<unknown, IncomingRequestCfProperties>(`${ORIGIN}${path}`, { redirect: "manual", ...init });
    return service.fetch(request, env, createExecutionContext());
  };
  const browse: Harness["browse"] = async (user, path, init) => {
    const session = { login: user.login, user_id: user.id, teams: ["peppy-devs"], exp: clock.now.getTime() / 1000 + 3600 };
    const cookie = (await sessionCookie(session, config)).split(";")[0] ?? "";
    return fetch(path, { ...init, headers: { ...init?.headers, Cookie: cookie } });
  };
  const api: Harness["api"] = (method, path, token, body) =>
    fetch(path, {
      method,
      headers: {
        ...(token === null ? {} : { Authorization: `Bearer ${token}` }),
        ...(body === undefined ? {} : { "Content-Type": "application/json" }),
      },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    });
  return {
    github,
    env,
    config,
    clock,
    fetch,
    browse,
    submit: (user, path, form) =>
      browse(user, path, {
        method: "POST",
        headers: { Origin: ORIGIN, "Content-Type": "application/x-www-form-urlencoded" },
        body: new URLSearchParams(form).toString(),
      }),
    api,
    postRound: (body) => api("POST", "/api/rounds", WRITE_TOKEN, body),
    postFailed: (body) => api("POST", "/api/rounds/failed", WRITE_TOKEN, body),
    deliver: async (event, payload) => {
      const body = JSON.stringify(payload);
      return fetch(WEBHOOK_PATH, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "X-GitHub-Event": event,
          "X-Hub-Signature-256": await githubSignature(body, WEBHOOK_SECRET),
        },
        body,
      });
    },
    runSchedule: async (scheduledTime) => {
      if (service.scheduled === undefined) {
        throw new Error("The service has no scheduled handler.");
      }
      const controller = createScheduledController({ scheduledTime: new Date(scheduledTime), cron: "0 3 * * *" });
      await service.scheduled(controller, env, createExecutionContext());
    },
  };
}

export async function resetStore(): Promise<void> {
  await testEnv.DB.prepare("DELETE FROM sets").run();
}

export const SET_KEY: SetKey = await keyOfBranch(BRANCH);

export interface PullInput {
  repository: string;
  number: number;
  head: string;
  base_branch?: string;
  draft?: boolean;
  status?: { state: "success" | "failure"; description: string };
  reviewed?: boolean;
  warnings?: { place: string; kind: string; message: string }[];
}

export function reportedPull(pull: PullInput): Record<string, unknown> {
  return {
    base_branch: pull.repository === "peppy" ? "dev" : "main",
    draft: false,
    status: { state: "success", description: "The review of this head is complete." },
    reviewed: true,
    warnings: [],
    ...pull,
  };
}

export interface FindingInput {
  repository: string;
  number: number;
  path?: string;
  start_line?: number;
  end_line?: number;
  severity?: string;
  category?: string;
  title?: string;
  body?: string;
  suggestion?: { lines: string[] } | null;
  excerpt?: { start_line: number; lines: string[] } | null;
}

export function reportedFinding(finding: FindingInput): Record<string, unknown> {
  return {
    path: "src/a.rs",
    start_line: 2,
    end_line: 3,
    severity: "high",
    category: "bug",
    title: "Short title",
    body: "Text of the finding.",
    suggestion: null,
    excerpt: null,
    ...finding,
  };
}

export interface RoundInput {
  run?: number;
  attempt?: number;
  pulls: PullInput[];
  findings?: FindingInput[];
  verdicts?: { id: string; verdict: "addressed" | "open" }[];
  kept_from_round?: number | null;
}

// The body of a report of a round of the set on the branch of the tests.
export function setRound(round: RoundInput): Record<string, unknown> {
  const run = round.run ?? 100;
  return {
    key: SET_KEY,
    kind: "set",
    branch: BRANCH,
    run: { id: run, attempt: round.attempt ?? 1, url: `${RUN_URL}${run}` },
    model: "claude-opus-5-5",
    kept_from_round: round.kept_from_round ?? null,
    pulls: round.pulls.map(reportedPull),
    verdicts: round.verdicts ?? [],
    findings: (round.findings ?? []).map(reportedFinding),
  };
}

// The body of a report of a round of a pull request alone.
export function pullRound(round: RoundInput): Record<string, unknown> {
  const [pull] = round.pulls;
  if (pull === undefined) {
    throw new Error("A round of a pull request alone needs one pull request.");
  }
  return { ...setRound(round), key: keyOfPull(pull.repository, pull.number), kind: "pull", branch: null };
}

export function failedReport(report: { run?: number; attempt?: number; pulls: { repository: string; number: number }[] }): Record<string, unknown> {
  const run = report.run ?? 200;
  return {
    key: SET_KEY,
    kind: "set",
    branch: BRANCH,
    run: { id: run, attempt: report.attempt ?? 1, url: `${RUN_URL}${run}` },
    error: "The Claude login is at its usage limit.",
    pulls: report.pulls,
  };
}

export interface ContextAnswer {
  key: string;
  round: number;
  status: string | null;
  pulls: { repository: string; number: number; head: string; base_branch: string; status: string; reviewed: boolean }[];
  findings: { id: string; state: string; repository: string; number: number; title: string; mark_reason: string | null }[];
}

export async function readContext(harness: Harness, key: string = SET_KEY): Promise<ContextAnswer> {
  const response = await harness.api("GET", `/api/sets/${key}/context`, READ_TOKEN);
  return (await response.json()) as ContextAnswer;
}

export const WRITER = { login: "writer", id: 501 };
export const READER = { login: "reader", id: 502 };

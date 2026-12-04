// The bindings of the Worker, and the configuration that the service reads
// from them once for each request.

import type { RandomBytes } from "./crypto";
import type { AppCredentials, HttpFetch } from "./github";

// The D1 binding and the secrets of the Worker. A secret that is not set on
// the Worker is absent here.
export interface Env {
  DB: D1Database;
  GITHUB_OAUTH_CLIENT_ID?: string;
  GITHUB_OAUTH_CLIENT_SECRET?: string;
  SESSION_SIGNING_KEY?: string;
  GITHUB_APP_CLIENT_ID?: string;
  GITHUB_APP_PRIVATE_KEY?: string;
  GITHUB_APP_WEBHOOK_SECRET?: string;
  REVIEW_SERVICE_READ_TOKEN?: string;
  REVIEW_SERVICE_WRITE_TOKEN?: string;
}

export const SECRET_NAMES = [
  "GITHUB_OAUTH_CLIENT_ID",
  "GITHUB_OAUTH_CLIENT_SECRET",
  "SESSION_SIGNING_KEY",
  "GITHUB_APP_CLIENT_ID",
  "GITHUB_APP_PRIVATE_KEY",
  "GITHUB_APP_WEBHOOK_SECRET",
  "REVIEW_SERVICE_READ_TOKEN",
  "REVIEW_SERVICE_WRITE_TOKEN",
] as const satisfies readonly (keyof Env)[];

export interface Config {
  oauth: { clientId: string; clientSecret: string };
  sessionSigningKey: string;
  app: AppCredentials;
  // The secret with which GitHub signs each delivery of the events of the App.
  webhookSecret: string;
  readToken: string;
  writeToken: string;
}

function readSecret(env: Env, name: (typeof SECRET_NAMES)[number]): string | null {
  const value = env[name];
  return typeof value === "string" && value !== "" ? value : null;
}

// Gives the configuration, or null when a secret is absent or empty. An
// empty secret must never compare as equal to an empty token of a request.
export function parseConfig(env: Env): Config | null {
  const oauthClientId = readSecret(env, "GITHUB_OAUTH_CLIENT_ID");
  const oauthClientSecret = readSecret(env, "GITHUB_OAUTH_CLIENT_SECRET");
  const sessionSigningKey = readSecret(env, "SESSION_SIGNING_KEY");
  const appClientId = readSecret(env, "GITHUB_APP_CLIENT_ID");
  const appPrivateKey = readSecret(env, "GITHUB_APP_PRIVATE_KEY");
  const webhookSecret = readSecret(env, "GITHUB_APP_WEBHOOK_SECRET");
  const readToken = readSecret(env, "REVIEW_SERVICE_READ_TOKEN");
  const writeToken = readSecret(env, "REVIEW_SERVICE_WRITE_TOKEN");
  if (
    oauthClientId === null ||
    oauthClientSecret === null ||
    sessionSigningKey === null ||
    appClientId === null ||
    appPrivateKey === null ||
    webhookSecret === null ||
    readToken === null ||
    writeToken === null
  ) {
    return null;
  }
  return {
    oauth: { clientId: oauthClientId, clientSecret: oauthClientSecret },
    sessionSigningKey,
    app: { clientId: appClientId, privateKey: appPrivateKey },
    webhookSecret,
    readToken,
    writeToken,
  };
}

// What the service takes from the outside world. A test gives a fixed clock,
// a fixed random source and a fake of GitHub.
export interface Dependencies {
  now: () => Date;
  randomBytes: RandomBytes;
  fetch: HttpFetch;
}

// What a handler needs to do its work.
export interface Context {
  db: D1Database;
  config: Config;
  dependencies: Dependencies;
  // Keeps the Worker alive until the work ends, also after the answer is
  // sent and when the browser closes the connection.
  waitUntil: (work: Promise<unknown>) => void;
}

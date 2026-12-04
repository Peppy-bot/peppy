// The read-only API tokens of the users: their form, their hash and their
// store. A user makes a token on the page /tokens, and the read-only API
// (src/read-api.ts) takes it as `Authorization: Bearer <token>`. The service
// keeps the SHA-256 hash of a token, never the token, and shows the token
// one time, when the user makes it.

import { hexEncode, utf8 } from "./codec";
import { API_TOKEN_LIFETIME_DAYS, MAX_API_TOKENS_PER_USER } from "./constants";
import { randomToken, type RandomBytes } from "./crypto";

const TOKEN_PREFIX = "ocr_";
// The prefix, then 32 random bytes in base64url with no padding.
const TOKEN_PATTERN = /^ocr_[A-Za-z0-9_-]{43}$/;
const MILLISECONDS_PER_DAY = 24 * 60 * 60 * 1000;

export type ApiToken = string & { readonly __brand: "ApiToken" };

export function newApiToken(randomBytes: RandomBytes): ApiToken {
  return `${TOKEN_PREFIX}${randomToken(randomBytes)}` as ApiToken;
}

// The token, or null for a text that is not in the form of a token. A text
// of another form gets no query of the store.
export function parseApiToken(text: string | null): ApiToken | null {
  return text !== null && TOKEN_PATTERN.test(text) ? (text as ApiToken) : null;
}

async function hashOf(token: ApiToken): Promise<string> {
  return hexEncode(new Uint8Array(await crypto.subtle.digest("SHA-256", utf8(token))));
}

export function apiTokenExpiry(createdAt: Date): string {
  return new Date(createdAt.getTime() + API_TOKEN_LIFETIME_DAYS * MILLISECONDS_PER_DAY).toISOString();
}

// A token as its page shows it, with no hash.
export interface ApiTokenRow {
  id: number;
  user_id: number;
  login: string;
  name: string;
  created_at: string;
  expires_at: string;
  last_used_at: string | null;
  revoked_at: string | null;
}

export type ApiTokenState = "active" | "revoked" | "expired";

export function apiTokenState(token: ApiTokenRow, now: Date): ApiTokenState {
  if (token.revoked_at !== null) {
    return "revoked";
  }
  return token.expires_at > now.toISOString() ? "active" : "expired";
}

// The owner of a token that a request named.
export interface TokenOwner {
  token_id: number;
  user_id: number;
  login: string;
}

// Stores a new token of the user. Gives false, with no change, when the user
// already has the largest number of active tokens. The count and the insert
// are one statement, so two requests at the same time cannot pass the limit.
export async function storeApiToken(
  db: D1Database,
  input: { user: { id: number; login: string }; name: string; token: ApiToken; now: Date },
): Promise<boolean> {
  const now = input.now.toISOString();
  const result = await db
    .prepare(
      `INSERT INTO api_tokens (user_id, login, name, token_hash, created_at, expires_at)
       SELECT ?1, ?2, ?3, ?4, ?5, ?6
       WHERE (SELECT COUNT(*) FROM api_tokens WHERE user_id = ?1 AND revoked_at IS NULL AND expires_at > ?5) < ?7`,
    )
    .bind(
      input.user.id,
      input.user.login,
      input.name,
      await hashOf(input.token),
      now,
      apiTokenExpiry(input.now),
      MAX_API_TOKENS_PER_USER,
    )
    .run();
  return result.meta.changes === 1;
}

// The tokens of the user, the newest first.
export async function listApiTokens(db: D1Database, userId: number): Promise<ApiTokenRow[]> {
  const { results } = await db
    .prepare(
      `SELECT id, user_id, login, name, created_at, expires_at, last_used_at, revoked_at FROM api_tokens
       WHERE user_id = ?1 ORDER BY created_at DESC, id DESC`,
    )
    .bind(userId)
    .all<ApiTokenRow>();
  return results;
}

// Revokes a token of the user. Gives false, with no change, when the user
// has no such token or the token is already revoked.
export async function revokeApiToken(
  db: D1Database,
  input: { userId: number; tokenId: number; now: Date },
): Promise<boolean> {
  const result = await db
    .prepare("UPDATE api_tokens SET revoked_at = ?3 WHERE id = ?1 AND user_id = ?2 AND revoked_at IS NULL")
    .bind(input.tokenId, input.userId, input.now.toISOString())
    .run();
  return result.meta.changes === 1;
}

// The owner of the token when the token is not revoked and not expired, else
// null.
export async function readActiveTokenOwner(db: D1Database, token: ApiToken, now: Date): Promise<TokenOwner | null> {
  return db
    .prepare(
      `SELECT id AS token_id, user_id, login FROM api_tokens
       WHERE token_hash = ?1 AND revoked_at IS NULL AND expires_at > ?2`,
    )
    .bind(await hashOf(token), now.toISOString())
    .first<TokenOwner>();
}

export async function recordApiTokenUse(db: D1Database, tokenId: number, now: Date): Promise<void> {
  await db.prepare("UPDATE api_tokens SET last_used_at = ?2 WHERE id = ?1").bind(tokenId, now.toISOString()).run();
}

// Deletes each token that expired before the time, revoked or not. Gives the
// number of the deleted tokens.
export async function deleteExpiredApiTokens(db: D1Database, now: Date): Promise<number> {
  const result = await db.prepare("DELETE FROM api_tokens WHERE expires_at <= ?1").bind(now.toISOString()).run();
  return result.meta.changes;
}

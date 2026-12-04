// The cryptography of the service: constant-time comparison, signed cookie
// values, random identifiers, and the JSON Web Token of the GitHub App.

import { base64Decode, base64UrlDecode, base64UrlEncode, hexDecode, utf8 } from "./codec";

export type RandomBytes = (length: number) => Uint8Array;

async function sha256(text: string): Promise<ArrayBuffer> {
  return crypto.subtle.digest("SHA-256", utf8(text));
}

// Compares two secrets in constant time. The digests have one length, so the
// comparison does not show the length of the expected secret.
export async function secretsAreEqual(given: string, expected: string): Promise<boolean> {
  const [givenDigest, expectedDigest] = await Promise.all([sha256(given), sha256(expected)]);
  return crypto.subtle.timingSafeEqual(givenDigest, expectedDigest);
}

const HMAC = { name: "HMAC", hash: "SHA-256" } as const;

async function hmacKey(secret: string, usage: "sign" | "verify"): Promise<CryptoKey> {
  return crypto.subtle.importKey("raw", utf8(secret), HMAC, false, [usage]);
}

// Gives `<payload>.<signature>`, both base64url, for a JSON payload.
export async function signValue(payload: unknown, secret: string): Promise<string> {
  const encoded = base64UrlEncode(utf8(JSON.stringify(payload)));
  const signature = await crypto.subtle.sign(HMAC, await hmacKey(secret, "sign"), utf8(encoded));
  return `${encoded}.${base64UrlEncode(new Uint8Array(signature))}`;
}

// Gives the JSON payload of a signed value, or null when the signature is
// not the signature of the secret.
export async function readSignedValue(value: string, secret: string): Promise<unknown> {
  const [encoded, encodedSignature, ...rest] = value.split(".");
  if (encoded === undefined || encodedSignature === undefined || rest.length > 0) {
    return null;
  }
  const signature = base64UrlDecode(encodedSignature);
  const payload = base64UrlDecode(encoded);
  if (signature === null || payload === null) {
    return null;
  }
  const isSigned = await crypto.subtle.verify(HMAC, await hmacKey(secret, "verify"), signature, utf8(encoded));
  if (!isSigned) {
    return null;
  }
  try {
    return JSON.parse(new TextDecoder().decode(payload)) as unknown;
  } catch {
    return null;
  }
}

const GITHUB_SIGNATURE_PREFIX = "sha256=";

// True when the header `X-Hub-Signature-256` of a delivery of GitHub is the
// HMAC-SHA256 of the body with the webhook secret. The comparison is in
// constant time.
export async function isGitHubSignature(body: Uint8Array, header: string | null, secret: string): Promise<boolean> {
  if (header === null || !header.startsWith(GITHUB_SIGNATURE_PREFIX)) {
    return false;
  }
  const signature = hexDecode(header.slice(GITHUB_SIGNATURE_PREFIX.length));
  if (signature === null) {
    return false;
  }
  return crypto.subtle.verify(HMAC, await hmacKey(secret, "verify"), signature, body);
}

export function randomToken(randomBytes: RandomBytes): string {
  return base64UrlEncode(randomBytes(32));
}

const BASE32_ALPHABET = "abcdefghijklmnopqrstuvwxyz234567";
const FINDING_ID_LENGTH = 20;
export const FINDING_ID_PATTERN = /^f_[a-z2-7]{20}$/;

// An identifier of 100 random bits, in characters that are safe in a URL.
export function newFindingId(randomBytes: RandomBytes): string {
  const characters = Array.from(randomBytes(FINDING_ID_LENGTH), (byte) => BASE32_ALPHABET[byte & 31]);
  return `f_${characters.join("")}`;
}

export async function pkceChallenge(verifier: string): Promise<string> {
  return base64UrlEncode(new Uint8Array(await sha256(verifier)));
}

// DER: the length of a value, in the short form or the long form.
function derLength(length: number): number[] {
  if (length < 0x80) {
    return [length];
  }
  const bytes: number[] = [];
  for (let rest = length; rest > 0; rest >>= 8) {
    bytes.unshift(rest & 0xff);
  }
  return [0x80 | bytes.length, ...bytes];
}

function derValue(tag: number, content: readonly number[] | Uint8Array): number[] {
  return [tag, ...derLength(content.length), ...content];
}

// Wraps an RSA private key of PKCS#1 in the PrivateKeyInfo of PKCS#8, which
// is the one form that WebCrypto imports.
function pkcs8OfPkcs1(pkcs1: Uint8Array): Uint8Array {
  const version = derValue(0x02, [0x00]);
  const rsaEncryption = derValue(0x06, [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01]);
  const algorithm = derValue(0x30, [...rsaEncryption, ...derValue(0x05, [])]);
  const privateKey = derValue(0x04, pkcs1);
  return Uint8Array.from(derValue(0x30, [...version, ...algorithm, ...privateKey]));
}

const PEM_PATTERN = /^\s*-----BEGIN (RSA PRIVATE KEY|PRIVATE KEY)-----([A-Za-z0-9+/=\s]+)-----END \1-----\s*$/;

export class PrivateKeyError extends Error {
  constructor() {
    super("The private key of the App is not a PEM of PKCS#1 or PKCS#8.");
    this.name = "PrivateKeyError";
  }
}

// Imports the private key of the App. GitHub gives a PEM of PKCS#1
// (`BEGIN RSA PRIVATE KEY`). A PEM of PKCS#8 (`BEGIN PRIVATE KEY`) is also
// accepted.
export async function importAppPrivateKey(pem: string): Promise<CryptoKey> {
  const match = PEM_PATTERN.exec(pem);
  const der = match?.[2] === undefined ? null : base64Decode(match[2]);
  if (match === null || der === null) {
    throw new PrivateKeyError();
  }
  const pkcs8 = match[1] === "RSA PRIVATE KEY" ? pkcs8OfPkcs1(der) : der;
  try {
    return await crypto.subtle.importKey("pkcs8", pkcs8, { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" }, false, [
      "sign",
    ]);
  } catch {
    throw new PrivateKeyError();
  }
}

// GitHub accepts a token of the App for 10 minutes at most. The token starts
// 60 seconds in the past, so that a small difference of the clocks does not
// refuse it.
const APP_TOKEN_BACKDATE_SECONDS = 60;
const APP_TOKEN_LIFETIME_SECONDS = 9 * 60;

export async function signAppToken(clientId: string, privateKey: CryptoKey, now: Date): Promise<string> {
  const issuedAt = Math.floor(now.getTime() / 1000) - APP_TOKEN_BACKDATE_SECONDS;
  const header = base64UrlEncode(utf8(JSON.stringify({ alg: "RS256", typ: "JWT" })));
  const claims = base64UrlEncode(
    utf8(JSON.stringify({ iss: clientId, iat: issuedAt, exp: issuedAt + APP_TOKEN_LIFETIME_SECONDS })),
  );
  const signed = `${header}.${claims}`;
  const signature = await crypto.subtle.sign("RSASSA-PKCS1-v1_5", privateKey, utf8(signed));
  return `${signed}.${base64UrlEncode(new Uint8Array(signature))}`;
}

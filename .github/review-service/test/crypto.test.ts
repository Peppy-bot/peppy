import { describe, expect, it } from "vitest";
import { base64UrlDecode, utf8 } from "../src/codec";
import {
  FINDING_ID_PATTERN,
  PrivateKeyError,
  importAppPrivateKey,
  isGitHubSignature,
  newFindingId,
  readSignedValue,
  secretsAreEqual,
  signAppToken,
  signValue,
} from "../src/crypto";
import { APP_PRIVATE_KEY_PKCS8, APP_PUBLIC_KEY, pem } from "./harness";

// Reads the header of one DER value and gives the place of its content.
function derContent(der: Uint8Array, offset: number): { start: number; end: number } {
  const first = der[offset + 1] ?? 0;
  if (first < 0x80) {
    return { start: offset + 2, end: offset + 2 + first };
  }
  const lengthBytes = first & 0x7f;
  let length = 0;
  for (let index = 0; index < lengthBytes; index += 1) {
    length = length * 256 + (der[offset + 2 + index] ?? 0);
  }
  return { start: offset + 2 + lengthBytes, end: offset + 2 + lengthBytes + length };
}

// The RSA key of PKCS#1 that a PrivateKeyInfo of PKCS#8 holds: the content
// of the third value of its sequence.
function pkcs1OfPkcs8(pkcs8: Uint8Array): Uint8Array {
  const sequence = derContent(pkcs8, 0);
  const version = derContent(pkcs8, sequence.start);
  const algorithm = derContent(pkcs8, version.end);
  const privateKey = derContent(pkcs8, algorithm.end);
  return pkcs8.slice(privateKey.start, privateKey.end);
}

async function verifiesWithAppKey(token: string): Promise<boolean> {
  const [header = "", claims = "", signature = ""] = token.split(".");
  const signatureBytes = base64UrlDecode(signature) ?? new Uint8Array();
  return crypto.subtle.verify("RSASSA-PKCS1-v1_5", APP_PUBLIC_KEY, signatureBytes, utf8(`${header}.${claims}`));
}

function decodePart(part: string): unknown {
  return JSON.parse(new TextDecoder().decode(base64UrlDecode(part) ?? new Uint8Array()));
}

describe("the token of the App", () => {
  const now = new Date("2026-06-01T12:00:00.000Z");

  it("is an RS256 token of the client identifier that GitHub accepts for less than 10 minutes", async () => {
    const key = await importAppPrivateKey(pem("PRIVATE KEY", APP_PRIVATE_KEY_PKCS8));

    const token = await signAppToken("Iv23appclientid", key, now);

    const [header = "", claims = ""] = token.split(".");
    expect(decodePart(header)).toEqual({ alg: "RS256", typ: "JWT" });
    expect(decodePart(claims)).toEqual({ iss: "Iv23appclientid", iat: 1780315140, exp: 1780315680 });
    expect(await verifiesWithAppKey(token)).toBe(true);
  });

  it("is signed with a key of PKCS#1, the form that GitHub gives", async () => {
    const pkcs1 = pem("RSA PRIVATE KEY", pkcs1OfPkcs8(APP_PRIVATE_KEY_PKCS8));

    const token = await signAppToken("client", await importAppPrivateKey(pkcs1), now);

    expect(pkcs1).toContain("-----BEGIN RSA PRIVATE KEY-----");
    expect(await verifiesWithAppKey(token)).toBe(true);
  });

  it("is signed with a key whose lines have other line ends", async () => {
    const windowsPem = pem("PRIVATE KEY", APP_PRIVATE_KEY_PKCS8).replace(/\n/g, "\r\n");

    expect(await verifiesWithAppKey(await signAppToken("client", await importAppPrivateKey(windowsPem), now))).toBe(true);
  });

  it.each([
    ["a text that is not a PEM", "not a key"],
    ["a PEM of another type", "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----"],
    ["a PEM whose ends differ", "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----"],
    ["a PEM that holds no key", "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----"],
    ["an empty text", ""],
  ])("refuses %s", async (_name, text) => {
    await expect(importAppPrivateKey(text)).rejects.toBeInstanceOf(PrivateKeyError);
  });
});

describe("a signed value", () => {
  it("gives its payload back with the key that signed it", async () => {
    const value = await signValue({ login: "writer", exp: 5 }, "key");

    expect(await readSignedValue(value, "key")).toEqual({ login: "writer", exp: 5 });
    expect(value).toMatch(/^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]{43}$/);
  });

  it("gives nothing with another key, with a changed payload or with a changed signature", async () => {
    const value = await signValue({ login: "writer" }, "key");
    const [payload = "", signature = ""] = value.split(".");
    const otherPayload = (await signValue({ login: "admin" }, "other")).split(".")[0] ?? "";

    expect(await readSignedValue(value, "other")).toBeNull();
    expect(await readSignedValue(`${otherPayload}.${signature}`, "key")).toBeNull();
    expect(await readSignedValue(`${payload}.${signature.slice(0, -2)}AA`, "key")).toBeNull();
    expect(await readSignedValue(`${payload}.`, "key")).toBeNull();
    expect(await readSignedValue(payload, "key")).toBeNull();
    expect(await readSignedValue(`${value}.x`, "key")).toBeNull();
    expect(await readSignedValue("!!.!!", "key")).toBeNull();
  });
});

describe("the comparison of secrets", () => {
  it("is true for the same text alone", async () => {
    expect(await secretsAreEqual("token", "token")).toBe(true);
    expect(await secretsAreEqual("token", "token2")).toBe(false);
    expect(await secretsAreEqual("", "token")).toBe(false);
    expect(await secretsAreEqual("tokeN", "token")).toBe(false);
  });
});

describe("the signature of a delivery of GitHub", () => {
  // The example of the GitHub documentation, "Validating webhook deliveries".
  const SECRET = "It's a Secret to Everybody";
  const BODY = utf8("Hello, World!");
  const SIGNATURE = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";

  it("takes the HMAC-SHA256 of the body with the secret, in lower-case hexadecimal", async () => {
    expect(await isGitHubSignature(BODY, SIGNATURE, SECRET)).toBe(true);
  });

  it("refuses another body, another secret, and a header of another form", async () => {
    const refused = await Promise.all([
      isGitHubSignature(utf8("Hello, World?"), SIGNATURE, SECRET),
      isGitHubSignature(BODY, SIGNATURE, "another secret"),
      isGitHubSignature(BODY, null, SECRET),
      isGitHubSignature(BODY, SIGNATURE.slice("sha256=".length), SECRET),
      isGitHubSignature(BODY, SIGNATURE.toUpperCase(), SECRET),
      isGitHubSignature(BODY, SIGNATURE.slice(0, -1), SECRET),
      isGitHubSignature(BODY, `${SIGNATURE.slice(0, -1)}g`, SECRET),
      isGitHubSignature(BODY, "sha256=", SECRET),
    ]);

    expect(refused).toEqual(refused.map(() => false));
  });
});

describe("the identifier of a finding", () => {
  it("has 20 base32 characters from the random source", () => {
    const zeros = newFindingId((length) => new Uint8Array(length));
    const counted = newFindingId((length) => Uint8Array.from({ length }, (_, index) => index + 250));

    expect(zeros).toBe("f_aaaaaaaaaaaaaaaaaaaa");
    expect(counted).toBe("f_234567abcdefghijklmn");
    expect(FINDING_ID_PATTERN.test(counted)).toBe(true);
  });

  it("asks the random source for 20 bytes", () => {
    const lengths: number[] = [];

    newFindingId((length) => {
      lengths.push(length);
      return new Uint8Array(length);
    });

    expect(lengths).toEqual([20]);
  });
});

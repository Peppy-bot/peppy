// Text and byte conversions that more than one module uses.

const encoder = new TextEncoder();

export function utf8(text: string): Uint8Array {
  return encoder.encode(text);
}

export function utf8ByteLength(text: string): number {
  return utf8(text).byteLength;
}

// Decodes strict UTF-8. Returns null for bytes that are not UTF-8.
export function decodeUtf8(bytes: Uint8Array): string | null {
  try {
    return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(bytes);
  } catch {
    return null;
  }
}

export function base64Encode(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) {
    binary += String.fromCharCode(byte);
  }
  return btoa(binary);
}

// Returns null for text that is not base64. GitHub puts line feeds in the
// base64 text of a blob, so white space is removed first.
export function base64Decode(text: string): Uint8Array | null {
  try {
    const binary = atob(text.replace(/\s+/g, ""));
    return Uint8Array.from(binary, (character) => character.charCodeAt(0));
  } catch {
    return null;
  }
}

export function base64UrlEncode(bytes: Uint8Array): string {
  return base64Encode(bytes).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function base64UrlDecode(text: string): Uint8Array | null {
  if (!/^[A-Za-z0-9_-]*$/.test(text)) {
    return null;
  }
  return base64Decode(text.replace(/-/g, "+").replace(/_/g, "/"));
}

export function hexEncode(bytes: Uint8Array): string {
  return Array.from(bytes, (byte) => byte.toString(16).padStart(2, "0")).join("");
}

// Returns null for text that is not lower-case hexadecimal of whole bytes.
export function hexDecode(text: string): Uint8Array | null {
  if (!/^(?:[0-9a-f]{2})*$/.test(text)) {
    return null;
  }
  return Uint8Array.from(text.match(/../g) ?? [], (pair) => Number.parseInt(pair, 16));
}

// The number of Unicode characters of a text. The limits of the contract
// count characters, and the review job counts them the same way.
export function characterCount(text: string): number {
  let count = 0;
  for (const _character of text) {
    count += 1;
  }
  return count;
}

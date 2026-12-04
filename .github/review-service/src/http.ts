// The HTTP pieces that the CI endpoints and the pages share.

import { decodeUtf8 } from "./codec";

export const CONTENT_SECURITY_POLICY = "default-src 'self'; base-uri 'none'; frame-ancestors 'none'";

const SECURITY_HEADERS: Readonly<Record<string, string>> = {
  "Content-Security-Policy": CONTENT_SECURITY_POLICY,
  "X-Content-Type-Options": "nosniff",
  "X-Frame-Options": "DENY",
  // `same-origin` keeps the address of a review away from other sites, and
  // lets a form of the site send its `Origin`.
  "Referrer-Policy": "same-origin",
  "Strict-Transport-Security": "max-age=31536000",
};

// Gives the response with the security headers of the service. A response
// that sets no cache rule is not stored.
export function withSecurityHeaders(response: Response): Response {
  const secured = new Response(response.body, response);
  for (const [name, value] of Object.entries(SECURITY_HEADERS)) {
    secured.headers.set(name, value);
  }
  if (!secured.headers.has("Cache-Control")) {
    secured.headers.set("Cache-Control", "no-store");
  }
  return secured;
}

// The log of a fault holds the type of the fault alone, because the text of
// a fault can hold a part of a request body.
export function logFault(place: string, error: unknown): void {
  console.error(`fault in ${place}: ${error instanceof Error ? error.name : typeof error}`);
}

export function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json; charset=utf-8" },
  });
}

export function errorResponse(status: number, error: string): Response {
  return jsonResponse(status, { error });
}

export function unauthorized(): Response {
  return new Response(null, { status: 401, headers: { "WWW-Authenticate": "Bearer" } });
}

// The token of the header `Authorization: Bearer <token>`, or null.
export function bearerTokenOf(request: Request): string | null {
  return /^Bearer (.+)$/.exec(request.headers.get("Authorization") ?? "")?.[1] ?? null;
}

export function markdownResponse(status: number, text: string): Response {
  return new Response(text, { status, headers: { "Content-Type": "text/markdown; charset=utf-8" } });
}

export function htmlResponse(status: number, document: string, headers: Record<string, string> = {}): Response {
  return new Response(document, {
    status,
    headers: { "Content-Type": "text/html; charset=utf-8", ...headers },
  });
}

export function seeOther(location: string): Response {
  return new Response(null, { status: 303, headers: { Location: location } });
}

// The media type of the body of a request, in lower case and with no
// parameter, or the empty text when the request names none.
export function mediaTypeOf(request: Request): string {
  const [mediaType = ""] = (request.headers.get("Content-Type") ?? "").split(";");
  return mediaType.trim().toLowerCase();
}

export type BodyBytes = { outcome: "read"; bytes: Uint8Array } | { outcome: "too_large" };
export type BodyText = { outcome: "read"; text: string } | { outcome: "too_large" } | { outcome: "not_utf8" };

// Reads the body of a request, and stops when the body is larger than the
// limit. The `Content-Length` header is not trusted.
export async function readBodyBytes(request: Request, maxBytes: number): Promise<BodyBytes> {
  if (request.body === null) {
    return { outcome: "read", bytes: new Uint8Array() };
  }
  const chunks: Uint8Array[] = [];
  let size = 0;
  const reader = request.body.getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) {
      break;
    }
    size += value.byteLength;
    if (size > maxBytes) {
      await reader.cancel();
      return { outcome: "too_large" };
    }
    chunks.push(value);
  }
  const bytes = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return { outcome: "read", bytes };
}

// Reads the body of a request as UTF-8 text, as `readBodyBytes` reads it.
export async function readBodyText(request: Request, maxBytes: number): Promise<BodyText> {
  const body = await readBodyBytes(request, maxBytes);
  if (body.outcome === "too_large") {
    return body;
  }
  const text = decodeUtf8(body.bytes);
  return text === null ? { outcome: "not_utf8" } : { outcome: "read", text };
}

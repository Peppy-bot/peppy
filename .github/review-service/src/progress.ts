// The answer of an action as server-sent events, for the script of the set
// page (src/pages/script.ts). The script asks for it with the header
// `Accept: text/event-stream`. The answer has an event for each step when
// the service starts the step, then one result event:
//
//   data: {"type":"step","text":"Write the commit"}
//
//   data: {"type":"result","ok":true,"title":"...","html":"...","applied":["f_..."]}
//
// The text of an event is JSON on one line, because JSON.stringify writes no
// line feed.

import type { Context } from "./env";
import { logFault } from "./http";
import { html } from "./pages/html";
import { PROGRESS_MEDIA_TYPE } from "./pages/script";

export interface ResultEvent {
  type: "result";
  // True when the action did what the user asked, or a part of it.
  ok: boolean;
  title: string;
  // The HTML of the result, which the script puts in the page.
  html: string;
  // The findings whose suggestions the action applied.
  applied: readonly string[];
}

export type ProgressEvent = { type: "step"; text: string } | ResultEvent;

// `no-transform` keeps a proxy from holding the events back to compress them.
const PROGRESS_HEADERS: Readonly<Record<string, string>> = {
  "Content-Type": `${PROGRESS_MEDIA_TYPE}; charset=utf-8`,
  "Cache-Control": "no-store, no-transform",
};

const INTERNAL_FAULT: ResultEvent = {
  type: "result",
  ok: false,
  title: "Internal fault",
  html: html`<p>The service had an internal fault. Load the page again to see the state of the suggestions.</p>`.text,
  applied: [],
};

// True when the request asks for the answer as server-sent events.
export function wantsProgress(request: Request): boolean {
  const accept = request.headers.get("Accept") ?? "";
  return accept.split(",").some((part) => (part.split(";")[0] ?? "").trim().toLowerCase() === PROGRESS_MEDIA_TYPE);
}

export function eventText(event: ProgressEvent): string {
  return `data: ${JSON.stringify(event)}\n\n`;
}

// An answer with the result alone, for an action that stops before its
// first step.
export function resultResponse(status: number, result: ResultEvent): Response {
  return new Response(eventText(result), { status, headers: PROGRESS_HEADERS });
}

// Sends an event for each step of the work when the work starts it, then the
// result of the work. The answer starts before the work, so its status is
// always 200: the result event tells the outcome. The work does not wait for
// the browser, and it goes on to its end when the browser closes the
// connection, so that a branch that moves gets its record. A write to a
// closed connection fails, and the failure stops nothing.
export function progressResponse(
  context: Pick<Context, "waitUntil">,
  work: (step: (text: string) => void) => Promise<ResultEvent>,
): Response {
  const stream = new TransformStream<Uint8Array, Uint8Array>();
  const writer = stream.writable.getWriter();
  const encoder = new TextEncoder();
  const send = (event: ProgressEvent): void => {
    writer.write(encoder.encode(eventText(event))).catch(() => undefined);
  };
  const run = work((text) => send({ type: "step", text }))
    .catch((error: unknown) => {
      logFault("an action with progress", error);
      return INTERNAL_FAULT;
    })
    .then((result) => {
      send(result);
      return writer.close();
    })
    .catch(() => undefined);
  context.waitUntil(run);
  return new Response(stream.readable, { status: 200, headers: PROGRESS_HEADERS });
}

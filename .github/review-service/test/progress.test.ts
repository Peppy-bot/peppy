import { describe, expect, it, vi } from "vitest";
import { eventText, progressResponse, wantsProgress, type ResultEvent } from "../src/progress";
import { EventReader, eventsOf } from "./events";

const RESULT: ResultEvent = { type: "result", ok: true, title: "Done", html: "<p>Done.</p>", applied: ["f_aaaaaaaaaaaaaaaaaaaa"] };

function requestWithAccept(accept: string | null): Request {
  return new Request("https://review.peppy.bot/", accept === null ? {} : { headers: { Accept: accept } });
}

describe("the request for the progress of an action", () => {
  it("is a request that accepts server-sent events", () => {
    expect(wantsProgress(requestWithAccept("text/event-stream"))).toBe(true);
    expect(wantsProgress(requestWithAccept("text/html, Text/Event-Stream;q=0.9"))).toBe(true);
    expect(wantsProgress(requestWithAccept("text/html"))).toBe(false);
    expect(wantsProgress(requestWithAccept("text/event-streams"))).toBe(false);
    expect(wantsProgress(requestWithAccept(null))).toBe(false);
  });
});

describe("the answer with the progress of an action", () => {
  it("writes each event on one line, also when its text has line feeds", () => {
    const text = eventText({ type: "step", text: "one\n\ntwo" });

    expect(text).toBe('data: {"type":"step","text":"one\\n\\ntwo"}\n\n');
    expect(text.indexOf("\n")).toBe(text.length - 2);
  });

  it("sends each step when the work starts it, then the result, with the status 200", async () => {
    let release: () => void = () => undefined;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    const response = progressResponse({ waitUntil: () => undefined }, async (step) => {
      step("first");
      await gate;
      step("second");
      return RESULT;
    });
    const reader = EventReader.of(response);

    expect(response.status).toBe(200);
    expect(response.headers.get("Content-Type")).toBe("text/event-stream; charset=utf-8");
    expect(response.headers.get("Cache-Control")).toBe("no-store, no-transform");
    expect(await reader.next()).toEqual({ type: "step", text: "first" });
    release();
    expect(await reader.rest()).toEqual([{ type: "step", text: "second" }, RESULT]);
  });

  it("gives the work to waitUntil, and the work goes on to its end when the browser closes the connection", async () => {
    const kept: Promise<unknown>[] = [];
    let release: () => void = () => undefined;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    let isEnded = false;
    const response = progressResponse({ waitUntil: (work) => kept.push(work) }, async (step) => {
      step("first");
      await gate;
      step("second");
      isEnded = true;
      return RESULT;
    });
    const reader = EventReader.of(response);
    expect(await reader.next()).toEqual({ type: "step", text: "first" });

    await reader.cancel();
    release();
    await Promise.all(kept);

    expect(kept).toHaveLength(1);
    expect(isEnded).toBe(true);
  });

  it("sends an internal fault as the result, and logs the type of the fault alone", async () => {
    const errors = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const response = progressResponse({ waitUntil: () => undefined }, async (step) => {
      step("first");
      throw new TypeError("a part of a request body");
    });

    const events = await eventsOf(response);

    expect(events).toEqual([
      { type: "step", text: "first" },
      {
        type: "result",
        ok: false,
        title: "Internal fault",
        html: "<p>The service had an internal fault. Load the page again to see the state of the suggestions.</p>",
        applied: [],
      },
    ]);
    expect(errors.mock.calls).toEqual([["fault in an action with progress: TypeError"]]);
    errors.mockRestore();
  });
});

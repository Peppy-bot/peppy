// Reads the server-sent events of an answer (src/progress.ts) one at a time,
// as the script of the set page does.

import type { ProgressEvent } from "../src/progress";

const EVENT_END = "\n\n";
const DATA_FIELD = "data: ";

export class EventReader {
  private buffer = "";
  private readonly decoder = new TextDecoder();

  private constructor(private readonly reader: ReadableStreamDefaultReader<Uint8Array>) {}

  static of(response: Response): EventReader {
    if (response.body === null) {
      throw new Error("The answer has no body.");
    }
    return new EventReader(response.body.getReader());
  }

  // The next event, or null at the end of the answer.
  async next(): Promise<ProgressEvent | null> {
    for (;;) {
      const end = this.buffer.indexOf(EVENT_END);
      if (end !== -1) {
        const block = this.buffer.slice(0, end);
        this.buffer = this.buffer.slice(end + EVENT_END.length);
        if (!block.startsWith(DATA_FIELD)) {
          throw new Error(`The block is not an event: ${block}`);
        }
        return JSON.parse(block.slice(DATA_FIELD.length)) as ProgressEvent;
      }
      const chunk = await this.reader.read();
      if (chunk.done) {
        if (this.buffer !== "") {
          throw new Error(`The answer ends in an event: ${this.buffer}`);
        }
        return null;
      }
      this.buffer += this.decoder.decode(chunk.value, { stream: true });
    }
  }

  // The events up to the first one that `isLast` accepts, with that one.
  async until(isLast: (event: ProgressEvent) => boolean): Promise<ProgressEvent[]> {
    const events: ProgressEvent[] = [];
    for (;;) {
      const event = await this.next();
      if (event === null) {
        throw new Error("The answer ended before the expected event.");
      }
      events.push(event);
      if (isLast(event)) {
        return events;
      }
    }
  }

  // The events up to the end of the answer.
  async rest(): Promise<ProgressEvent[]> {
    const events: ProgressEvent[] = [];
    for (let event = await this.next(); event !== null; event = await this.next()) {
      events.push(event);
    }
    return events;
  }

  // Closes the connection, as a browser that leaves the page does.
  cancel(): Promise<void> {
    return this.reader.cancel();
  }
}

export function eventsOf(response: Response): Promise<ProgressEvent[]> {
  return EventReader.of(response).rest();
}

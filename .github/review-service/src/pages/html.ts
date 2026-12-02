// HTML that is safe by construction. The `html` tag escapes each value that
// it puts in a template. Only a value that is an `Html` already goes in as
// it is, and an `Html` comes from this tag alone.

const ESCAPES: Readonly<Record<string, string>> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
};

export function escapeHtml(text: string): string {
  return text.replace(/[&<>"']/g, (character) => ESCAPES[character] ?? character);
}

export class Html {
  private constructor(readonly text: string) {}

  static fromTemplate(strings: readonly string[], values: readonly HtmlValue[]): Html {
    const parts = strings.map((literal, index) => literal + (index < values.length ? render(values[index]) : ""));
    return new Html(parts.join(""));
  }
}

export type HtmlValue = string | number | Html | null | undefined | false | readonly HtmlValue[];

function render(value: HtmlValue): string {
  if (value === null || value === undefined || value === false) {
    return "";
  }
  if (value instanceof Html) {
    return value.text;
  }
  if (typeof value === "number") {
    return String(value);
  }
  if (typeof value === "string") {
    return escapeHtml(value);
  }
  return value.map(render).join("");
}

// A template of HTML. Each `${value}` is escaped, in an element and in a
// quoted attribute. A template writes each attribute value in double quotes.
export function html(strings: TemplateStringsArray, ...values: HtmlValue[]): Html {
  return Html.fromTemplate(strings, values);
}

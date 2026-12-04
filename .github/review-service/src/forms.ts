// The forms of the pages, parsed into typed values.

import { characterCount } from "./codec";
import { FINDING_ID_PATTERN } from "./crypto";
import { ParseError } from "./parse";

const MAX_REASON_CHARACTERS = 2000;
const MAX_SELECTED_FINDINGS = 500;
export const TOKEN_NAME_MAX_CHARACTERS = 100;

function parseReasonText(form: URLSearchParams): string {
  const reason = (form.get("reason") ?? "").trim();
  if (characterCount(reason) > MAX_REASON_CHARACTERS) {
    throw new ParseError(`The reason must have ${MAX_REASON_CHARACTERS} characters at most.`);
  }
  return reason;
}

// The reason of a "Will not fix" mark. A mark needs a reason.
export function parseMarkForm(form: URLSearchParams): { reason: string } {
  const reason = parseReasonText(form);
  if (reason === "") {
    throw new ParseError('A "Will not fix" mark needs a reason.');
  }
  return { reason };
}

// The reason of a reopen, or null when the user gave none.
export function parseReopenForm(form: URLSearchParams): { reason: string | null } {
  const reason = parseReasonText(form);
  return { reason: reason === "" ? null : reason };
}

// The findings whose suggestions the user selected, each one time.
export function parseApplyForm(form: URLSearchParams): { findingIds: string[] } {
  const findingIds = [...new Set(form.getAll("finding"))];
  if (findingIds.length === 0) {
    throw new ParseError("Select one suggestion at least.");
  }
  if (findingIds.length > MAX_SELECTED_FINDINGS || !findingIds.every((id) => FINDING_ID_PATTERN.test(id))) {
    throw new ParseError("The selection of suggestions is not valid.");
  }
  return { findingIds };
}

// The name of a new API token: one line of text, which the user needs to
// tell the token from the others on the page of the tokens.
export function parseTokenForm(form: URLSearchParams): { name: string } {
  const name = (form.get("name") ?? "").trim();
  if (name === "") {
    throw new ParseError("A token needs a name.");
  }
  if (characterCount(name) > TOKEN_NAME_MAX_CHARACTERS) {
    throw new ParseError(`The name must have ${TOKEN_NAME_MAX_CHARACTERS} characters at most.`);
  }
  if (/[\u0000-\u001f\u007f]/.test(name)) {
    throw new ParseError("The name must be one line of text, with no control character.");
  }
  return { name };
}

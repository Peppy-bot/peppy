// The canonical key of a set: one URL path segment that names a set on a
// branch or a pull request alone.

import { hexEncode, utf8 } from "./codec";

export type SetKey = string & { readonly __brand: "SetKey" };

const SET_KEY_PATTERN = /^set-(?:[a-z0-9]+(?:-[a-z0-9]+)*-)?[0-9a-f]{12}$/;
const PULL_KEY_PATTERN = /^pull-[a-z0-9]+(?:-[a-z0-9]+)*-[1-9][0-9]*$/;
const SLUG_LENGTH = 40;
const HASH_LENGTH = 12;

export function parseSetKey(text: string): SetKey | null {
  if (SET_KEY_PATTERN.test(text) || PULL_KEY_PATTERN.test(text)) {
    return text as SetKey;
  }
  return null;
}

// The slug of a branch name, in the order of the contract: replace each run
// of characters outside [A-Za-z0-9] by one "-", make it lower case, keep the
// first 40 characters, then remove "-" from both ends.
export function slugOfBranch(branch: string): string {
  return branch
    .replace(/[^A-Za-z0-9]+/g, "-")
    .toLowerCase()
    .slice(0, SLUG_LENGTH)
    .replace(/^-+|-+$/g, "");
}

export async function keyOfBranch(branch: string): Promise<SetKey> {
  const digest = await crypto.subtle.digest("SHA-256", utf8(branch));
  const hash = hexEncode(new Uint8Array(digest)).slice(0, HASH_LENGTH);
  const slug = slugOfBranch(branch);
  return (slug === "" ? `set-${hash}` : `set-${slug}-${hash}`) as SetKey;
}

export function keyOfPull(repository: string, number: number): SetKey {
  return `pull-${repository}-${number}` as SetKey;
}

import { describe, expect, it } from "vitest";
import { keyOfBranch, keyOfPull, parseSetKey, slugOfBranch } from "../src/keys";

describe("the canonical key of a set", () => {
  it("makes the slug in the order of the contract", () => {
    expect(slugOfBranch("feat/gripper-force")).toBe("feat-gripper-force");
    expect(slugOfBranch("Feat//X_y..#?%")).toBe("feat-x-y");
  });

  it("cuts the slug to 40 characters before it removes the dashes of the ends", () => {
    const branch = `${"a".repeat(39)}/b`;
    expect(slugOfBranch(branch)).toBe("a".repeat(39));
    expect(slugOfBranch("-".repeat(50))).toBe("");
  });

  it("replaces each character that is not an ASCII letter or digit", () => {
    expect(slugOfBranch("été/日本 one")).toBe("t-one");
  });

  it("adds the first 12 hexadecimal characters of the SHA-256 of the branch", async () => {
    // printf 'feat/gripper-force' | sha256sum
    expect(await keyOfBranch("feat/gripper-force")).toBe("set-feat-gripper-force-b6643ea71aab");
  });

  it("gives a key with the hash alone when the slug is empty", async () => {
    expect(await keyOfBranch("日本")).toMatch(/^set-[0-9a-f]{12}$/);
  });

  it("gives the key of a pull request alone", () => {
    expect(keyOfPull("public-peppy-libs", 7)).toBe("pull-public-peppy-libs-7");
  });

  it("accepts the two forms of a key and no other text", async () => {
    expect(parseSetKey(await keyOfBranch("feat/gripper-force"))).not.toBeNull();
    expect(parseSetKey("set-0123456789ab")).toBe("set-0123456789ab");
    expect(parseSetKey("pull-peppy-1")).toBe("pull-peppy-1");
    for (const text of ["", "set-", "set-abc", "pull-peppy-0", "pull-peppy-01", "pull--1", "set-A-0123456789ab", "set-a/b-0123456789ab", "../x", "pull-peppy-1/"]) {
      expect(parseSetKey(text), text).toBeNull();
    }
  });
});

import { env } from "cloudflare:workers";
import { beforeEach, describe, expect, it } from "vitest";
import type { SetKey } from "../src/keys";
import { readEvents, readFindings } from "../src/store";
import { ORIGIN } from "../src/constants";
import { GITHUB_CALL_ATTEMPTS } from "../src/github";
import {
  APPLY_STEP_TEXTS,
  applyEdits,
  commitMessage,
  isWorkflowPath,
  linesAreInPlace,
  overlappingIds,
  type ApplyStep,
} from "../src/suggestions";
import type { ProgressEvent } from "../src/progress";
import { EventReader, eventsOf } from "./events";
import type { FakeRepository } from "./fake-github";
import { BRANCH, READER, SET_KEY, WRITER, createHarness, resetStore, setRound, type FindingInput, type Harness } from "./harness";

const FILE = ["one", "two", "three", "four", "five", "six", ""].join("\n");

function steps(...names: ApplyStep[]): ProgressEvent[] {
  return names.map((name) => ({ type: "step", text: APPLY_STEP_TEXTS[name] }));
}

const EACH_STEP: ApplyStep[] = ["check_access", "read_pull", "check_lines", "write_commit", "move_branch"];

describe("the change of the lines of a file", () => {
  it("replaces the lines of an edit by the lines of its suggestion", () => {
    const edits = [{ id: "a", start_line: 2, end_line: 3, lines: ["TWO"] }];

    expect(applyEdits(FILE, edits)).toBe("one\nTWO\nfour\nfive\nsix\n");
  });

  it("applies the edits of one file from the bottom to the top", () => {
    const edits = [
      { id: "a", start_line: 2, end_line: 2, lines: ["two a", "two b", "two c"] },
      { id: "b", start_line: 5, end_line: 6, lines: ["FIVE"] },
    ];

    expect(applyEdits(FILE, edits)).toBe("one\ntwo a\ntwo b\ntwo c\nthree\nfour\nFIVE\n");
    expect(applyEdits(FILE, [...edits].reverse())).toBe("one\ntwo a\ntwo b\ntwo c\nthree\nfour\nFIVE\n");
  });

  it("keeps a file with no line feed at its end as it is", () => {
    expect(applyEdits("one\ntwo", [{ id: "a", start_line: 2, end_line: 2, lines: ["TWO"] }])).toBe("one\nTWO");
  });

  it("gives the line end of the replaced lines to the new lines", () => {
    const edits = [{ id: "a", start_line: 2, end_line: 2, lines: ["TWO", "more\r"] }];

    expect(applyEdits("one\r\ntwo\r\nthree\r\n", edits)).toBe("one\r\nTWO\r\nmore\r\nthree\r\n");
  });

  it("tells when the lines of an edit are in place: the file is the same down to the end of the edit", () => {
    const edit = { id: "a", start_line: 2, end_line: 3, lines: ["x"] };

    expect(linesAreInPlace(FILE, FILE, edit)).toBe(true);
    expect(linesAreInPlace(FILE.replace("four", "FOUR"), FILE, edit)).toBe(true);
    expect(linesAreInPlace(`${FILE}seven\n`, FILE, edit)).toBe(true);
    expect(linesAreInPlace(FILE.replace("three", "THREE"), FILE, edit)).toBe(false);
    expect(linesAreInPlace(FILE.replace("one", "ONE"), FILE, edit)).toBe(false);
    expect(linesAreInPlace(`zero\n${FILE}`, FILE, edit)).toBe(false);
    expect(linesAreInPlace("one\ntwo\n", "one\ntwo\n", edit)).toBe(false);
  });

  it("does not take a line with the same text as the line of an edit that moved", () => {
    const original = "a\n}\nb\n}\n";
    const head = "a1\na2\na3\n}\nb\n}\n";
    const edit = { id: "a", start_line: 4, end_line: 4, lines: ["END"] };

    expect(head.split("\n")[3]).toBe(original.split("\n")[3]);
    expect(linesAreInPlace(head, original, edit)).toBe(false);
  });

  it("finds the suggestions whose lines overlap in one file", () => {
    const spans = [
      { id: "a", path: "x.rs", start_line: 1, end_line: 3 },
      { id: "b", path: "x.rs", start_line: 3, end_line: 5 },
      { id: "c", path: "x.rs", start_line: 6, end_line: 6 },
      { id: "d", path: "y.rs", start_line: 1, end_line: 3 },
    ];

    expect([...overlappingIds(spans)].sort()).toEqual(["a", "b"]);
  });

  it("names a workflow file by its directory", () => {
    expect(isWorkflowPath(".github/workflows/tests.yml")).toBe(true);
    expect(isWorkflowPath(".GitHub/Workflows/tests.yml")).toBe(true);
    expect(isWorkflowPath(".github/actions/x/action.yml")).toBe(false);
    expect(isWorkflowPath("docs/.github/workflows/tests.yml")).toBe(false);
  });

  it("writes the commit message with the trailer of the user", () => {
    const message = commitMessage({ count: 2, key: "set-x-0123456789ab" as SetKey, login: "octocat", userId: 583231 });

    expect(message).toBe(
      "Apply 2 suggestions of OpenCodeReview\n\nReview: https://review.peppy.bot/sets/set-x-0123456789ab/\n\nCo-authored-by: octocat <583231+octocat@users.noreply.github.com>\n",
    );
    expect(commitMessage({ count: 1, key: "set-x-0123456789ab" as SetKey, login: "o", userId: 1 })).toMatch(/^Apply 1 suggestion of OpenCodeReview\n/);
  });
});

describe("the apply of suggestions on a pull request", () => {
  let harness: Harness;
  let repository: FakeRepository;
  let reviewedHead: string;
  const applyPath = `/sets/${SET_KEY}/pulls/peppy/12/apply-suggestions`;

  beforeEach(async () => {
    await resetStore();
    harness = createHarness();
    repository = harness.github.repository("peppy");
    const base = repository.commit(null, { "README.md": { content: "readme\n" } });
    reviewedHead = repository.commit(base, {
      "src/a.rs": { content: FILE },
      "src/deep/b.rs": { content: "alpha\nbeta\ngamma\n" },
      "scripts/run.sh": { content: "#!/bin/sh\necho old\n", mode: "100755" },
      ".github/workflows/tests.yml": { content: "name: Tests\non: push\n" },
      "assets/logo.bin": { content: new Uint8Array([0xff, 0xfe, 0x00, 0x0a, 0x80, 0x0a]) },
    });
    repository.branches.set(BRANCH, reviewedHead);
    harness.github.addPull({ repository: "peppy", number: 12, head: reviewedHead, headBranch: BRANCH });
    harness.github.setPermission("peppy", WRITER.login, "write");
    harness.github.setPermission("peppy", READER.login, "read");
  });

  // Reports the findings in one round and gives their identifiers by title.
  async function report(findings: Omit<FindingInput, "repository" | "number">[]): Promise<Record<string, string>> {
    const response = await harness.postRound(
      setRound({
        pulls: [{ repository: "peppy", number: 12, head: reviewedHead }],
        findings: findings.map((finding) => ({ repository: "peppy", number: 12, ...finding })),
      }),
    );
    expect(response.status).toBe(201);
    harness.github.requests.length = 0;
    harness.github.installationTokens.length = 0;
    const stored = await readFindings(env.DB, SET_KEY);
    return Object.fromEntries(stored.map((finding) => [finding.title, finding.id]));
  }

  function apply(ids: string[], user = WRITER): Promise<Response> {
    return harness.submit(user, applyPath, ids.map((id): [string, string] => ["finding", id]));
  }

  // Sends the selection as the script of the set page does.
  function applyWithProgress(ids: string[], user = WRITER): Promise<Response> {
    return harness.browse(user, applyPath, {
      method: "POST",
      headers: { Origin: ORIGIN, "Content-Type": "application/x-www-form-urlencoded", Accept: "text/event-stream" },
      body: new URLSearchParams(ids.map((id): [string, string] => ["finding", id])).toString(),
    });
  }

  function commitLinkOf(head: string): string {
    return `<a href="https://github.com/Peppy-bot/peppy/commit/${head}"><code>${head.slice(0, 7)}</code></a>`;
  }

  const PULL_LINK = '<a href="https://github.com/Peppy-bot/peppy/pull/12">peppy#12</a>';

  function headOfBranch(): string {
    return repository.branches.get(BRANCH) ?? "";
  }

  it("makes one commit on the branch with each selected suggestion, and answers a page that names the commit", async () => {
    const ids = await report([
      { title: "A", path: "src/a.rs", start_line: 2, end_line: 3, suggestion: { lines: ["TWO"] } },
      { title: "B", path: "src/deep/b.rs", start_line: 1, end_line: 1, suggestion: { lines: ["ALPHA", "ALPHA 2"] } },
    ]);

    const response = await apply([ids.A ?? "", ids.B ?? ""]);

    expect(response.status).toBe(200);
    expect(response.headers.get("Location")).toBeNull();
    const head = headOfBranch();
    const page = await response.text();
    expect(page).toContain("<h2>Suggestions applied</h2>");
    expect(page).toContain(`The commit ${commitLinkOf(head)} on the branch of ${PULL_LINK} applies 2 suggestions:`);
    expect(page).toContain(`<li><a href="/sets/${SET_KEY}/#finding-${ids.A}">A</a> (<code>src/a.rs</code>)</li>`);
    expect(page).toContain(`<li><a href="/sets/${SET_KEY}/#finding-${ids.B}">B</a> (<code>src/deep/b.rs</code>)</li>`);
    expect(page).toContain("The next round of the review reads the commit and judges each finding.");
    expect(page).not.toContain("These suggestions were not applied");
    expect(page).toContain(`<a href="/sets/${SET_KEY}/">Go back to the set</a>`);
    expect(head).not.toBe(reviewedHead);
    expect(repository.commits.get(head)?.parent).toBe(reviewedHead);
    expect(repository.textAt(head, "src/a.rs")).toBe("one\nTWO\nfour\nfive\nsix\n");
    expect(repository.textAt(head, "src/deep/b.rs")).toBe("ALPHA\nALPHA 2\nbeta\ngamma\n");
    expect(repository.textAt(head, "README.md")).toBe("readme\n");
    expect(harness.github.requestsTo("POST", /\/git\/commits$/)).toHaveLength(1);
  });

  it("writes the trailer of the user in the commit, and no text of a finding", async () => {
    const ids = await report([{ title: "PRIVATE TITLE", body: "PRIVATE BODY", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);

    await apply([ids["PRIVATE TITLE"] ?? ""]);

    const message = repository.commits.get(headOfBranch())?.message ?? "";
    expect(message).toBe(
      `Apply 1 suggestion of OpenCodeReview\n\nReview: https://review.peppy.bot/sets/${SET_KEY}/\n\nCo-authored-by: writer <501+writer@users.noreply.github.com>\n`,
    );
    for (const request of harness.github.requests) {
      expect(request.text).not.toContain("PRIVATE");
    }
  });

  it("moves the branch without force", async () => {
    const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);

    await apply([ids.A ?? ""]);

    const [move] = harness.github.requestsTo("PATCH", /\/git\/refs\/heads\//);
    expect(move?.target).toBe("/repos/Peppy-bot/peppy/git/refs/heads/feat/gripper-force");
    expect(move?.json).toEqual({ sha: headOfBranch(), force: false });
  });

  it("applies two suggestions of one file from the bottom to the top", async () => {
    const ids = await report([
      { title: "Top", path: "src/a.rs", start_line: 1, end_line: 1, suggestion: { lines: ["ONE a", "ONE b", "ONE c"] } },
      { title: "Bottom", path: "src/a.rs", start_line: 5, end_line: 6, suggestion: { lines: ["FIVE"] } },
    ]);

    const response = await apply([ids.Top ?? "", ids.Bottom ?? ""]);

    expect(response.status).toBe(200);
    expect(repository.textAt(headOfBranch(), "src/a.rs")).toBe("ONE a\nONE b\nONE c\ntwo\nthree\nfour\nFIVE\n");
    expect(harness.github.requestsTo("POST", /\/git\/blobs$/)).toHaveLength(1);
  });

  it("keeps the mode of an executable file", async () => {
    const ids = await report([{ title: "S", path: "scripts/run.sh", start_line: 2, end_line: 2, suggestion: { lines: ["echo new"] } }]);

    await apply([ids.S ?? ""]);

    expect(repository.entryAt(headOfBranch(), "scripts/run.sh")?.mode).toBe("100755");
    expect(repository.textAt(headOfBranch(), "scripts/run.sh")).toBe("#!/bin/sh\necho new\n");
  });

  it("keeps the finding open, records the commit, and offers the suggestion no more", async () => {
    const ids = await report([
      { title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } },
      { title: "B", path: "src/deep/b.rs", start_line: 1, end_line: 1, suggestion: { lines: ["ALPHA"] } },
    ]);
    harness.clock.now = new Date("2026-06-01T16:00:00.000Z");

    await apply([ids.A ?? ""]);

    const head = headOfBranch();
    expect((await readFindings(env.DB, SET_KEY)).map((finding) => finding.state)).toEqual(["open", "open"]);
    expect(await readEvents(env.DB, SET_KEY)).toMatchObject([
      { finding_id: ids.A, event_type: "suggestion_applied", actor: "writer", commit_sha: head, created_at: "2026-06-01T16:00:00.000Z" },
    ]);
    const page = await (await harness.browse(WRITER, `/sets/${SET_KEY}/`)).text();
    expect(page).toContain(`Suggestion applied in <a href="https://github.com/Peppy-bot/peppy/commit/${head}"><code>${head.slice(0, 7)}</code></a>`);
    expect(page).not.toContain(`name="finding" value="${ids.A}"`);
    expect(page).toContain(`name="finding" value="${ids.B}"`);
    const again = await apply([ids.A ?? ""]);
    expect(again.status).toBe(422);
    expect(await again.text()).toContain("The suggestion is applied already.");
    expect(headOfBranch()).toBe(head);
  });

  it("uses a token for the repository of the pull request alone, with the content permission", async () => {
    const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);

    await apply([ids.A ?? ""]);

    expect(harness.github.installationTokens).toEqual([
      { token: "ghs_installation_1", repositories: ["peppy"], permissions: { metadata: "read" } },
      { token: "ghs_installation_2", repositories: ["peppy"], permissions: { contents: "write", pull_requests: "read" } },
    ]);
  });

  describe("refuses a suggestion", () => {
    async function refusalOf(ids: string[], expectedStatus = 422): Promise<string> {
      const response = await apply(ids);
      expect(response.status).toBe(expectedStatus);
      expect(headOfBranch()).toBe(reviewedHead);
      expect(harness.github.requestsTo("POST", /\/git\//)).toEqual([]);
      const events = await readEvents(env.DB, SET_KEY);
      expect(events.filter((event) => event.event_type === "suggestion_applied")).toEqual([]);
      return response.text();
    }

    const suggestion = { title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } };

    it("of a pull request from a fork", async () => {
      const ids = await report([suggestion]);
      harness.github.pull("peppy", 12).headRepository = "someone/peppy";

      expect(await refusalOf([ids.A ?? ""])).toContain("The branch of the pull request is in a fork.");
    });

    it("of a pull request whose fork is deleted", async () => {
      const ids = await report([suggestion]);
      harness.github.pull("peppy", 12).headRepository = null;

      expect(await refusalOf([ids.A ?? ""])).toContain("The branch of the pull request is in a fork.");
    });

    it("of a closed pull request and of a merged pull request", async () => {
      const ids = await report([suggestion]);
      harness.github.pull("peppy", 12).state = "closed";
      expect(await refusalOf([ids.A ?? ""])).toContain("The pull request is not open.");

      harness.github.pull("peppy", 12).merged = true;
      expect(await refusalOf([ids.A ?? ""])).toContain("The pull request is not open.");
    });

    it("of a pull request whose head branch is the integration branch", async () => {
      const ids = await report([suggestion]);
      harness.github.pull("peppy", 12).headBranch = "dev";

      expect(await refusalOf([ids.A ?? ""])).toContain("The branch of the pull request is the integration branch of its repository.");
    });

    it("on a workflow file", async () => {
      const ids = await report([{ title: "W", path: ".github/workflows/tests.yml", start_line: 1, end_line: 1, suggestion: { lines: ["name: CI"] } }]);

      expect(await refusalOf([ids.W ?? ""])).toContain("The file is a workflow file, which the App cannot change.");
    });

    it("on a file that is not UTF-8", async () => {
      const ids = await report([{ title: "L", path: "assets/logo.bin", start_line: 1, end_line: 1, suggestion: { lines: ["x"] } }]);

      expect(await refusalOf([ids.L ?? ""])).toContain("The file is not a UTF-8 text file.");
    });

    it("on a file that is a symbolic link or a submodule", async () => {
      const ids = await report([
        { title: "Link", path: "link.rs", start_line: 1, end_line: 1, suggestion: { lines: ["x"] } },
        { title: "Module", path: "vendor", start_line: 1, end_line: 1, suggestion: { lines: ["x"] } },
      ]);
      const tree = repository.commits.get(reviewedHead)?.tree ?? null;
      const withLink = repository.treeWithEntry(tree, ["link.rs"], { mode: "120000", type: "blob", sha: repository.addBlob("src/a.rs") });
      const withModule = repository.treeWithEntry(withLink, ["vendor"], { mode: "160000", type: "commit", sha: "c".repeat(40) });
      const head = repository.addCommit({ tree: withModule, parent: reviewedHead, message: "links" });
      repository.branches.set(BRANCH, head);
      harness.github.pull("peppy", 12).head = head;

      const response = await apply([ids.Link ?? "", ids.Module ?? ""]);

      expect(response.status).toBe(422);
      expect((await response.text()).match(/The file is not a regular file\./g)).toHaveLength(2);
      expect(headOfBranch()).toBe(head);
    });

    it("on a file that the head does not have", async () => {
      const ids = await report([{ title: "Gone", path: "src/gone.rs", start_line: 1, end_line: 1, suggestion: { lines: ["x"] } }]);

      expect(await refusalOf([ids.Gone ?? ""])).toContain("The file is not at the head of the branch.");
    });

    it("whose lines overlap the lines of another selected suggestion of the file", async () => {
      const ids = await report([
        { title: "First", path: "src/a.rs", start_line: 2, end_line: 4, suggestion: { lines: ["x"] } },
        { title: "Second", path: "src/a.rs", start_line: 4, end_line: 5, suggestion: { lines: ["y"] } },
      ]);

      const page = await refusalOf([ids.First ?? "", ids.Second ?? ""]);

      expect(page.match(/The lines overlap the lines of another selected suggestion of the same file\./g)).toHaveLength(2);
    });

    it("that is not open, that has no suggestion, or that is of another pull request", async () => {
      const ids = await report([{ title: "Plain", path: "src/a.rs", start_line: 2, end_line: 2 }, suggestion]);
      await harness.submit(WRITER, `/sets/${SET_KEY}/findings/${ids.A}/mark`, [["reason", "Intended."]]);
      harness.github.requests.length = 0;

      const page = await refusalOf([ids.Plain ?? "", ids.A ?? "", "f_zzzzzzzzzzzzzzzzzzzz"]);

      expect(page).toContain("The finding has no suggestion.");
      expect(page).toContain("The finding is not open.");
      expect(page).toContain("The finding is not a finding of this pull request.");
    });
  });

  it("refuses a suggestion whose lines changed after the review, and applies the others", async () => {
    const ids = await report([
      { title: "Changed", path: "src/a.rs", start_line: 5, end_line: 5, suggestion: { lines: ["FIVE"] } },
      { title: "Same", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } },
      { title: "Other file", path: "src/deep/b.rs", start_line: 2, end_line: 2, suggestion: { lines: ["BETA"] } },
    ]);
    const pushed = repository.commit(reviewedHead, { "src/a.rs": { content: FILE.replace("five", "5") } });
    repository.branches.set(BRANCH, pushed);
    harness.github.pull("peppy", 12).head = pushed;

    const response = await apply([ids.Changed ?? "", ids.Same ?? "", ids["Other file"] ?? ""]);

    expect(response.status).toBe(200);
    const page = await response.text();
    const head = headOfBranch();
    expect(page).toContain(`The commit ${commitLinkOf(head)} on the branch of ${PULL_LINK} applies 2 of the 3 selected suggestions:`);
    expect(page).toContain("These suggestions were not applied:");
    expect(page).toContain(
      `<a href="/sets/${SET_KEY}/#finding-${ids.Changed}">Changed</a> (<code>src/a.rs</code>): The file changed at these lines, or above them, after the review read them.`,
    );
    expect(repository.commits.get(head)?.parent).toBe(pushed);
    expect(repository.textAt(head, "src/a.rs")).toBe("one\nTWO\nthree\nfour\n5\nsix\n");
    expect(repository.textAt(head, "src/deep/b.rs")).toBe("alpha\nBETA\ngamma\n");
    expect((await readEvents(env.DB, SET_KEY)).map((event) => event.finding_id).sort()).toEqual([ids.Same, ids["Other file"]].sort());
  });

  it("refuses a suggestion whose lines moved because of lines above them", async () => {
    const ids = await report([{ title: "Moved", path: "src/a.rs", start_line: 5, end_line: 5, suggestion: { lines: ["FIVE"] } }]);
    const pushed = repository.commit(reviewedHead, { "src/a.rs": { content: `zero\n${FILE}` } });
    repository.branches.set(BRANCH, pushed);
    harness.github.pull("peppy", 12).head = pushed;

    const response = await apply([ids.Moved ?? ""]);

    expect(response.status).toBe(422);
    expect(await response.text()).toContain("The file changed at these lines, or above them, after the review read them.");
    expect(headOfBranch()).toBe(pushed);
  });

  it("refuses a suggestion below an applied one that moved its lines, when the same text is at its line numbers", async () => {
    const braces = repository.commit(reviewedHead, { "src/braces.rs": { content: "a\n}\nb\n}\n" } });
    repository.branches.set(BRANCH, braces);
    harness.github.pull("peppy", 12).head = braces;
    reviewedHead = braces;
    const ids = await report([
      { title: "Grows", path: "src/braces.rs", start_line: 1, end_line: 1, suggestion: { lines: ["a1", "a2", "a3"] } },
      { title: "Last brace", path: "src/braces.rs", start_line: 4, end_line: 4, suggestion: { lines: ["END"] } },
    ]);
    await apply([ids.Grows ?? ""]);
    const afterFirst = headOfBranch();
    expect(repository.textAt(afterFirst, "src/braces.rs")).toBe("a1\na2\na3\n}\nb\n}\n");

    const response = await apply([ids["Last brace"] ?? ""]);

    expect(response.status).toBe(422);
    expect(await response.text()).toContain("The file changed at these lines, or above them, after the review read them.");
    expect(headOfBranch()).toBe(afterFirst);
  });

  it("applies the two suggestions together when the user selects both", async () => {
    const braces = repository.commit(reviewedHead, { "src/braces.rs": { content: "a\n}\nb\n}\n" } });
    repository.branches.set(BRANCH, braces);
    harness.github.pull("peppy", 12).head = braces;
    reviewedHead = braces;
    const ids = await report([
      { title: "Grows", path: "src/braces.rs", start_line: 1, end_line: 1, suggestion: { lines: ["a1", "a2", "a3"] } },
      { title: "Last brace", path: "src/braces.rs", start_line: 4, end_line: 4, suggestion: { lines: ["END"] } },
    ]);

    const response = await apply([ids.Grows ?? "", ids["Last brace"] ?? ""]);

    expect(response.status).toBe(200);
    expect(repository.textAt(headOfBranch(), "src/braces.rs")).toBe("a1\na2\na3\n}\nb\nEND\n");
  });

  it("answers 409 with a clear page, and applies nothing, when the branch moves during the apply", async () => {
    const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);
    const pushed = repository.commit(reviewedHead, { "README.md": { content: "new readme\n" } });
    repository.branches.set(BRANCH, pushed);

    const response = await apply([ids.A ?? ""]);

    expect(response.status).toBe(409);
    const page = await response.text();
    expect(page).toContain("The branch of peppy#12 got another commit while the service made the commit of the suggestions.");
    expect(page).toContain("No suggestion was applied.");
    expect(headOfBranch()).toBe(pushed);
    expect(await readEvents(env.DB, SET_KEY)).toEqual([]);
  });

  it("is refused with 403 for a user with no write access, before a call that changes GitHub", async () => {
    const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);

    const response = await apply([ids.A ?? ""], READER);

    expect(response.status).toBe(403);
    expect(headOfBranch()).toBe(reviewedHead);
    expect(harness.github.requestsTo("POST", /\/git\//)).toEqual([]);
  });

  it("is refused with 403 when the request does not come from the site", async () => {
    const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);

    const response = await harness.browse(WRITER, applyPath, {
      method: "POST",
      headers: { Origin: "https://evil.example", "Content-Type": "application/x-www-form-urlencoded" },
      body: `finding=${ids.A}`,
    });

    expect(response.status).toBe(403);
    expect(harness.github.requests).toEqual([]);
  });

  it("needs one selected suggestion at least, and a pull request of the set", async () => {
    await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);

    const none = await apply([]);
    const badId = await apply(["../../etc"]);
    const otherPull = await harness.submit(WRITER, `/sets/${SET_KEY}/pulls/peppy/99/apply-suggestions`, [["finding", "f_aaaaaaaaaaaaaaaaaaaa"]]);
    const unknownRepository = await harness.submit(WRITER, `/sets/${SET_KEY}/pulls/linux/12/apply-suggestions`, [["finding", "f_aaaaaaaaaaaaaaaaaaaa"]]);

    expect([none.status, badId.status, otherPull.status, unknownRepository.status]).toEqual([400, 400, 404, 404]);
    expect(await none.text()).toContain("Select one suggestion at least.");
  });

  it("answers 502 and applies nothing when GitHub refuses the commit", async () => {
    const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);
    harness.github.failNext("POST", /\/git\/commits$/, 500);

    const response = await apply([ids.A ?? ""]);

    expect(response.status).toBe(502);
    expect(await response.text()).toContain("GitHub answered HTTP 500 to: write a commit of peppy.");
    expect(headOfBranch()).toBe(reviewedHead);
    expect(await readEvents(env.DB, SET_KEY)).toEqual([]);
  });

  it("answers 502 with the status, not a moved branch, when a ruleset refuses the move of the branch", async () => {
    const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);
    harness.github.failNext("PATCH", /\/git\/refs\/heads\//, 422, 1, '{"message":"Repository rule violations found"}');

    const response = await apply([ids.A ?? ""]);

    expect(response.status).toBe(502);
    const page = await response.text();
    expect(page).toContain("GitHub answered HTTP 422 to: move a branch of peppy.");
    expect(page).not.toContain("got another commit");
    expect(headOfBranch()).toBe(reviewedHead);
    expect(await readEvents(env.DB, SET_KEY)).toEqual([]);
  });

  describe("when the answer of the move of the branch is lost", () => {
    const MOVE = /\/git\/refs\/heads\//;

    // Applies the one suggestion, and expects the answer and the record of an
    // apply whose commit is the head of the branch.
    async function expectApplied(): Promise<void> {
      const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);

      const response = await apply([ids.A ?? ""]);

      const head = headOfBranch();
      expect(head).not.toBe(reviewedHead);
      expect(repository.commits.get(head)?.parent).toBe(reviewedHead);
      expect(response.status).toBe(200);
      expect(await response.text()).toContain(`The commit ${commitLinkOf(head)} on the branch of ${PULL_LINK} applies 1 suggestion:`);
      expect(await readEvents(env.DB, SET_KEY)).toMatchObject([
        { finding_id: ids.A, event_type: "suggestion_applied", commit_sha: head },
      ]);
    }

    it("records the apply when GitHub answers 200 to the move that is sent again", async () => {
      harness.github.loseAnswerOfNext("PATCH", MOVE);

      await expectApplied();

      expect(harness.github.requestsTo("PATCH", MOVE)).toHaveLength(2);
    });

    it("records the apply when GitHub refuses the move that is sent again", async () => {
      harness.github.loseAnswerOfNext("PATCH", MOVE);
      harness.github.failNext("PATCH", MOVE, 422, 1, '{"message":"Update is not a fast forward"}');

      await expectApplied();

      expect(harness.github.requestsTo("PATCH", MOVE)).toHaveLength(2);
    });

    it("records the apply when GitHub moves the branch and each call loses its answer", async () => {
      harness.github.loseAnswerOfNext("PATCH", MOVE, GITHUB_CALL_ATTEMPTS);

      await expectApplied();

      expect(harness.github.requestsTo("PATCH", MOVE)).toHaveLength(GITHUB_CALL_ATTEMPTS);
    });

    it("answers 502 and records nothing when each call gets no answer and the branch did not move", async () => {
      const ids = await report([{ title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } }]);
      harness.github.dropNext("PATCH", MOVE, GITHUB_CALL_ATTEMPTS);

      const response = await apply([ids.A ?? ""]);

      expect(response.status).toBe(502);
      expect(await response.text()).toContain("GitHub gave no usable answer to: move a branch of peppy.");
      expect(headOfBranch()).toBe(reviewedHead);
      expect(await readEvents(env.DB, SET_KEY)).toEqual([]);
    });
  });

  describe("for the script of the set page", () => {
    const suggestionA = { title: "A", path: "src/a.rs", start_line: 2, end_line: 2, suggestion: { lines: ["TWO"] } };

    it("sends each step, then the result with the commit, its pull request and the applied findings", async () => {
      const ids = await report([
        suggestionA,
        { title: "B", path: "src/deep/b.rs", start_line: 1, end_line: 1, suggestion: { lines: ["ALPHA"] } },
      ]);

      const response = await applyWithProgress([ids.A ?? "", ids.B ?? ""]);

      expect(response.status).toBe(200);
      expect(response.headers.get("Content-Type")).toBe("text/event-stream; charset=utf-8");
      expect(response.headers.get("Cache-Control")).toBe("no-store, no-transform");
      const events = await eventsOf(response);
      const head = headOfBranch();
      expect(events.slice(0, -1)).toEqual(steps(...EACH_STEP));
      const result = events.at(-1);
      expect(result).toMatchObject({ type: "result", ok: true, title: "Suggestions applied" });
      if (result?.type !== "result") {
        throw new Error("The last event is not the result.");
      }
      expect([...result.applied].sort()).toEqual([ids.A, ids.B].sort());
      expect(result.html).toContain(`The commit ${commitLinkOf(head)} on the branch of ${PULL_LINK} applies 2 suggestions:`);
      expect(result.html).toContain("The next round of the review reads the commit and judges each finding.");
      expect(result.html).not.toContain("Go back to the set");
      expect(repository.textAt(head, "src/a.rs")).toBe("one\nTWO\nthree\nfour\nfive\nsix\n");
      expect((await readEvents(env.DB, SET_KEY)).map((event) => event.event_type)).toEqual(["suggestion_applied", "suggestion_applied"]);
    });

    it("sends each step before the work of the step ends", async () => {
      const ids = await report([suggestionA]);
      let giveReader: (reader: EventReader) => void = () => undefined;
      const readerOfTest = new Promise<EventReader>((resolve) => {
        giveReader = resolve;
      });
      let giveSeen: (seen: { events: ProgressEvent[]; branch: string }) => void = () => undefined;
      const seenAtMove = new Promise<{ events: ProgressEvent[]; branch: string }>((resolve) => {
        giveSeen = resolve;
      });
      harness.github.runBefore("PATCH", /\/git\/refs\/heads\//, async () => {
        const reader = await readerOfTest;
        const events = await reader.until((event) => event.type === "step" && event.text === APPLY_STEP_TEXTS.move_branch);
        giveSeen({ events, branch: headOfBranch() });
      });

      const response = await applyWithProgress([ids.A ?? ""]);
      const reader = EventReader.of(response);
      giveReader(reader);
      const atMove = await seenAtMove;

      expect(atMove.events).toEqual(steps(...EACH_STEP));
      expect(atMove.branch).toBe(reviewedHead);
      expect(await reader.rest()).toMatchObject([{ type: "result", ok: true, applied: [ids.A] }]);
      expect(headOfBranch()).not.toBe(reviewedHead);
    });

    it("sends the result alone, with the status of the refusal, when the form selects no suggestion", async () => {
      await report([suggestionA]);

      const response = await applyWithProgress([]);

      expect(response.status).toBe(400);
      expect(await eventsOf(response)).toEqual([
        { type: "result", ok: false, title: "Form refused", html: "<p>Select one suggestion at least.</p>", applied: [] },
      ]);
    });

    it("stops after the check of the write access for a user with no write access", async () => {
      const ids = await report([suggestionA]);

      const events = await eventsOf(await applyWithProgress([ids.A ?? ""], READER));

      expect(events).toEqual([
        ...steps("check_access"),
        {
          type: "result",
          ok: false,
          title: "No write access",
          html: "<p>You need write access to the repository peppy for this action.</p>",
          applied: [],
        },
      ]);
      expect(harness.github.requestsTo("POST", /\/git\//)).toEqual([]);
    });

    it("stops after the check of the lines when it refuses each suggestion, and tells the reasons", async () => {
      const ids = await report([{ title: "W", path: ".github/workflows/tests.yml", start_line: 1, end_line: 1, suggestion: { lines: ["name: CI"] } }]);

      const events = await eventsOf(await applyWithProgress([ids.W ?? ""]));

      expect(events.slice(0, -1)).toEqual(steps("check_access", "read_pull", "check_lines"));
      expect(events.at(-1)).toMatchObject({ type: "result", ok: false, title: "No suggestion applied", applied: [] });
      expect(JSON.stringify(events.at(-1))).toContain("The file is a workflow file, which the App cannot change.");
      expect(headOfBranch()).toBe(reviewedHead);
    });

    it("sends a fault of GitHub as the result, after the step that failed", async () => {
      const ids = await report([suggestionA]);
      harness.github.failNext("POST", /\/git\/commits$/, 500);

      const events = await eventsOf(await applyWithProgress([ids.A ?? ""]));

      expect(events).toEqual([
        ...steps("check_access", "read_pull", "check_lines", "write_commit"),
        {
          type: "result",
          ok: false,
          title: "GitHub fault",
          html: "<p>GitHub answered HTTP 500 to: write a commit of peppy.</p>",
          applied: [],
        },
      ]);
      expect(headOfBranch()).toBe(reviewedHead);
      expect(await readEvents(env.DB, SET_KEY)).toEqual([]);
    });
  });
});

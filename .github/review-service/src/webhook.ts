// The events of the App `peppy-open-code-review`, which GitHub sends to
// WEBHOOK_PATH. The service checks the signature of each delivery with the
// webhook secret of the App. When a pull request that a set holds closes,
// merges or opens again, the service reads the pull request from GitHub and
// records its state in each set that holds it, so that the pages and the
// read-only API show the new state at once. The service reads the live state
// and not the state of the event, because GitHub does not promise the order
// of its deliveries, and the store keeps the state of the newest read
// (`recordPullState`). The daily work reads the state too, for a delivery
// that does not arrive.
//
// The answer tells what the service did. The settings of the App show it next
// to each delivery, and an owner of the App can send a delivery that failed
// again.

import { MAX_WEBHOOK_BYTES, ORGANIZATION, isRepositoryName } from "./constants";
import { decodeUtf8 } from "./codec";
import { isGitHubSignature } from "./crypto";
import type { Context } from "./env";
import { GitHubError, installationClient } from "./github";
import { errorResponse, jsonResponse, readBodyBytes } from "./http";
import { ParseError, anyText, integer, looseObject, type Parsed } from "./parse";
import { holdsPull, recordPullState, type GitHubPullState } from "./store";

export const WEBHOOK_PATH = "/api/github/webhook";

const PULL_REQUEST_EVENT = "pull_request";
// The actions of a pull request that change its state on GitHub.
const STATE_ACTIONS: readonly string[] = ["closed", "reopened"];

const pullRequestEvent = looseObject({
  action: anyText,
  repository: looseObject({ name: anyText, owner: looseObject({ login: anyText }) }),
  pull_request: looseObject({ number: integer({ min: 1 }) }),
});

function ignored(reason: string): Response {
  return jsonResponse(200, { result: "ignored", reason });
}

// The event of a pull request in the body, or null when the body is not one.
function parsePullRequestEvent(body: Uint8Array): Parsed<typeof pullRequestEvent> | null {
  const text = decodeUtf8(body);
  if (text === null) {
    return null;
  }
  try {
    return pullRequestEvent(JSON.parse(text) as unknown, "event");
  } catch (error) {
    if (error instanceof SyntaxError || error instanceof ParseError) {
      return null;
    }
    throw error;
  }
}

export async function handleWebhook(context: Context, request: Request): Promise<Response> {
  if (request.method !== "POST") {
    return errorResponse(404, "the service has no such endpoint");
  }
  const body = await readBodyBytes(request, MAX_WEBHOOK_BYTES);
  if (body.outcome === "too_large") {
    return errorResponse(413, `the body must be ${MAX_WEBHOOK_BYTES} bytes at most`);
  }
  const signature = request.headers.get("X-Hub-Signature-256");
  if (!(await isGitHubSignature(body.bytes, signature, context.config.webhookSecret))) {
    return errorResponse(401, "the delivery has no signature of the webhook secret");
  }
  if (request.headers.get("X-GitHub-Event") !== PULL_REQUEST_EVENT) {
    return ignored("the event is not an event of a pull request");
  }
  const event = parsePullRequestEvent(body.bytes);
  if (event === null) {
    return errorResponse(400, "the body is not an event of a pull request");
  }
  const repository = event.repository.name;
  if (event.repository.owner.login !== ORGANIZATION || !isRepositoryName(repository)) {
    return ignored("the repository is not a reviewed repository");
  }
  if (!STATE_ACTIONS.includes(event.action)) {
    return ignored("the action does not change the state of the pull request");
  }
  const number = event.pull_request.number;
  if (!(await holdsPull(context.db, repository, number))) {
    return ignored("no set holds the pull request");
  }
  const { fetch, now } = context.dependencies;
  const checkedAt = now().toISOString();
  let state: GitHubPullState;
  try {
    const client = await installationClient(fetch, context.config.app, now(), {
      repositories: [repository],
      permissions: { pull_requests: "read" },
    });
    state = (await client.getPull(repository, number)).state;
  } catch (error) {
    if (error instanceof GitHubError) {
      return errorResponse(502, error.message);
    }
    throw error;
  }
  const sets = await recordPullState(context.db, { repository, number }, state, checkedAt);
  return jsonResponse(200, { result: "recorded", state, sets });
}

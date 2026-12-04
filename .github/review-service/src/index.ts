// The review service of OpenCodeReview: a Cloudflare Worker with a D1
// database, at https://review.peppy.bot. It stores the rounds and the
// findings of each set, shows them to the members of the allowed teams, and
// writes the summary comment, the commit status and the approval of the App
// on each pull request.

import { handleApi } from "./api";
import { handleBrowser } from "./browser";
import { parseConfig, type Context, type Dependencies, type Env } from "./env";
import { jsonResponse, logFault, withSecurityHeaders } from "./http";
import { READ_API_PREFIX, handleReadApi } from "./read-api";
import { runDailyMaintenance } from "./scheduled";
import { WEBHOOK_PATH, handleWebhook } from "./webhook";

const HEALTH_PATH = "/healthz";
const API_PREFIX = "/api/";

function plainText(status: number, text: string): Response {
  return new Response(text, { status, headers: { "Content-Type": "text/plain; charset=utf-8" } });
}

// Gives what a handler needs, or null when a secret of the Worker is absent.
function contextOf(env: Env, dependencies: Dependencies, execution: ExecutionContext): Context | null {
  const config = parseConfig(env);
  if (config === null) {
    return null;
  }
  return { db: env.DB, config, dependencies, waitUntil: (work) => execution.waitUntil(work) };
}

// The read-only API of the users, the events of the App, the CI endpoints,
// or the site.
function route(context: Context, request: Request, url: URL): Promise<Response> {
  if (url.pathname.startsWith(READ_API_PREFIX)) {
    return handleReadApi(context, request, url);
  }
  if (url.pathname === WEBHOOK_PATH) {
    return handleWebhook(context, request);
  }
  if (url.pathname.startsWith(API_PREFIX)) {
    return handleApi(context, request, url);
  }
  return handleBrowser(context, request, url);
}

async function handleRequest(
  dependencies: Dependencies,
  request: Request,
  env: Env,
  execution: ExecutionContext,
): Promise<Response> {
  const url = new URL(request.url);
  if (url.pathname === HEALTH_PATH) {
    return plainText(200, "ok");
  }
  const context = contextOf(env, dependencies, execution);
  if (context === null) {
    return plainText(503, "The service is not configured.");
  }
  const isApi = url.pathname.startsWith(API_PREFIX);
  try {
    return await route(context, request, url);
  } catch (error) {
    logFault(`${request.method} ${isApi ? "an API route" : "a page"}`, error);
    return isApi
      ? jsonResponse(500, { error: "the service had an internal fault" })
      : plainText(500, "The service had an internal fault.");
  }
}

// Makes the Worker from its dependencies. The Worker of production gets the
// clock, the random source and the `fetch` of the runtime.
export function createService(dependencies: Dependencies): ExportedHandler<Env> {
  return {
    async fetch(request, env, execution) {
      return withSecurityHeaders(await handleRequest(dependencies, request, env, execution));
    },
    async scheduled(controller, env, execution) {
      const context = contextOf(env, dependencies, execution);
      if (context === null) {
        console.error("The service is not configured: the daily work did not run.");
        return;
      }
      const result = await runDailyMaintenance(context, new Date(controller.scheduledTime));
      console.log(`daily work: deleted ${result.deletedSets} sets, checked ${result.checkedPulls} pull requests`);
    },
  };
}

export default createService({
  now: () => new Date(),
  randomBytes: (length) => crypto.getRandomValues(new Uint8Array(length)),
  fetch: (url, request) => fetch(url, request),
});

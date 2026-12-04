// The review service of OpenCodeReview: a Cloudflare Worker with a D1
// database, at https://review.peppy.bot. It stores the rounds and the
// findings of each set, shows them to the members of the allowed teams, and
// writes the summary comment, the commit status and the approval of the App
// on each pull request.

import { handleApi } from "./api";
import { handleBrowser } from "./browser";
import { parseConfig, type Context, type Dependencies, type Env } from "./env";
import { jsonResponse, withSecurityHeaders } from "./http";
import { READ_API_PREFIX, handleReadApi } from "./read-api";
import { runDailyMaintenance } from "./scheduled";

const HEALTH_PATH = "/healthz";
const API_PREFIX = "/api/";

function plainText(status: number, text: string): Response {
  return new Response(text, { status, headers: { "Content-Type": "text/plain; charset=utf-8" } });
}

// Gives what a handler needs, or null when a secret of the Worker is absent.
function contextOf(env: Env, dependencies: Dependencies): Context | null {
  const config = parseConfig(env);
  return config === null ? null : { db: env.DB, config, dependencies };
}

// The read-only API of the users, the CI endpoints, or the site.
function route(context: Context, request: Request, url: URL): Promise<Response> {
  if (url.pathname.startsWith(READ_API_PREFIX)) {
    return handleReadApi(context, request, url);
  }
  if (url.pathname.startsWith(API_PREFIX)) {
    return handleApi(context, request, url);
  }
  return handleBrowser(context, request, url);
}

// The log of a fault holds the type of the fault alone, because the text of
// a fault can hold a part of a request body.
function logFault(place: string, error: unknown): void {
  console.error(`fault in ${place}: ${error instanceof Error ? error.name : typeof error}`);
}

async function handleRequest(dependencies: Dependencies, request: Request, env: Env): Promise<Response> {
  const url = new URL(request.url);
  if (url.pathname === HEALTH_PATH) {
    return plainText(200, "ok");
  }
  const context = contextOf(env, dependencies);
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
    async fetch(request, env) {
      return withSecurityHeaders(await handleRequest(dependencies, request, env));
    },
    async scheduled(controller, env) {
      const context = contextOf(env, dependencies);
      if (context === null) {
        console.error("The service is not configured: the daily work did not run.");
        return;
      }
      const result = await runDailyMaintenance(context, new Date(controller.scheduledTime));
      console.log(
        `daily work: deleted ${result.deletedSets} sets and ${result.deletedTokens} API tokens, ` +
          `checked ${result.checkedPulls} pull requests`,
      );
    },
  };
}

export default createService({
  now: () => new Date(),
  randomBytes: (length) => crypto.getRandomValues(new Uint8Array(length)),
  fetch: (url, request) => fetch(url, request),
});

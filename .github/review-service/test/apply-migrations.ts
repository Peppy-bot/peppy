// Applies the migrations of the service to the D1 database of the tests,
// one time for each test file.

import { applyD1Migrations } from "cloudflare:test";
import { env } from "cloudflare:workers";

await applyD1Migrations(env.DB, env.TEST_MIGRATIONS);

// The tests run in the runtime of Cloudflare Workers. The test runtime gets
// the compatibility settings and the D1 binding of wrangler.json, with a D1
// database of the test process. It gets no secret: each test gives the
// service its own secrets (test/harness.ts). The migrations of the service
// go to the tests in a binding, and test/apply-migrations.ts applies them to
// the database before each test file. A second, empty D1 database
// (MIGRATION_TEST_DB) lets test/migrations.test.ts apply the migrations one
// by one to a store that holds data.

import { readFileSync } from "node:fs";
import path from "node:path";
import { cloudflareTest, readD1Migrations } from "@cloudflare/vitest-plugin";
import { defineConfig } from "vitest/config";

const serviceDirectory = import.meta.dirname;
const wranglerConfig = JSON.parse(readFileSync(path.join(serviceDirectory, "wrangler.json"), "utf8"));

export default defineConfig({
  plugins: [
    cloudflareTest(async () => {
      const [database] = wranglerConfig.d1_databases;
      const migrations = await readD1Migrations(path.join(serviceDirectory, database.migrations_dir));
      return {
        miniflare: {
          compatibilityDate: wranglerConfig.compatibility_date,
          compatibilityFlags: wranglerConfig.compatibility_flags ?? [],
          d1Databases: [database.binding, "MIGRATION_TEST_DB"],
          bindings: { TEST_MIGRATIONS: migrations },
        },
      };
    }),
  ],
  test: {
    include: ["test/**/*.test.ts"],
    setupFiles: ["./test/apply-migrations.ts"],
    // No test and no hook passes or fails by wall time: the tests wait for
    // no time, and the speed of a shared CI runner changes by more than 2x
    // from run to run. The limit of the CI job (`timeout-minutes`) stops a
    // test that hangs.
    testTimeout: 0,
    hookTimeout: 0,
  },
});

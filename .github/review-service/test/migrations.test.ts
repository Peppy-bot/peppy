// The migrations of the store, applied one by one to a database that holds
// data, as the deploy applies a new migration to the database of production.

import { applyD1Migrations } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { expect, it } from "vitest";

it("gives each set of the store the time of its newest change as the time of its newest report", async () => {
  const db = env.MIGRATION_TEST_DB;
  const [first, second] = env.TEST_MIGRATIONS;
  expect([first?.name, second?.name]).toEqual(["0001_review_store.sql", "0002_api_tokens.sql"]);
  await applyD1Migrations(db, env.TEST_MIGRATIONS.slice(0, 1));
  await db
    .prepare(
      `INSERT INTO sets (key, kind, branch, latest_round_number, status, last_run_url, report_revision, created_at, updated_at)
       VALUES ('pull-peppy-12', 'pull', NULL, 1, 'completed', 'https://github.com/Peppy-bot/peppy-superproject/actions/runs/1', 1,
         '2026-05-01T00:00:00.000Z', '2026-05-02T00:00:00.000Z')`,
    )
    .run();

  await applyD1Migrations(db, env.TEST_MIGRATIONS);

  const set = await db.prepare("SELECT last_report_at FROM sets WHERE key = 'pull-peppy-12'").first<{ last_report_at: string }>();
  expect(set?.last_report_at).toBe("2026-05-02T00:00:00.000Z");
  const tokens = await db.prepare("SELECT COUNT(*) AS count FROM api_tokens").first<{ count: number }>();
  expect(tokens?.count).toBe(0);
});

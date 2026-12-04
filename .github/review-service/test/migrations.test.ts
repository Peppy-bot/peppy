// The migrations of the store, applied one by one to a database that holds
// data, as the deploy applies a new migration to the database of production.

import { applyD1Migrations } from "cloudflare:test";
import { env } from "cloudflare:workers";
import { expect, it } from "vitest";

it("gives each set of the store the time of its newest change as the time of its newest report, and drops the API tokens", async () => {
  const db = env.MIGRATION_TEST_DB;
  expect(env.TEST_MIGRATIONS.map((migration) => migration.name)).toEqual([
    "0001_review_store.sql",
    "0002_api_tokens.sql",
    "0003_drop_api_tokens.sql",
  ]);
  await applyD1Migrations(db, env.TEST_MIGRATIONS.slice(0, 1));
  await db
    .prepare(
      `INSERT INTO sets (key, kind, branch, latest_round_number, status, last_run_url, report_revision, created_at, updated_at)
       VALUES ('pull-peppy-12', 'pull', NULL, 1, 'completed', 'https://github.com/Peppy-bot/peppy-superproject/actions/runs/1', 1,
         '2026-05-01T00:00:00.000Z', '2026-05-02T00:00:00.000Z')`,
    )
    .run();
  await applyD1Migrations(db, env.TEST_MIGRATIONS.slice(0, 2));
  await db
    .prepare(
      `INSERT INTO api_tokens (user_id, login, name, token_hash, created_at, expires_at)
       VALUES (501, 'writer', 'laptop', 'hash', '2026-05-01T00:00:00.000Z', '2026-07-30T00:00:00.000Z')`,
    )
    .run();

  await applyD1Migrations(db, env.TEST_MIGRATIONS);

  const set = await db.prepare("SELECT last_report_at FROM sets WHERE key = 'pull-peppy-12'").first<{ last_report_at: string }>();
  expect(set?.last_report_at).toBe("2026-05-02T00:00:00.000Z");
  const { results } = await db.prepare("SELECT name FROM sqlite_master WHERE name LIKE 'api_tokens%'").all<{ name: string }>();
  expect(results).toEqual([]);
});

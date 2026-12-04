// The tests of the deploy configuration, for the test runner of Node.

import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  DATABASE_ID_VARIABLE,
  DEPLOY_CONFIG_NAME,
  PLACEHOLDER_DATABASE_ID,
  deployConfig,
} from "./write-deploy-config.mjs";

const scriptPath = fileURLToPath(new URL("./write-deploy-config.mjs", import.meta.url));
const serviceDirectory = path.dirname(path.dirname(scriptPath));
const baseConfig = JSON.parse(readFileSync(path.join(serviceDirectory, "wrangler.json"), "utf8"));
const DATABASE_ID = "3f2c9a1e-7b64-4d0f-9c1a-5e8b7d6c4a21";

test("the deploy configuration has the identifier of the database and no other change", () => {
  const config = deployConfig(baseConfig, DATABASE_ID);

  assert.equal(config.d1_databases[0].database_id, DATABASE_ID);
  assert.deepEqual(
    { ...config, d1_databases: [{ ...config.d1_databases[0], database_id: PLACEHOLDER_DATABASE_ID }] },
    baseConfig,
  );
  assert.equal(baseConfig.d1_databases[0].database_id, PLACEHOLDER_DATABASE_ID);
});

test("an identifier that is absent, a placeholder or not an identifier is refused", () => {
  for (const databaseId of [undefined, "", PLACEHOLDER_DATABASE_ID, "peppy-open-code-review", `${DATABASE_ID}\n`, DATABASE_ID.toUpperCase()]) {
    assert.throws(() => deployConfig(baseConfig, databaseId), new RegExp(DATABASE_ID_VARIABLE), String(databaseId));
  }
});

test("a configuration with another D1 binding is refused", () => {
  const withoutBinding = { ...baseConfig, d1_databases: [] };
  const withOtherBinding = { ...baseConfig, d1_databases: [{ ...baseConfig.d1_databases[0], binding: "OTHER" }] };
  const withTwoBindings = { ...baseConfig, d1_databases: [baseConfig.d1_databases[0], baseConfig.d1_databases[0]] };

  for (const config of [withoutBinding, withOtherBinding, withTwoBindings, {}]) {
    assert.throws(() => deployConfig(config, DATABASE_ID), /must have the D1 binding DB/);
  }
});

// What the Terraform stack of the service owns is not in the configuration,
// so that a deploy changes none of it: Wrangler changes the routes, the
// custom domains and the cron triggers of a Worker only when the
// configuration names them.
test("the configuration of the repository leaves the domain and the cron to Terraform", () => {
  assert.equal(baseConfig.name, "peppy-open-code-review");
  assert.equal(baseConfig.workers_dev, false);
  assert.equal(baseConfig.preview_urls, false);
  for (const key of ["route", "routes", "triggers", "vars", "env"]) {
    assert.equal(key in baseConfig, false, key);
  }
  assert.deepEqual(
    baseConfig.d1_databases.map((database) => [database.binding, database.database_name, database.migrations_dir]),
    [["DB", "peppy-open-code-review", "migrations"]],
  );
});

// The read-only API gets the GitHub token of its user in the header
// Authorization, and an invocation log can keep the headers of a request.
test("the configuration keeps the logs of the Worker and no invocation log", () => {
  assert.deepEqual(baseConfig.observability, { enabled: true, logs: { invocation_logs: false } });
});

test("the configuration names each secret that the Worker reads", () => {
  const envSource = readFileSync(path.join(serviceDirectory, "src", "env.ts"), "utf8");
  const namesOfWorker = [...envSource.matchAll(/^  ([A-Z][A-Z0-9_]+)\?: string;$/gm)].map((match) => match[1]);

  assert.equal(namesOfWorker.length, 8);
  assert.deepEqual([...baseConfig.secrets.required].sort(), [...namesOfWorker].sort());
});

test("the script writes the configuration to the file of its argument", () => {
  const directory = mkdtempSync(path.join(tmpdir(), "review-service-config-"));
  try {
    const outputPath = path.join(directory, DEPLOY_CONFIG_NAME);
    execFileSync(process.execPath, [scriptPath, outputPath], { env: { ...process.env, [DATABASE_ID_VARIABLE]: DATABASE_ID } });

    assert.deepEqual(JSON.parse(readFileSync(outputPath, "utf8")), deployConfig(baseConfig, DATABASE_ID));
  } finally {
    rmSync(directory, { recursive: true });
  }
});

test("the script fails with the name of the variable when the variable is not set", () => {
  const directory = mkdtempSync(path.join(tmpdir(), "review-service-config-"));
  try {
    const environment = { ...process.env };
    delete environment[DATABASE_ID_VARIABLE];
    const result = spawnSync(process.execPath, [scriptPath, path.join(directory, DEPLOY_CONFIG_NAME)], { env: environment, encoding: "utf8" });

    assert.equal(result.status, 1);
    assert.equal(result.stderr.trim(), `The variable ${DATABASE_ID_VARIABLE} is not set.`);
  } finally {
    rmSync(directory, { recursive: true });
  }
});

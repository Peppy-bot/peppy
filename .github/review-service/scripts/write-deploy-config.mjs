#!/usr/bin/env node
// Writes the Wrangler configuration of a deploy: the configuration of the
// repository (wrangler.json) with the identifier of the D1 database that the
// Terraform stack of the service made. The repository holds no identifier of
// a real database. The deploy job gives the identifier in the variable
// REVIEW_SERVICE_D1_DATABASE_ID.
//
// Usage: node scripts/write-deploy-config.mjs [output file]
// The output file must be in the directory of wrangler.json, because Wrangler
// reads `main` and `migrations_dir` from the directory of its configuration.

import { readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

export const DATABASE_ID_VARIABLE = "REVIEW_SERVICE_D1_DATABASE_ID";
export const DATABASE_BINDING = "DB";
export const PLACEHOLDER_DATABASE_ID = "00000000-0000-0000-0000-000000000000";
export const DEPLOY_CONFIG_NAME = "wrangler.deploy.json";

const DATABASE_ID_PATTERN = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

// Gives the configuration of a deploy. Throws an Error that tells the fault
// when the identifier is not the identifier of a real D1 database, or when
// the configuration does not have the one database binding of the service.
export function deployConfig(baseConfig, databaseId) {
  if (typeof databaseId !== "string" || databaseId === "") {
    throw new Error(`The variable ${DATABASE_ID_VARIABLE} is not set.`);
  }
  if (!DATABASE_ID_PATTERN.test(databaseId) || databaseId === PLACEHOLDER_DATABASE_ID) {
    throw new Error(`The variable ${DATABASE_ID_VARIABLE} is not the identifier of a D1 database.`);
  }
  const databases = baseConfig.d1_databases;
  if (!Array.isArray(databases) || databases.length !== 1 || databases[0].binding !== DATABASE_BINDING) {
    throw new Error(`wrangler.json must have the D1 binding ${DATABASE_BINDING} and no other D1 binding.`);
  }
  return { ...baseConfig, d1_databases: [{ ...databases[0], database_id: databaseId }] };
}

function main() {
  const serviceDirectory = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
  const basePath = path.join(serviceDirectory, "wrangler.json");
  const outputPath = path.resolve(process.argv[2] ?? path.join(serviceDirectory, DEPLOY_CONFIG_NAME));
  const baseConfig = JSON.parse(readFileSync(basePath, "utf8"));
  const config = deployConfig(baseConfig, process.env[DATABASE_ID_VARIABLE]);
  writeFileSync(outputPath, `${JSON.stringify(config, null, 2)}\n`);
  console.log(`Wrote ${outputPath}`);
}

if (process.argv[1] !== undefined && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (error) {
    console.error(error instanceof Error ? error.message : error);
    process.exit(1);
  }
}

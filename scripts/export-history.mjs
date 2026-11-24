#!/usr/bin/env node
// Exports the Store's posted keys, one per line (design 9.2, rollback 9.8: append them to the
// VPS data/posted_jobs.log; duplicates are harmless there).
//
//   ADMIN_TOKEN=… LACOMMU_URL=https://… node scripts/export-history.mjs [out]
//
// Without `out` the lines go to stdout.

import { writeFileSync } from "node:fs";

import { admin, expectAdminOk } from "./common.mjs";

const out = process.argv[2];
const text = expectAdminOk("history export", await admin("GET", "/admin/history/export"));
const count = text.split("\n").filter((line) => line.length > 0).length;
if (out) {
  writeFileSync(out, text);
  process.stderr.write(`Wrote ${count} key(s) to ${out}\n`);
} else {
  process.stdout.write(text);
  process.stderr.write(`${count} key(s)\n`);
}

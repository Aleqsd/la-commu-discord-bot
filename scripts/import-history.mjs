#!/usr/bin/env node
// Imports a posted_jobs.log into the Store's duplicate history (design 9.4).
//
//   node scripts/import-history.mjs <file> --dry-run
//   ADMIN_TOKEN=… LACOMMU_URL=https://… node scripts/import-history.mjs <file>
//
// Lines are read like the Python bot read them (universal newlines, Python strip, blanks
// skipped) and stored verbatim. The import is an upsert to "posted", so running it again is safe.
// Unique lines are sent in chunks of 200 (m7); each chunk is retried up to 3 times.

import { readFileSync } from "node:fs";

import { admin, die, expectAdminOk, historyLines, sleep } from "./common.mjs";

const CHUNK = 200;
const RETRIES = 3;

const args = process.argv.slice(2);
const dryRun = args.includes("--dry-run");
const file = args.find((a) => !a.startsWith("--"));
if (!file) die("usage: import-history.mjs <file> [--dry-run]");

const lines = historyLines(readFileSync(file, "utf8"));
const unique = [...new Set(lines)];
process.stdout.write(`${file}: ${lines.length} non-blank line(s), ${unique.length} unique\n`);
if (dryRun) process.exit(0);

async function importChunk(chunk, n, total) {
  for (let attempt = 0; ; attempt += 1) {
    let answer;
    try {
      answer = await admin("POST", "/admin/history/import", {
        body: chunk.join("\n"),
        contentType: "text/plain; charset=utf-8",
      });
    } catch (e) {
      answer = { status: 0, text: e.message };
    }
    const transient = answer.status === 0 || answer.status === 429 || answer.status >= 500;
    if (answer.status === 200 || !transient || attempt >= RETRIES) {
      return JSON.parse(expectAdminOk(`chunk ${n}/${total}`, answer));
    }
    process.stderr.write(`chunk ${n}/${total}: HTTP ${answer.status}, retrying\n`);
    await sleep(1000 * 2 ** attempt);
  }
}

const chunks = [];
for (let i = 0; i < unique.length; i += CHUNK) chunks.push(unique.slice(i, i + CHUNK));
let upserted = 0;
for (const [i, chunk] of chunks.entries()) {
  const result = await importChunk(chunk, i + 1, chunks.length);
  upserted += result.upserted;
  process.stdout.write(`chunk ${i + 1}/${chunks.length}: received=${result.received} unique=${result.unique} upserted=${result.upserted}\n`);
}
const count = JSON.parse(expectAdminOk("history count", await admin("GET", "/admin/history/count")));
process.stdout.write(`Imported ${unique.length} unique line(s), ${upserted} new; the Store now holds posted=${count.posted} reserved=${count.reserved}\n`);

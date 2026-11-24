#!/usr/bin/env node
// Drives the gate probes of design 5.7.4 through the admin routes (F12). CPU time is read in
// Workers Logs (`cpuTime`), not here.
//
//   ADMIN_TOKEN=… LACOMMU_URL=https://… node scripts/probe.mjs <spec.json>
//       POST /admin/probe. The spec is {pages: [url | {"synthetic": "adversarial"|"dense"|"spa"}],
//       images: [url], openai: "canned"|"real", accept_encoding?: "default"|"identity"}.
//   … node scripts/probe.mjs --cpu <iterations> <http|queue|do>
//       POST /admin/probe/cpu: a calibrated busy loop in the HTTP handler, a queue consumer or the DO.
//   … node scripts/probe.mjs --get <probe id>
//       GET /admin/probe/{id}: sources, issues, jobs and page debug data.

import { readFileSync } from "node:fs";

import { admin, die, expectAdminOk } from "./common.mjs";

function show(text) {
  try {
    process.stdout.write(`${JSON.stringify(JSON.parse(text), null, 2)}\n`);
  } catch {
    process.stdout.write(`${text}\n`);
  }
}

const [first, second, third] = process.argv.slice(2);
if (!first) die("usage: probe.mjs <spec.json> | --cpu <iterations> <http|queue|do> | --get <id>");

if (first === "--cpu") {
  const iterations = Number(second);
  if (!Number.isSafeInteger(iterations) || iterations < 0) die("--cpu needs a whole number of iterations");
  const where = third || "http";
  if (!["http", "queue", "do"].includes(where)) die("where must be http, queue or do");
  show(expectAdminOk("cpu probe", await admin("POST", "/admin/probe/cpu", {
    body: JSON.stringify({ iterations, where }),
    contentType: "application/json",
  })));
} else if (first === "--get") {
  if (!second) die("--get needs a probe id");
  show(expectAdminOk("probe view", await admin("GET", `/admin/probe/${encodeURIComponent(second)}`)));
} else {
  const spec = readFileSync(first, "utf8");
  try {
    JSON.parse(spec);
  } catch (e) {
    die(`${first} is not JSON: ${e.message}`);
  }
  show(expectAdminOk("probe", await admin("POST", "/admin/probe", { body: spec, contentType: "application/json" })));
}

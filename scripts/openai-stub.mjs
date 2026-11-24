#!/usr/bin/env node
// Local development only (design 9.1): a stand-in for `POST /v1/responses` so `wrangler dev`
// runs offline and spends nothing. Point the Worker at it with DEV_MODE=1 and
// OPENAI_BASE_URL=http://127.0.0.1:<port>/v1 in .dev.vars.
//
//   node scripts/openai-stub.mjs [--port 8788] [--status <code>] [--empty]
//
// Every answer is a completed Responses object whose output text is {"jobs": [...]}: three jobs
// (art, dev, game_design) whose job_url is the source the prompt names, so the same reference
// always yields the same jobs (handy to check dedupe). `--empty` answers {"jobs": []};
// `--status 500` answers an OpenAI-style error with that status. `GET /_requests` lists what
// was received (model, source, sizes); the Authorization header is checked, never printed.

import { createServer } from "node:http";

const args = process.argv.slice(2);
function option(name, fallback) {
  const i = args.indexOf(name);
  return i >= 0 && i + 1 < args.length ? args[i + 1] : fallback;
}
const PORT = Number(option("--port", "8788"));
const FORCED_STATUS = Number(option("--status", "0"));
const EMPTY = args.includes("--empty");

const received = [];
let counter = 0;

function sourceOf(request) {
  const parts = [];
  for (const message of request.input || []) {
    if (typeof message.content === "string") parts.push(message.content);
    else for (const part of message.content || []) if (part.text) parts.push(part.text);
  }
  const text = parts.join("\n");
  const match = text.match(/^Source (?:URL|Reference): (\S+)/m);
  return match ? match[1] : "";
}

function jobsFor(source) {
  if (EMPTY) return [];
  const common = {
    company_name: "Stub Studio",
    job_url: source,
    contract_type: "Full-time",
    description_summary: "Canned job from scripts/openai-stub.mjs.",
  };
  return [
    { ...common, job_title: "Environment Artist", location: "Lyon, France", work_model: "Hybrid",
      seniority: "Senior", remote_friendly: true, skills: ["Unreal Engine 5", "Substance"], team: "art" },
    { ...common, job_title: "Gameplay Programmer", location: "Remote", work_model: "Remote",
      seniority: "Mid", remote_friendly: true, skills: ["C++", "Gameplay Ability System"], team: "dev" },
    { ...common, job_title: "Level Designer", location: "Paris, France", work_model: "Onsite",
      seniority: "Junior", remote_friendly: false, skills: ["Blockout", "Scripting"], team: "game_design" },
  ];
}

function reply(res, status, body) {
  res.writeHead(status, { "Content-Type": "application/json" });
  res.end(JSON.stringify(body));
}

const server = createServer((req, res) => {
  const chunks = [];
  req.on("data", (chunk) => chunks.push(chunk));
  req.on("end", () => {
    if (req.method === "GET" && req.url === "/_requests") return reply(res, 200, received);
    if (req.method === "GET" && req.url === "/health") return reply(res, 200, { status: "ok" });
    if (req.method !== "POST" || !req.url.endsWith("/responses")) {
      return reply(res, 404, { error: { message: "Unknown route", type: "invalid_request_error" } });
    }
    const authorized = /^Bearer \S+$/.test(req.headers.authorization || "");
    let request;
    try {
      request = JSON.parse(Buffer.concat(chunks).toString("utf8"));
    } catch {
      return reply(res, 400, { error: { message: "Invalid JSON body", type: "invalid_request_error" } });
    }
    counter += 1;
    const source = sourceOf(request);
    received.push({
      n: counter,
      model: request.model,
      source,
      bytes: Buffer.concat(chunks).length,
      store: request.store,
      format: request.text?.format?.type,
      authorized,
    });
    process.stdout.write(`🤖 stub request ${counter}: model=${request.model} source=${source}\n`);
    if (!authorized) {
      return reply(res, 401, { error: { message: "Missing bearer token", type: "invalid_request_error" } });
    }
    if (FORCED_STATUS) {
      return reply(res, FORCED_STATUS, {
        error: { message: `Stub error ${FORCED_STATUS}`, type: "server_error", code: null },
      });
    }
    const text = JSON.stringify({ jobs: jobsFor(source) });
    return reply(res, 200, {
      id: `resp_stub_${String(counter).padStart(6, "0")}`,
      object: "response",
      created_at: Math.floor(Date.now() / 1000),
      status: "completed",
      model: request.model,
      output: [{
        id: `msg_stub_${String(counter).padStart(6, "0")}`,
        type: "message",
        status: "completed",
        role: "assistant",
        content: [{ type: "output_text", text, annotations: [] }],
      }],
      usage: { input_tokens: 1000, output_tokens: 200, total_tokens: 1200 },
    });
  });
});

server.listen(PORT, "127.0.0.1", () => {
  process.stdout.write(`OpenAI stub listening on http://127.0.0.1:${PORT}/v1\n`);
});

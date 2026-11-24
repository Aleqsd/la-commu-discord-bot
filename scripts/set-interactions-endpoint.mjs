#!/usr/bin/env node
// The application's Interactions Endpoint URL (design 9.2, 9.5 step 8, 9.8).
//
//   DISCORD_BOT_TOKEN=… node scripts/set-interactions-endpoint.mjs --show
//       The current URL, the verify_key and whether the bot is public (warns when it is).
//   DISCORD_BOT_TOKEN=… node scripts/set-interactions-endpoint.mjs --verify-key
//       Only the verify_key, to pipe into `npx wrangler secret put DISCORD_PUBLIC_KEY`.
//   DISCORD_BOT_TOKEN=… node scripts/set-interactions-endpoint.mjs <https://…/interactions>
//       Checks that <origin>/health answers 200, then PATCHes the URL. Discord validates it with
//       a PING and an invalid signature before accepting it.
//   DISCORD_BOT_TOKEN=… node scripts/set-interactions-endpoint.mjs --unset
//       Clears the URL (rollback to the gateway bot, design 9.8).

import { die, discord, expectOk, OPS_USER_AGENT } from "./common.mjs";

const arg = process.argv[2];
if (!arg) die("usage: set-interactions-endpoint.mjs --show | --verify-key | --unset | <https url>");

async function application() {
  return expectOk("GET /applications/@me", await discord("GET", "/applications/@me"));
}

async function patch(url) {
  const answer = await discord("PATCH", "/applications/@me", { interactions_endpoint_url: url });
  const app = expectOk("PATCH /applications/@me", answer);
  process.stdout.write(`Discord accepted it: interactions_endpoint_url = ${JSON.stringify(app.interactions_endpoint_url ?? null)}\n`);
}

if (arg === "--show") {
  const app = await application();
  process.stdout.write(`application:               ${app.id} (${app.name})\n`);
  process.stdout.write(`interactions_endpoint_url: ${app.interactions_endpoint_url || "(none: gateway only)"}\n`);
  process.stdout.write(`verify_key:                ${app.verify_key}\n`);
  process.stdout.write(`bot_public:                ${app.bot_public}\n`);
  if (app.bot_public) {
    process.stdout.write("⚠️ The bot is public: anyone can add it to a server. Turn \"Public Bot\" off in the Developer Portal.\n");
  }
} else if (arg === "--verify-key") {
  const app = await application();
  process.stdout.write(app.verify_key);
} else if (arg === "--unset") {
  await patch("");
} else {
  let url;
  try {
    url = new URL(arg);
  } catch {
    die(`Not a URL: ${arg}`);
  }
  if (url.protocol !== "https:") die("Discord only accepts an https URL.");
  const health = `${url.origin}/health`;
  let response;
  try {
    response = await fetch(health, { headers: { "User-Agent": OPS_USER_AGENT } });
  } catch (e) {
    die(`${health} is unreachable: ${e.message}`);
  }
  const body = await response.text();
  if (response.status !== 200) die(`${health} answered HTTP ${response.status} ${body}: fix the Worker first.`);
  process.stdout.write(`${health} -> 200 ${body}\n`);
  await patch(url.toString());
}

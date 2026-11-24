#!/usr/bin/env node
// Registers the /jobbot command (design 9.2, spec 3.1) from scripts/commands.json: the same
// payload the VPS bot synced at start, as an idempotent bulk overwrite.
//
//   DISCORD_BOT_TOKEN=… node scripts/register-commands.mjs [--guild ID] [--dry-run]
//
// --guild registers a guild command (instant, for tests) instead of the global one.
// --dry-run prints what would be sent and calls nothing.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { die, discord, expectOk } from "./common.mjs";

const args = process.argv.slice(2);
const guildIndex = args.indexOf("--guild");
const guild = guildIndex >= 0 ? args[guildIndex + 1] : undefined;
if (guildIndex >= 0 && !/^\d+$/.test(guild || "")) die("--guild needs a numeric guild id");
const dryRun = args.includes("--dry-run");

const commandsPath = join(dirname(fileURLToPath(import.meta.url)), "commands.json");
const commands = JSON.parse(readFileSync(commandsPath, "utf8"));
const route = (app) => (guild ? `/applications/${app}/guilds/${guild}/commands` : `/applications/${app}/commands`);

if (dryRun) {
  process.stdout.write(`Would PUT ${route("{application_id}")} with ${commands.length} command(s):\n`);
  for (const command of commands) {
    const subs = (command.options || []).map((o) => o.name).join(", ");
    process.stdout.write(`  /${command.name} (${subs})\n`);
  }
  process.exit(0);
}

const app = expectOk("GET /applications/@me", await discord("GET", "/applications/@me"));
const registered = expectOk(`PUT ${route(app.id)}`, await discord("PUT", route(app.id), commands));
process.stdout.write(`Registered ${registered.length} command(s) for application ${app.id}${guild ? ` in guild ${guild}` : " (global)"}:\n`);
for (const command of registered) {
  const subs = (command.options || []).map((o) => o.name).join(", ");
  process.stdout.write(`  /${command.name} id=${command.id} (${subs})\n`);
}

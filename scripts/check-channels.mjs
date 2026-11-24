#!/usr/bin/env node
// Checks the team channels of JOB_TEAM_CHANNEL_IDS (design 9.2, 9.5 step 5) and prints the value
// to use for JOBBOT_GUILD_IDS.
//
//   DISCORD_BOT_TOKEN=… JOB_TEAM_CHANNEL_IDS=art:1,game_design:2,dev:3,others:4 node scripts/check-channels.mjs
//
// The mapping is parsed like the Worker does (spec 2.1): art, game_design, dev and others first,
// extra teams appended, team names lowercased with spaces as `_`.

import { die, discord, pyStrip, requireEnv } from "./common.mjs";

function parseTeams(raw) {
  const teams = new Map(["art", "game_design", "dev", "others"].map((t) => [t, 0n]));
  for (const item of raw.split(",")) {
    if (!pyStrip(item)) continue;
    const colon = item.indexOf(":");
    const team = colon >= 0 ? item.slice(0, colon) : item;
    const id = pyStrip(colon >= 0 ? item.slice(colon + 1) : "");
    const key = pyStrip(team).toLowerCase().replaceAll(" ", "_");
    if (!key || !id) continue;
    // Python int(): an optional sign, digits with single `_` separators between them.
    if (!/^[+-]?\d+(?:_\d+)*$/.test(id)) die(`Invalid channel ID '${id}' for team '${key}'.`);
    const value = BigInt(id.replace(/^\+/, "").replaceAll("_", ""));
    if (value <= 0n) die(`Channel ID for team '${key}' must be a positive integer.`);
    teams.set(key, value);
  }
  const missing = [...teams].filter(([, id]) => id <= 0n).map(([team]) => team);
  if (missing.length) {
    die(`Provide numeric IDs for all team channels via JOB_TEAM_CHANNEL_IDS. Missing: ${missing.join(", ")}`);
  }
  return teams;
}

const teams = parseTeams(requireEnv("JOB_TEAM_CHANNEL_IDS"));
const guilds = new Set();
let failures = 0;
for (const [team, id] of teams) {
  const answer = await discord("GET", `/channels/${id}`);
  if (answer.status === 200) {
    const channel = answer.data;
    guilds.add(channel.guild_id);
    process.stdout.write(`✅ ${team.padEnd(12)} ${id} → #${channel.name} (guild ${channel.guild_id})\n`);
  } else {
    failures += 1;
    const detail = typeof answer.data === "string" ? answer.data : JSON.stringify(answer.data);
    process.stdout.write(`⚠️ ${team.padEnd(12)} ${id} → HTTP ${answer.status} ${detail}\n`);
  }
}
if (guilds.size === 1) {
  process.stdout.write(`\nJOBBOT_GUILD_IDS=${[...guilds][0]}\n`);
} else if (guilds.size > 1) {
  process.stdout.write(`\n⚠️ The channels belong to ${guilds.size} guilds: JOBBOT_GUILD_IDS=${[...guilds].join(",")}\n`);
}
if (failures) process.exit(1);

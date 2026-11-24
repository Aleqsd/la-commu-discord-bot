#!/usr/bin/env node
// Local development only (design 9.1, 7.3): an Ed25519 test key and signed fake interactions for
// `wrangler dev`. Nothing here talks to Discord.
//
//   node scripts/dev-interaction.mjs keygen [--force]
//       Writes the private key to .dev-keys/interaction-key.pem (gitignored) and prints the
//       public hex key to put in DISCORD_PUBLIC_KEY in .dev.vars.
//   node scripts/dev-interaction.mjs pubkey
//       Prints the public hex key of the existing private key.
//   node scripts/dev-interaction.mjs send ping|status|post <reference>|preview <reference>|raw <command>
//       [--url http://127.0.0.1:8787] [--guild ID | --no-guild] [--user ID] [--username NAME]
//       [--perms N] [--tamper] [--age-min M] [--id SNOWFLAKE]
//       Signs the interaction (timestamp + body) and POSTs it to {url}/interactions, then prints
//       the status and the answer. `--tamper` flips one signature digit (expect 401).

import { createPrivateKey, createPublicKey, generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const KEY_FILE = join(ROOT, ".dev-keys", "interaction-key.pem");
const DISCORD_EPOCH_MS = 1420070400000n;
// Must equal `glue::discord_http::DRY_RUN_GUILD_ID`: the dry run reports the configured channels
// in this guild when JOBBOT_GUILD_IDS is unset.
const DEV_GUILD_ID = "100000000000000001";
const DEV_APPLICATION_ID = "100000000000000002";
const DEV_CHANNEL_ID = "100000000000000003";
const DEV_USER_ID = "100000000000000004";

function die(message) {
  process.stderr.write(`${message}\n`);
  process.exit(1);
}

function publicHex(privateKey) {
  const der = createPublicKey(privateKey).export({ format: "der", type: "spki" });
  return der.subarray(der.length - 32).toString("hex");
}

function loadKey() {
  if (!existsSync(KEY_FILE)) die("No dev key yet: run `node scripts/dev-interaction.mjs keygen` first.");
  return createPrivateKey(readFileSync(KEY_FILE));
}

function keygen(force) {
  if (existsSync(KEY_FILE) && !force) {
    process.stdout.write(`${publicHex(loadKey())}\n`);
    process.stderr.write(`(existing key ${KEY_FILE}; --force replaces it)\n`);
    return;
  }
  const { privateKey } = generateKeyPairSync("ed25519");
  mkdirSync(dirname(KEY_FILE), { recursive: true });
  writeFileSync(KEY_FILE, privateKey.export({ format: "pem", type: "pkcs8" }), { mode: 0o600 });
  process.stdout.write(`${publicHex(privateKey)}\n`);
  process.stderr.write(`Private key written to ${KEY_FILE}; put the line above in DISCORD_PUBLIC_KEY.\n`);
}

/** A snowflake created `ageMs` ago (T0 of the interaction). */
function snowflake(ageMs) {
  const ms = BigInt(Date.now() - ageMs) - DISCORD_EPOCH_MS;
  const low = BigInt(randomBytes(2).readUInt16BE(0) & 0x3fffff);
  return ((ms << 22n) | low).toString();
}

function parseArgs(argv) {
  const options = { positional: [] };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const next = () => {
      i += 1;
      if (i >= argv.length) die(`${arg} needs a value`);
      return argv[i];
    };
    switch (arg) {
      case "--url": options.url = next(); break;
      case "--guild": options.guild = next(); break;
      case "--no-guild": options.noGuild = true; break;
      case "--user": options.user = next(); break;
      case "--username": options.username = next(); break;
      case "--perms": options.perms = next(); break;
      case "--tamper": options.tamper = true; break;
      case "--age-min": options.ageMin = Number(next()); break;
      case "--id": options.id = next(); break;
      case "--force": options.force = true; break;
      default: options.positional.push(arg);
    }
  }
  return options;
}

function interaction(kind, options) {
  const ageMs = Math.round((options.ageMin || 0) * 60_000);
  const base = {
    id: options.id || snowflake(ageMs),
    application_id: DEV_APPLICATION_ID,
    token: `dev-${randomBytes(24).toString("hex")}`,
    version: 1,
  };
  if (kind === "ping") return { ...base, type: 1 };
  const [command, ...rest] = options.positional.slice(1);
  let sub;
  if (command === "status") {
    sub = { type: 1, name: "status", options: [] };
  } else if (command === "post" || command === "preview") {
    const reference = rest.join(" ");
    if (!reference) die(`send ${command} needs a reference`);
    sub = { type: 1, name: command, options: [{ type: 3, name: "reference", value: reference }] };
  } else if (command === "raw") {
    sub = { type: 1, name: rest[0] || "unknown", options: [] };
  } else {
    die("send ping|status|post <reference>|preview <reference>|raw <command>");
  }
  const user = {
    id: options.user || DEV_USER_ID,
    username: options.username || "dev-user",
    discriminator: "0",
    global_name: "Dev User",
  };
  const payload = {
    ...base,
    type: 2,
    channel_id: DEV_CHANNEL_ID,
    data: { id: "100000000000000005", name: "jobbot", type: 1, options: [sub] },
  };
  if (options.noGuild) {
    payload.user = user;
  } else {
    payload.guild_id = options.guild || DEV_GUILD_ID;
    payload.member = { user, permissions: options.perms || "0", roles: [] };
  }
  return payload;
}

async function send(options) {
  const kind = options.positional[1];
  if (!kind) die("send ping|status|post <reference>|preview <reference>|raw <command>");
  const payload = interaction(kind === "ping" ? "ping" : "command", options);
  const body = JSON.stringify(payload);
  const timestamp = Math.floor(Date.now() / 1000).toString();
  let signature = sign(null, Buffer.from(timestamp + body), loadKey()).toString("hex");
  if (options.tamper) {
    signature = (signature[0] === "0" ? "1" : "0") + signature.slice(1);
  }
  const base = (options.url || process.env.LACOMMU_URL || "http://127.0.0.1:8787").replace(/\/+$/, "");
  const response = await fetch(`${base}/interactions`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      "X-Signature-Ed25519": signature,
      "X-Signature-Timestamp": timestamp,
      "User-Agent": "Discord-Interactions/1.0 (+https://discord.com)",
    },
    body,
  });
  const text = await response.text();
  process.stdout.write(`interaction ${payload.id} -> HTTP ${response.status}\n${text}\n`);
}

const options = parseArgs(process.argv.slice(2));
switch (options.positional[0]) {
  case "keygen":
    keygen(Boolean(options.force));
    break;
  case "pubkey":
    process.stdout.write(`${publicHex(loadKey())}\n`);
    break;
  case "send":
    await send(options);
    break;
  default:
    die("usage: dev-interaction.mjs keygen [--force] | pubkey | send ping|status|post <ref>|preview <ref>|raw <cmd> [options]");
}

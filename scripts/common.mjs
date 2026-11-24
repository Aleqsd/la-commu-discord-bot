// Shared helpers of the operator scripts (design 9.2). Secrets are read from the environment and
// never printed: only statuses, ids, names and Discord's or the Worker's answers are shown.

export const DISCORD_API = "https://discord.com/api/v10";
// Discord blocks clients without a valid User-Agent (PD 3.1).
export const DISCORD_USER_AGENT = "DiscordBot (https://github.com/Aleqsd/la-commu-discord-bot, 2.0.0)";
// workers.dev runs Browser Integrity Check, which answers default library User-Agents with
// error 1010 before the Worker runs (m13).
export const OPS_USER_AGENT = "la-commu-ops/2.0 (+https://github.com/Aleqsd/la-commu-discord-bot)";
// The local `npm run dev` address, used when LACOMMU_URL is unset.
export const LOCAL_WORKER_URL = "http://127.0.0.1:8787";

export function die(message) {
  process.stderr.write(`${message}\n`);
  process.exit(1);
}

export function requireEnv(name) {
  const value = process.env[name];
  if (!value || !value.trim()) die(`${name} is not set in the environment.`);
  return value.trim();
}

/** Python `str.isspace()` characters (Unicode 15.1), for `str.strip()` semantics. */
const PY_SPACE = new Set([
  0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x1c, 0x1d, 0x1e, 0x1f, 0x20, 0x85, 0xa0, 0x1680,
  0x2000, 0x2001, 0x2002, 0x2003, 0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200a,
  0x2028, 0x2029, 0x202f, 0x205f, 0x3000,
]);

/** Python `str.strip()` (no argument). */
export function pyStrip(text) {
  const chars = Array.from(text);
  let start = 0;
  let end = chars.length;
  while (start < end && PY_SPACE.has(chars[start].codePointAt(0))) start += 1;
  while (end > start && PY_SPACE.has(chars[end - 1].codePointAt(0))) end -= 1;
  return chars.slice(start, end).join("");
}

/**
 * The lines of a history file as Python reads them in text mode (universal newlines: `\r\n`,
 * `\r` or `\n`), stripped, blanks dropped (`PostHistory._read_entries`).
 */
export function historyLines(text) {
  return text
    .split(/\r\n|\r|\n/)
    .map(pyStrip)
    .filter((line) => line.length > 0);
}

/** One call to the Discord API with the bot token. Returns `{status, data}`. */
export async function discord(method, path, body) {
  const token = requireEnv("DISCORD_BOT_TOKEN");
  const headers = { "User-Agent": DISCORD_USER_AGENT, Authorization: `Bot ${token}` };
  if (body !== undefined) headers["Content-Type"] = "application/json";
  const response = await fetch(`${DISCORD_API}${path}`, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await response.text();
  let data = text;
  if ((response.headers.get("content-type") || "").startsWith("application/json") && text) {
    try {
      data = JSON.parse(text);
    } catch {
      data = text;
    }
  }
  return { status: response.status, data };
}

/** Exits with Discord's answer when a call failed. */
export function expectOk(what, answer) {
  if (answer.status >= 200 && answer.status < 300) return answer.data;
  const detail = typeof answer.data === "string" ? answer.data : JSON.stringify(answer.data);
  die(`${what} failed: HTTP ${answer.status} ${detail}`);
}

/** The Worker's base URL (`LACOMMU_URL`, default the local dev server). */
export function workerUrl() {
  const raw = (process.env.LACOMMU_URL || LOCAL_WORKER_URL).trim().replace(/\/+$/, "");
  try {
    return new URL(raw).toString().replace(/\/+$/, "");
  } catch {
    die(`LACOMMU_URL is not a URL: ${raw}`);
  }
}

/** One admin call to the Worker (`Authorization: Bearer ADMIN_TOKEN`). Returns `{status, text}`. */
export async function admin(method, path, { body, contentType } = {}) {
  const token = requireEnv("ADMIN_TOKEN");
  const headers = { "User-Agent": OPS_USER_AGENT, Authorization: `Bearer ${token}` };
  if (contentType) headers["Content-Type"] = contentType;
  const response = await fetch(`${workerUrl()}${path}`, { method, headers, body });
  return { status: response.status, text: await response.text() };
}

/** Exits when an admin call failed (a 404 means a wrong URL or token: admin routes hide). */
export function expectAdminOk(what, answer) {
  if (answer.status === 200) return answer.text;
  const hint = answer.status === 404 ? " (wrong LACOMMU_URL or ADMIN_TOKEN?)" : "";
  die(`${what} failed: HTTP ${answer.status}${hint} ${answer.text}`);
}

export function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

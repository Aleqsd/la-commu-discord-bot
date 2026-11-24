// Downloads the benchmark pages listed in bench/pages.json into bench/pages/ (gitignored), checks
// their SHA-256, and builds the derived pages (the first 1 MB of a page, and an SPA-like page with
// a 1 MB inline JSON state). Pages come from Wayback Machine snapshots ("id_" URLs return the
// archived bytes unchanged), so the pinned hashes stay valid.
//
// usage: node bench/fetch-pages.mjs [--pin]
//   --pin  download again and record the snapshot URLs, sizes and hashes in pages.json
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const pagesDir = join(here, "pages");
const manifestPath = join(here, "pages.json");
const USER_AGENT = "la-commu-bench/2.0 (+https://github.com/Aleqsd/la-commu-discord-bot)";

const sha256 = (buf) => createHash("sha256").update(buf).digest("hex");

/** Builds the SPA-like page: a ~1 MB `__NEXT_DATA__` JSON state inserted after `</head>\n`. */
export function buildSpa(base, jsonBytes) {
  const marker = Buffer.from("</head>\n");
  const at = base.indexOf(marker);
  if (at < 0) throw new Error("no </head> in the base page");
  const desc = "Lorem ipsum dolor sit amet, <b>consectetur</b> adipiscing elit ".repeat(3);
  const jobs = [];
  let size = 0;
  for (let i = 0; size < jsonBytes; i++) {
    const item = JSON.stringify({ id: i, title: `Développeur·se Rust senior ${i}`, company: `ACME ${i}`, desc, tags: ["rust", "wasm", "cloud"] });
    jobs.push(item);
    size += Buffer.byteLength(item) + 2;
  }
  const script = Buffer.from(`<script id="__NEXT_DATA__" type="application/json">{"props": {"pageProps": {"jobs": [${jobs.join(", ")}]}}}</script>`);
  const head = base.subarray(0, at + marker.length);
  return Buffer.concat([head, script, base.subarray(at + marker.length)]);
}

async function download(url) {
  const res = await fetch(url, { headers: { "user-agent": USER_AGENT }, redirect: "follow" });
  if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`);
  return { body: Buffer.from(await res.arrayBuffer()), finalUrl: res.url };
}

export async function fetchPages({ pin = false } = {}) {
  const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  mkdirSync(pagesDir, { recursive: true });
  const files = {};
  for (const page of manifest.pages) {
    const file = join(pagesDir, `${page.name}.html`);
    if (!pin && existsSync(file) && sha256(readFileSync(file)) === page.sha256) {
      files[page.name] = file;
      continue;
    }
    const source = pin ? page.snapshot_request : page.url;
    const { body, finalUrl } = await download(source);
    const hash = sha256(body);
    if (pin) {
      Object.assign(page, { url: finalUrl, sha256: hash, bytes: body.length });
    } else if (hash !== page.sha256) {
      throw new Error(`${page.name}: SHA-256 ${hash} does not match pages.json (${page.sha256}); run with --pin to re-pin`);
    }
    writeFileSync(file, body);
    files[page.name] = file;
    console.log(`fetched ${page.name}: ${body.length} B from ${pin ? finalUrl : source}`);
  }
  for (const page of manifest.derived) {
    const file = join(pagesDir, `${page.name}.html`);
    const base = readFileSync(files[page.from]);
    const body = page.kind === "head" ? base.subarray(0, page.head_bytes) : buildSpa(base, page.json_bytes);
    const hash = sha256(body);
    if (pin) {
      Object.assign(page, { sha256: hash, bytes: body.length });
    } else if (hash !== page.sha256) {
      throw new Error(`${page.name}: SHA-256 ${hash} does not match pages.json (${page.sha256})`);
    }
    writeFileSync(file, body);
    files[page.name] = file;
  }
  if (pin) writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n");
  return { manifest, files };
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  fetchPages({ pin: process.argv.includes("--pin") }).catch((e) => {
    console.error(`fetch-pages: ${e.message}`);
    process.exit(1);
  });
}

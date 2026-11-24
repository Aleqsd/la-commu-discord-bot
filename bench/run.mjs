// Gate 5.7.1 (`npm run bench`): builds bench/extract-wasm for wasm32 (release profile, then
// wasm-opt -O3 like worker-build), gets the pages, and runs three benchmarks in V8:
//   warm                (bench.mjs)              per page: median and max of repeated calls, in 3
//                                                separate processes; each value is the median of the 3
//                                                processes' values, so a slowdown of the machine during
//                                                one process does not decide the result
// Timed work: the extraction of phase 1 (`wb_extract`). The warm median of the extraction
// followed by the links section, which phase 2 builds, is reported beside it (not gated).
//   cold                (bench-cold.mjs)         a fresh process per call, no warm-up
//   cold after warm-up  (bench-cold-warmup.mjs)  fresh process, isolate warm-up, 200 ms wait, first call
// Also reported, not gated: the five-step warm-up of design 5.5 (`core::warmup::run_full`,
// bench-warmup.mjs, one fresh process per call), which edge gate 5.7.4 d may switch on.
// Pass criteria: warm median <= 2.0 ms and max <= 3.0 ms per page; warm-up <= 5 ms; first
// extraction after the warm-up <= 4 ms; no regression over 20 % against bench/baseline.json (a
// value regresses when it is more than 20 % and more than 0.25 ms above the baseline: 0.25 ms is
// the spread of the cold medians between quiet runs on the reference desktop).
//
// usage: node bench/run.mjs [--update-baseline] [--skip-build] [--runs N]
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { fetchPages } from "./fetch-pages.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const root = join(here, "..");
const resultsDir = join(here, "results");
const pagesDir = join(here, "pages");
const args = process.argv.slice(2);
// Cold processes per page: the first extraction after the warm-up spreads by about 30 % between
// processes (V8's background tier-up may or may not finish during the wait), so its median needs
// this many to hold within the regression check.
const COLD_RUNS = Number(args.includes("--runs") ? args[args.indexOf("--runs") + 1] : 15);
const WARM_PROCESSES = 3;
const LIMITS = { warmMedian: 2.0, warmMax: 3.0, warmup: 5.0, afterWarmup: 4.0, regression: 0.2, slackMs: 0.25 };
// The feature list worker-build 0.9.0 passes to wasm-opt.
const WASM_OPT_FEATURES = [
  "--enable-mutable-globals", "--enable-sign-ext", "--enable-nontrapping-float-to-int", "--enable-bulk-memory",
  "--enable-multivalue", "--enable-reference-types", "--enable-exception-handling",
];

function findWasmOpt() {
  if (process.env.WASM_OPT && existsSync(process.env.WASM_OPT)) return process.env.WASM_OPT;
  const exe = process.platform === "win32" ? "wasm-opt.exe" : "wasm-opt";
  const probe = spawnSync(exe, ["--version"], { encoding: "utf8" });
  if (probe.status === 0) return exe;
  const caches = [
    process.env.LOCALAPPDATA && join(process.env.LOCALAPPDATA, "worker-build"),
    join(homedir(), ".cache", "worker-build"),
    join(homedir(), "Library", "Caches", "worker-build"),
    process.env.LOCALAPPDATA && join(process.env.LOCALAPPDATA, ".wasm-pack"),
  ].filter(Boolean);
  for (const dir of caches) {
    if (!existsSync(dir)) continue;
    for (const sub of readdirSync(dir).filter((d) => d.startsWith("wasm-opt")).sort().reverse()) {
      const candidate = join(dir, sub, "bin", exe);
      if (existsSync(candidate)) return candidate;
    }
  }
  return null;
}

function build() {
  mkdirSync(resultsDir, { recursive: true });
  const raw = join(root, "target", "wasm32-unknown-unknown", "release", "extract_wasm.wasm");
  if (!args.includes("--skip-build")) {
    const r = spawnSync("cargo", ["build", "-p", "extract-wasm", "--release", "--target", "wasm32-unknown-unknown"], {
      cwd: root,
      stdio: "inherit",
    });
    if (r.status !== 0) throw new Error("cargo build of bench/extract-wasm failed");
  }
  const wasmOpt = findWasmOpt();
  if (!wasmOpt) {
    console.warn("wasm-opt not found (set WASM_OPT): benchmarking the module without wasm-opt");
    return { wasm: raw, wasmOpt: null };
  }
  const out = join(resultsDir, "extract_wasm.opt.wasm");
  const r = spawnSync(wasmOpt, ["-O3", ...WASM_OPT_FEATURES, raw, "-o", out], { stdio: "inherit" });
  if (r.status !== 0) throw new Error("wasm-opt failed");
  return { wasm: out, wasmOpt };
}

function writeSynthetic(wasm, manifest) {
  const ex = new WebAssembly.Instance(new WebAssembly.Module(readFileSync(wasm)), {}).exports;
  const out = [];
  for (const page of manifest.synthetic) {
    const ptr = ex.wb_synthetic(page.kind, page.bytes);
    const len = Number(ex.wb_last_len());
    const file = join(pagesDir, `${page.name}.html`);
    writeFileSync(file, Buffer.from(new Uint8Array(ex.memory.buffer, ptr, len)));
    out.push({ name: page.name, file, base: page.base });
  }
  return out;
}

function nodeJson(script, scriptArgs) {
  const r = spawnSync(process.execPath, [join(here, script), ...scriptArgs], { encoding: "utf8", maxBuffer: 1 << 24 });
  if (r.status !== 0) throw new Error(`${script} failed:\n${r.stderr}`);
  return r.stdout.trim().split(/\r?\n/).filter(Boolean).map((line) => JSON.parse(line));
}

const median = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return s.length % 2 ? s[s.length >> 1] : (s[s.length / 2 - 1] + s[s.length / 2]) / 2;
};
const fmt = (x) => x.toFixed(2).padStart(6);

async function main() {
  const { wasm, wasmOpt } = build();
  const { manifest, files } = await fetchPages();
  const list = [
    ...manifest.pages.map((p) => ({ name: p.name, file: files[p.name], base: p.base })),
    ...manifest.derived.map((p) => ({ name: p.name, file: files[p.name], base: p.base })),
    ...writeSynthetic(wasm, manifest),
  ];
  const listPath = join(resultsDir, "pages-list.json");
  writeFileSync(listPath, JSON.stringify(list, null, 2));

  const warmRuns = Array.from({ length: WARM_PROCESSES }, () => nodeJson("bench.mjs", [wasm, listPath]));
  const warm = Object.fromEntries(
    list.map((page) => {
      const rs = warmRuns.map((run) => run.find((r) => r.page === page.name));
      const mid = (key) => median(rs.map((r) => r[key]));
      return [page.name, { bytes: rs[0].bytes, first: mid("first"), median: mid("median"), max: mid("max"), section_median: mid("section_median") }];
    }),
  );
  const rows = [];
  const warmups = [];
  for (const page of list) {
    const cold = Array.from({ length: COLD_RUNS }, () => nodeJson("bench-cold.mjs", [wasm, page.file, page.base])[0]);
    const after = Array.from({ length: COLD_RUNS }, () => nodeJson("bench-cold-warmup.mjs", [wasm, page.file, page.base])[0]);
    warmups.push(...after.map((a) => a.warmup));
    rows.push({
      page: page.name,
      bytes: warm[page.name].bytes,
      warm_first: warm[page.name].first,
      warm_median: warm[page.name].median,
      warm_max: warm[page.name].max,
      warm_with_section_median: warm[page.name].section_median,
      cold_first_median: median(cold.map((c) => c.first)),
      cold_first_max: Math.max(...cold.map((c) => c.first)),
      cold_compile_median: median(cold.map((c) => c.compileMs)),
      after_warmup_median: median(after.map((a) => a.first)),
      after_warmup_max: Math.max(...after.map((a) => a.first)),
    });
  }
  const warmupMedian = median(warmups);
  const warmupMax = Math.max(...warmups);
  const fullWarmups = Array.from({ length: COLD_RUNS }, () => nodeJson("bench-warmup.mjs", [wasm, "wb_warmup_full"])[0].ms);
  const fullWarmupMedian = median(fullWarmups);

  const failures = [];
  console.log(
    `\nwasm: ${wasm}${wasmOpt ? " (wasm-opt -O3)" : " (no wasm-opt)"}; node ${process.version}; ` +
      `warm: median of ${WARM_PROCESSES} processes; ${COLD_RUNS} cold runs per page`,
  );
  console.log("page             bytes     warm med   warm max  cold 1st med  cold 1st max  after warm-up med  max      (+ links section, warm med)");
  for (const r of rows) {
    console.log(
      `${r.page.padEnd(14)} ${String(r.bytes).padStart(8)} ${fmt(r.warm_median)} ms ${fmt(r.warm_max)} ms ` +
        `${fmt(r.cold_first_median)} ms   ${fmt(r.cold_first_max)} ms      ${fmt(r.after_warmup_median)} ms ${fmt(r.after_warmup_max)} ms` +
        `   (${fmt(r.warm_with_section_median)} ms)`,
    );
    if (r.warm_median > LIMITS.warmMedian) failures.push(`${r.page}: warm median ${r.warm_median.toFixed(2)} ms > ${LIMITS.warmMedian} ms`);
    if (r.warm_max > LIMITS.warmMax) failures.push(`${r.page}: warm max ${r.warm_max.toFixed(2)} ms > ${LIMITS.warmMax} ms`);
    if (r.after_warmup_median > LIMITS.afterWarmup)
      failures.push(`${r.page}: first extraction after warm-up ${r.after_warmup_median.toFixed(2)} ms > ${LIMITS.afterWarmup} ms`);
  }
  console.log(`warm-up (core::warmup::run): median ${warmupMedian.toFixed(2)} ms, max ${warmupMax.toFixed(2)} ms`);
  console.log(
    `five-step warm-up (core::warmup::run_full, not gated; edge gate 5.7.4 d): median ${fullWarmupMedian.toFixed(2)} ms, ` +
      `max ${Math.max(...fullWarmups).toFixed(2)} ms`,
  );
  if (warmupMedian > LIMITS.warmup) failures.push(`warm-up ${warmupMedian.toFixed(2)} ms > ${LIMITS.warmup} ms`);

  const baselinePath = join(here, "baseline.json");
  const current = { pages: Object.fromEntries(rows.map((r) => [r.page, { warm_median: r.warm_median, after_warmup_median: r.after_warmup_median }])), warmup_median: warmupMedian };
  if (existsSync(baselinePath) && !args.includes("--update-baseline")) {
    const base = JSON.parse(readFileSync(baselinePath, "utf8"));
    const check = (what, now, was) => {
      if (was === undefined) return;
      if (now > was * (1 + LIMITS.regression) && now - was > LIMITS.slackMs)
        failures.push(`${what}: ${now.toFixed(2)} ms is more than 20 % above the baseline ${was.toFixed(2)} ms`);
    };
    for (const r of rows) {
      const b = base.pages?.[r.page];
      if (!b) continue;
      check(`${r.page} warm median`, r.warm_median, b.warm_median);
      check(`${r.page} first after warm-up`, r.after_warmup_median, b.after_warmup_median);
    }
    check("warm-up", warmupMedian, base.warmup_median);
  } else {
    writeFileSync(baselinePath, JSON.stringify({ recorded: new Date().toISOString(), node: process.version, ...current }, null, 2) + "\n");
    console.log(`baseline written to ${baselinePath}`);
  }
  writeFileSync(
    join(resultsDir, "latest.json"),
    JSON.stringify(
      { date: new Date().toISOString(), node: process.version, wasm_opt: Boolean(wasmOpt), rows, warmupMedian, warmupMax, fullWarmupMedian, failures },
      null,
      2,
    ),
  );
  if (failures.length) {
    console.log(`\nFAIL\n- ${failures.join("\n- ")}`);
    process.exit(1);
  }
  console.log("\nPASS: every criterion of gate 5.7.1 is met");
}

main().catch((e) => {
  console.error(`bench: ${e.message}`);
  process.exit(1);
});

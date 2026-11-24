// Warm timings: one fresh instance per page, a first call, then RUNS timed calls of the extraction
// (gated) and RUNS timed calls of the extraction followed by the links section (reported only).
// usage: node bench/bench.mjs <extract_wasm.wasm> <pages-list.json>
// pages-list.json: [{"name", "file", "base"}]; prints one JSON line per page.
import { readFileSync } from "node:fs";

const [wasmPath, listPath] = process.argv.slice(2);
const RUNS = Number(process.env.BENCH_RUNS || 21);
const mod = new WebAssembly.Module(readFileSync(wasmPath));
const pages = JSON.parse(readFileSync(listPath, "utf8"));

for (const page of pages) {
  const ex = new WebAssembly.Instance(mod, {}).exports;
  const put = (bytes) => {
    const ptr = ex.wb_alloc(bytes.length);
    new Uint8Array(ex.memory.buffer, ptr, bytes.length).set(bytes);
    return ptr;
  };
  const body = readFileSync(page.file);
  const base = Buffer.from(page.base);
  const bodyPtr = put(body);
  const basePtr = put(base);
  const call = () => ex.wb_extract(bodyPtr, body.length, basePtr, base.length, basePtr, base.length);
  let t0 = performance.now();
  const check = call();
  const first = performance.now() - t0;
  const times = [];
  for (let i = 0; i < RUNS; i++) {
    t0 = performance.now();
    call();
    times.push(performance.now() - t0);
  }
  times.sort((a, b) => a - b);
  const withSection = [];
  for (let i = 0; i < RUNS; i++) {
    t0 = performance.now();
    ex.wb_extract_section(bodyPtr, body.length, basePtr, base.length, basePtr, base.length);
    withSection.push(performance.now() - t0);
  }
  withSection.sort((a, b) => a - b);
  console.log(
    JSON.stringify({
      page: page.name,
      bytes: body.length,
      check,
      first,
      median: times[RUNS >> 1],
      max: times[RUNS - 1],
      section_median: withSection[RUNS >> 1],
    }),
  );
}

// One cold measurement per process with the isolate warm-up of design 5.5: instantiate, run the
// warm-up (`core::warmup::run`, as `#[event(start)]` does: the 64 KB synthetic extraction and the
// OpenAI request bodies), wait 200 ms (standing for the DO call and the page
// download), then time the first real extraction.
// usage: node bench/bench-cold-warmup.mjs <extract_wasm.wasm> <page.html> <base url>
import { readFileSync } from "node:fs";
import { setTimeout as sleep } from "node:timers/promises";

const [wasmPath, pagePath, baseUrl] = process.argv.slice(2);
const mod = new WebAssembly.Module(readFileSync(wasmPath));
const ex = new WebAssembly.Instance(mod, {}).exports;
let t0 = performance.now();
ex.wb_warmup();
const warmup = performance.now() - t0;
await sleep(200);
const put = (buf) => {
  const ptr = ex.wb_alloc(buf.length);
  new Uint8Array(ex.memory.buffer, ptr, buf.length).set(buf);
  return ptr;
};
const body = readFileSync(pagePath);
const base = Buffer.from(baseUrl);
const bodyPtr = put(body);
const basePtr = put(base);
t0 = performance.now();
ex.wb_extract(bodyPtr, body.length, basePtr, base.length, basePtr, base.length);
const first = performance.now() - t0;
console.log(JSON.stringify({ warmup, first }));

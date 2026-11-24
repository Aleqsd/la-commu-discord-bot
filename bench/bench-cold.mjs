// One cold measurement per process (a fresh isolate, no warm-up): compile and instantiate the
// module, then time the first and the second extraction of one page.
// usage: node bench/bench-cold.mjs <extract_wasm.wasm> <page.html> <base url>
import { readFileSync } from "node:fs";

const [wasmPath, pagePath, baseUrl] = process.argv.slice(2);
const bytes = readFileSync(wasmPath);
let t0 = performance.now();
const mod = new WebAssembly.Module(bytes);
const compileMs = performance.now() - t0;
const ex = new WebAssembly.Instance(mod, {}).exports;
const put = (buf) => {
  const ptr = ex.wb_alloc(buf.length);
  new Uint8Array(ex.memory.buffer, ptr, buf.length).set(buf);
  return ptr;
};
const body = readFileSync(pagePath);
const base = Buffer.from(baseUrl);
const bodyPtr = put(body);
const basePtr = put(base);
const call = () => ex.wb_extract(bodyPtr, body.length, basePtr, base.length, basePtr, base.length);
t0 = performance.now();
call();
const first = performance.now() - t0;
t0 = performance.now();
call();
const second = performance.now() - t0;
console.log(JSON.stringify({ compileMs, first, second }));

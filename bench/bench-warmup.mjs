// One cold measurement per process of a warm-up export alone: instantiate, then time the call.
// `wb_warmup_full` (`core::warmup::run_full`, the five steps of design 5.5) is timed this way
// and reported beside the gated warm-up, for edge gate 5.7.4 d.
// usage: node bench/bench-warmup.mjs <extract_wasm.wasm> [export, default wb_warmup_full]
import { readFileSync } from "node:fs";

const [wasmPath, name = "wb_warmup_full"] = process.argv.slice(2);
const ex = new WebAssembly.Instance(new WebAssembly.Module(readFileSync(wasmPath)), {}).exports;
const t0 = performance.now();
ex[name]();
console.log(JSON.stringify({ export: name, ms: performance.now() - t0 }));

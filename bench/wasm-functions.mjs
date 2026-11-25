// Lists the biggest function bodies of a wasm module and, with --max-bytes, fails when one is
// bigger. V8 compiles a wasm function whole, on its first call (Liftoff: a 165 KB body took
// 5-6 ms on the reference desktop), so an oversized function is paid by the first invocation of
// every isolate that reaches it, whatever part of it runs. The queue flows stay apart for this
// (`core::flow::boxed`); the CI checks the Worker module after the dry run.
// Names are shown when the module has a name section (`wasm-opt -g`, see Cargo.toml).
//
// usage: node bench/wasm-functions.mjs <module.wasm> [--top N] [--max-bytes N]
import { readFileSync } from "node:fs";

const args = process.argv.slice(2);
const option = (name, fallback) => {
  const i = args.indexOf(name);
  return i >= 0 ? Number(args[i + 1]) : fallback;
};
const path = args.find((a, i) => !a.startsWith("--") && !(i > 0 && args[i - 1].startsWith("--")));
if (!path) {
  console.error("usage: node bench/wasm-functions.mjs <module.wasm> [--top N] [--max-bytes N]");
  process.exit(2);
}
const top = option("--top", 10);
const maxBytes = option("--max-bytes", Infinity);

const bytes = readFileSync(path);
let pos = 8;
const leb = () => {
  let result = 0;
  let shift = 0;
  for (;;) {
    const b = bytes[pos++];
    result += (b & 0x7f) * 2 ** shift;
    shift += 7;
    if (b < 0x80) return result;
  }
};
const skipName = () => {
  const n = leb();
  pos += n;
};
const skipLimits = () => {
  const flags = leb();
  leb();
  if (flags & 1) leb();
};

let imported = 0;
const sizes = [];
const names = new Map();
if (bytes.readUInt32LE(0) !== 0x6d736100) throw new Error(`${path} is not a wasm module`);
while (pos < bytes.length) {
  const id = bytes[pos++];
  const size = leb();
  const end = pos + size;
  if (id === 2) {
    // Imports: only functions take an index in the function space before the module's own.
    for (let n = leb(); n > 0; n--) {
      skipName();
      skipName();
      const kind = bytes[pos++];
      if (kind === 0) {
        imported++;
        leb();
      } else if (kind === 1) {
        pos++;
        skipLimits();
      } else if (kind === 2) {
        skipLimits();
      } else if (kind === 3) {
        pos += 2;
      } else if (kind === 4) {
        pos++;
        leb();
      } else {
        throw new Error(`unknown import kind ${kind}`);
      }
    }
  } else if (id === 10) {
    for (let n = leb(); n > 0; n--) {
      const body = leb();
      sizes.push(body);
      pos += body;
    }
  } else if (id === 0) {
    const nameLen = leb();
    const section = bytes.toString("utf8", pos, pos + nameLen);
    pos += nameLen;
    if (section === "name") {
      while (pos < end) {
        const sub = bytes[pos++];
        const subSize = leb();
        const subEnd = pos + subSize;
        if (sub === 1) {
          for (let n = leb(); n > 0; n--) {
            const index = leb();
            const len = leb();
            names.set(index, bytes.toString("utf8", pos, pos + len));
            pos += len;
          }
        }
        pos = subEnd;
      }
    }
  }
  pos = end;
}

const rows = sizes.map((body, i) => ({ index: imported + i, body })).sort((a, b) => b.body - a.body);
const total = sizes.reduce((a, b) => a + b, 0);
console.log(`${path}: ${sizes.length} functions, ${total} body bytes`);
for (const { index, body } of rows.slice(0, top)) {
  console.log(`${String(body).padStart(8)}  #${index}  ${names.get(index) ?? ""}`.trimEnd());
}
const over = rows.filter((r) => r.body > maxBytes);
if (over.length) {
  console.log(
    `\nFAIL: ${over.length} function(s) over ${maxBytes} bytes. V8 compiles each whole on its first call; ` +
      "split it (a flow awaited from one place is inlined into its caller: box it as core::flow::boxed does)",
  );
  process.exit(1);
}

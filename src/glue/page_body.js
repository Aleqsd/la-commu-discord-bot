// Page bodies for `src/glue/page_client.rs` (design 5.1, M1).
//
// `readBody` collects a fetch() body on the runtime's side into one Uint8Array of at most `limit`
// bytes, which then crosses into wasm in one copy: no stream chunk crosses on its own.
// `readAtLeast` (workerd's extension of the BYOB reader) fills the buffer without waking
// JavaScript for each network chunk. The first buffer has room for the expected size plus one
// byte, so a body of that size ends without growing it; it doubles as needed, never past `limit`.
// When the body reaches `limit`, the rest of the stream is cancelled unread.

const MIN_FIRST_BUFFER = 64 * 1024;

export async function readBody(stream, limit, sizeHint) {
  const reader = stream.getReader({ mode: "byob" });
  let buffer = new ArrayBuffer(Math.min(limit, Math.max(sizeHint, MIN_FIRST_BUFFER) + 1));
  let filled = 0;
  let reads = 0;
  while (filled < limit) {
    if (filled === buffer.byteLength) {
      const grown = new ArrayBuffer(Math.min(limit, filled * 2));
      new Uint8Array(grown).set(new Uint8Array(buffer));
      buffer = grown;
    }
    const view = new Uint8Array(buffer, filled);
    const { value, done } = await reader.readAtLeast(view.byteLength, view);
    reads += 1;
    buffer = value.buffer; // the read transferred the buffer: keep using its new owner
    filled += value.byteLength;
    if (done) {
      return { bytes: new Uint8Array(buffer, 0, filled), reads };
    }
  }
  reader.cancel().catch(() => {});
  return { bytes: new Uint8Array(buffer, 0, filled), reads };
}

// Drops a body unread (redirects, refused responses).
export function cancelBody(stream) {
  try {
    stream.cancel().catch(() => {});
  } catch {
    // Already locked or released: nothing left to cancel.
  }
}

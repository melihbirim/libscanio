// Runs the command away from the page, so that the page stays usable. The page
// ends this worker to cancel.

import { run } from "./wasi.js";
import { generate } from "./sample.js";

const HEAD = 4 << 20; // as much of the output as the page shows
const PIECE = 4 << 20; // read from a file at once
const MAX_OUTPUT = 1 << 30;

const files = new Map(); // name → { size, read }
let module;

/** A file of the user's disk, read as needed. The last piece is kept, because the command reads in small steps. */
function fromBlob(blob) {
  const reader = new FileReaderSync();
  let start = 0, piece = new Uint8Array(0);
  return {
    size: blob.size,
    read(at, length) {
      if (at < start || at >= start + piece.length) {
        piece = new Uint8Array(reader.readAsArrayBuffer(blob.slice(at, at + PIECE)));
        start = at;
      }
      return piece.subarray(at - start, at - start + length);
    },
  };
}

function runCommand(args) {
  const blobs = [], errors = [], head = [];
  let pieces = [], held = 0, size = 0, headSize = 0;
  const stdout = (bytes) => {
    size += bytes.length;
    if (size > MAX_OUTPUT) throw new Error("The result is larger than 1 GB, which is too much for a page. Use --where, --columns or --limit, or run the command on your machine.");
    if (headSize < HEAD) { const part = bytes.subarray(0, HEAD - headSize); head.push(part); headSize += part.length; }
    pieces.push(bytes); held += bytes.length;
    // The browser can keep a Blob on the disk.
    if (held > 16 << 20) { blobs.push(new Blob(pieces)); pieces = []; held = 0; }
  };
  const start = performance.now();
  const { code, memory } = run(module, { args, files, stdout, stderr: (bytes) => errors.push(bytes) });
  const ms = performance.now() - start;
  const text = async (parts) => new Blob(parts).text();
  return Promise.all([text(head), text(errors)]).then(([shown, stderr]) =>
    ({ code, memory, ms, size, shown, whole: size === headSize, stderr, output: new Blob([...blobs, ...pieces]) }));
}

const actions = {
  async start() { module = await WebAssembly.compileStreaming(fetch("scanio.wasm")); },
  add({ name, blob }) { files.set(name, fromBlob(blob)); },
  remove({ name }) { files.delete(name); },
  sample({ json }) { return new Blob(generate(json)); },
  run({ args }) { return runCommand(args); },
};

onmessage = async ({ data: { id, action, ...options } }) => {
  try { postMessage({ id, result: await actions[action](options) }); }
  catch (e) { postMessage({ id, error: e.message || String(e) }); }
};

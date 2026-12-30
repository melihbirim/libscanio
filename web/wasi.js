// What the `scanio` command needs from an operating system, for one run: its
// arguments, files to read, and somewhere to write. Files are read piece by
// piece as the command asks for them, never as a whole.

const BADF = 8, NOENT = 44, IO = 29, NOTSUP = 58, SPIPE = 70;
const CHAR = 2, DIR = 3, FILE = 4;
const ROOT = 3; // the descriptor of "/"

class Exit extends Error {
  constructor(code) { super(`exit ${code}`); this.code = code; }
}

/**
 * Runs the command and returns its exit code.
 *   args            without the program's name
 *   files           Map of name to { size, read(position, length) → Uint8Array }
 *   stdout, stderr  called with a private copy of what was written
 */
export function run(module, { args, files, stdout, stderr }) {
  const enc = new TextEncoder(), dec = new TextDecoder();
  const argv = ["scanio", ...args].map((a) => enc.encode(a + "\0"));
  const open = new Map(); // descriptor → { file, at }
  let next = ROOT + 1, failure = null, memory;
  // The buffer is replaced when the memory grows: never keep a view.
  const u8 = () => new Uint8Array(memory.buffer);
  const dv = () => new DataView(memory.buffer);
  const lookup = (p, n) => files.get(dec.decode(u8().subarray(p, p + n)).replace(/^(\.?\/)+/, ""));

  const stat = (buf, type, size) => {
    u8().fill(0, buf, buf + 64);
    dv().setUint8(buf + 16, type);
    dv().setBigUint64(buf + 24, 1n, true);
    dv().setBigUint64(buf + 32, BigInt(size), true);
    return 0;
  };
  const buffers = (iovs, n) => Array.from({ length: n }, (_, i) => [dv().getUint32(iovs + 8 * i, true), dv().getUint32(iovs + 8 * i + 4, true)]);

  const wasi = {
    args_sizes_get(count, size) {
      dv().setUint32(count, argv.length, true);
      dv().setUint32(size, argv.reduce((sum, a) => sum + a.length, 0), true);
      return 0;
    },
    args_get(list, buf) {
      for (const a of argv) { dv().setUint32(list, buf, true); u8().set(a, buf); list += 4; buf += a.length; }
      return 0;
    },
    environ_sizes_get(count, size) { dv().setUint32(count, 0, true); dv().setUint32(size, 0, true); return 0; },
    environ_get() { return 0; },
    fd_prestat_get(fd, buf) {
      if (fd !== ROOT) return BADF;
      dv().setUint32(buf, 0, true); dv().setUint32(buf + 4, 1, true);
      return 0;
    },
    fd_prestat_dir_name(fd, p) { u8()[p] = 47; return 0; },
    fd_fdstat_get(fd, buf) {
      if (fd > ROOT && !open.has(fd)) return BADF;
      u8().fill(0, buf, buf + 24);
      dv().setUint8(buf, fd === ROOT ? DIR : fd < ROOT ? CHAR : FILE);
      // No rights to seek or tell on 0 to 2 would make them a terminal.
      dv().setBigUint64(buf + 8, 0xffffffffffffffffn, true);
      dv().setBigUint64(buf + 16, 0xffffffffffffffffn, true);
      return 0;
    },
    fd_filestat_get(fd, buf) {
      if (fd < ROOT) return stat(buf, CHAR, 0);
      if (fd === ROOT) return stat(buf, DIR, 0);
      return open.has(fd) ? stat(buf, FILE, open.get(fd).file.size) : BADF;
    },
    path_filestat_get(fd, flags, p, n, buf) {
      const file = lookup(p, n);
      return file ? stat(buf, FILE, file.size) : NOENT;
    },
    path_open(dir, dirflags, p, n, oflags, rights, inherited, fdflags, out) {
      const file = lookup(p, n);
      if (!file) return NOENT;
      if (oflags) return NOTSUP; // read only
      open.set(next, { file, at: 0 });
      dv().setUint32(out, next++, true);
      return 0;
    },
    fd_close(fd) { return open.delete(fd) ? 0 : BADF; },
    fd_seek(fd, offset, whence, result) {
      const f = open.get(fd);
      if (!f) return fd < ROOT ? SPIPE : BADF;
      f.at = [0, f.at, f.file.size][whence] + Number(offset);
      dv().setBigUint64(result, BigInt(f.at), true);
      return 0;
    },
    fd_read(fd, iovs, n, result) {
      const f = open.get(fd);
      if (!f && fd !== 0) return BADF;
      let total = 0;
      for (const [p, length] of f ? buffers(iovs, n) : []) {
        const want = Math.min(length, f.file.size - f.at);
        if (want <= 0) break;
        let data;
        try { data = f.file.read(f.at, want); } catch (e) { failure = e; return IO; }
        u8().set(data, p);
        f.at += data.length; total += data.length;
        if (data.length < length) break;
      }
      dv().setUint32(result, total, true);
      return 0;
    },
    fd_write(fd, iovs, n, result) {
      if (fd !== 1 && fd !== 2) return BADF;
      let total = 0;
      for (const [p, length] of buffers(iovs, n)) {
        if (length) (fd === 1 ? stdout : stderr)(u8().slice(p, p + length));
        total += length;
      }
      dv().setUint32(result, total, true);
      return 0;
    },
    clock_time_get(id, precision, out) { dv().setBigUint64(out, BigInt(Math.round(performance.now() * 1e6)), true); return 0; },
    random_get(p, n) { crypto.getRandomValues(u8().subarray(p, p + n)); return 0; },
    proc_exit(code) { throw new Exit(code); },
  };

  const instance = new WebAssembly.Instance(module, { wasi_snapshot_preview1: wasi });
  memory = instance.exports.memory;
  let code = 0;
  try { instance.exports._start(); } catch (e) { if (!(e instanceof Exit)) throw e; code = e.code; }
  if (failure) throw failure;
  return { code, memory: memory.buffer.byteLength };
}

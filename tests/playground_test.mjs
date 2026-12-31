// The browser build of the command against the native one: same output, same
// messages, same exit code. Also how the page splits a command line.
//
//   cargo build --release && scripts/build-playground.sh && node tests/playground_test.mjs

import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { generate, SCHEMA } from "../web/sample.js";
import { fileArgument, quote, split } from "../web/shell.js";
import { run } from "../web/wasi.js";

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");
const native = path.join(root, "target/release/scanio");
const module = new WebAssembly.Module(fs.readFileSync(path.join(root, "target/playground/scanio.wasm")));
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "playground-"));

const files = new Map();
function add(name, data) {
  const file = path.join(dir, name);
  fs.writeFileSync(file, data);
  const fd = fs.openSync(file);
  files.set(name, {
    size: fs.fstatSync(fd).size,
    // Short reads are allowed, and a browser has them at the end of a piece.
    read(at, length) { const b = Buffer.alloc(Math.min(length, 100_003)); return b.subarray(0, fs.readSync(fd, b, 0, b.length, at)); },
  });
}
add("orders.csv", Buffer.concat(generate(false, 200_000)));
add("orders.ndjson", Buffer.concat(generate(true, 200_000)));
add("schema.json", SCHEMA);
add("my file.csv", 'first name,"a,b"\r\nx,"say ""hi"""\r\nü,2\r\n');
add("stats", "a,b\n1,2\n");
add("list.json", '{"data": {"items": [\n{"a": 1, "b": {"c": null}},\n{"a": "x\\ny"}\n]}}');
add("broken.ndjson", '{"a": 1}\n{"a": 2,}\n');
add("quote.csv", 'a,b\n1,"2\n');
add("empty.csv", "");
add("ba.csv", "b,a\n3,4\n");
add("lines.csv", 'a,"b\nc"\n1,"x\r\ny"\n2,"\n"\n');

const commands = [
  ...["orders.csv", "orders.ndjson"].flatMap((f) => {
    const country = f.endsWith("csv") ? "country" : "customer.country";
    return [
      f, `${f} --count`, `${f} --limit 100`, `stats ${f}`, `freq ${f} ${country}`, `top ${f} amount`,
      `top ${f} amount --limit 3 --where "category = toys"`,
      `${f} --count --where "amount > 900 AND ${country} IN (US, DE)"`,
      `${f} --where "category = books AND amount > 900" --columns order_id,amount`,
      `${f} --not --where "amount > 1" --format ndjson`,
      `${f} --group-by ${country} --agg amount`, `${f} --format ndjson --limit 1000`,
      `${f} --validate schema.json`, `${f} --validate schema.json --invalid`, `${f} --limit 30 --format table`,
      `${f} --where "nope = 1"`,
    ];
  }),
  `stats "my file.csv"`, `'my file.csv' --columns "first name"`, "./stats", "stats stats",
  "list.json --at data.items", "list.json", "list.json --at data.nope", "broken.ndjson", "quote.csv", "empty.csv", "missing.csv",
  "lines.csv", "lines.csv --count", "lines.csv --format table", "stats empty.csv ba.csv", "stats ./stats ba.csv", "./stats ba.csv", "stats orders.ndjson orders.ndjson", "ba.csv 'my file.csv'",
  "./stats orders.ndjson", "orders.ndjson list.json --count --where \"amount > 900\"", "orders.ndjson broken.ndjson --count --where \"amount > 900\"",
  "", "--help", "orders.csv --wrong", "orders.csv --limit x",
];

let failed = 0;
for (const command of commands) {
  const args = split(command);
  const out = [], err = [];
  let code;
  try { ({ code } = run(module, { args, files, stdout: (b) => out.push(b), stderr: (b) => err.push(b) })); } catch (e) { code = String(e); }
  const expected = spawnSync(native, args, { cwd: dir, maxBuffer: 1 << 30 });
  const same = code === expected.status && Buffer.concat(out).equals(expected.stdout) && Buffer.concat(err).equals(expected.stderr);
  if (!same) { failed++; console.log(`DIFFERENT: ${command}\n  native ${expected.status} ${expected.stderr.toString().slice(0, 200)}\n  wasm   ${code} ${Buffer.concat(err).toString().slice(0, 200)}`); }
}

// The words are those of a shell.
const lines = [`a "b c" 'd "e' f\\ g`, `x"y z"'w' ""`, `"a\\"b\\\\ \\n"`, `a \\\n b`, ...["my file.csv", 'q"$`\\', "stats", "-x", "ü.csv", "it's"].map((n) => `scanio ${fileArgument(n)} ${quote(n)}`)];
for (const line of lines) {
  const shell = execFileSync("sh", ["-c", `printf '%s\\0' ${line}`]).toString().split("\0").slice(0, -1);
  assert.deepEqual(split(line), shell[0] === "scanio" ? shell.slice(1) : shell, line);
}
for (const line of ["a | b", "a --where b > 1", `a "b`]) assert.throws(() => split(line), Error, line);

fs.rmSync(dir, { recursive: true });
console.log(`${commands.length - failed} of ${commands.length} commands give the same as the native one`);
process.exit(failed ? 1 : 0);

# libscanio

Streaming scan, filter, aggregate and validate for CSV, NDJSON and JSON files, in bounded memory. One Rust core used from Python, Node.js, C and the command line.

Read `REQUIREMENTS.md` first: it holds the current priority, the decisions already made and the open questions.

## Working rules

- Correctness comes first. A faster path must return exactly what the slow path returns.
- Ask before writing code. Requirements and questions come first.
- One logical change per pull request.
- Do not publish a timing that was not measured. Say on which machine.
- The public interfaces (Python, Node.js, `include/libscanio.h`, CLI) do not change by accident: the test suites pin them.

## Layout

| Path | What |
|---|---|
| `crates/scanio-core` | All logic. No `unsafe` |
| `crates/scanio-c` | C ABI, builds `libscanio.so` / `libscanio.dylib` / `scanio.dll` |
| `crates/scanio-python` | Static library linked into the CPython extension |
| `crates/scanio-node` | Node.js addon (`napi-rs`) |
| `crates/scanio-cli` | The `scanio` command |
| `include/libscanio.h` | C header, written by hand |
| `python/`, `node/`, `mcp/` | Packages built on the crates above |
| `web/` | The browser playground: a page around the `scanio` command as WebAssembly |
| `tests/` | Differential tests against independent engines |
| `bench/` | Benchmarks |

## Build and test

```bash
cargo build --release            # target/release/{scanio,libscanio.so,...}
cargo test                       # unit tests
python3 examples/smoke_test.py   # C ABI through ctypes
python3 tests/differential_test.py
python3 tests/nested_json_test.py
python3 tests/cli_test.py        # the command, against a model in Python
python3 tests/zsv_test.py        # the command, on the CSV files of zsv's own tests
(cd python && python3 setup.py build_ext --inplace) && python3 python/tests/test_scan.py
(cd node && npm run build && npm test)
```

## Playground

- `rustup target add wasm32-wasip1`, then `scripts/build-playground.sh` writes the page to `target/playground`. `node tests/playground_test.mjs` compares it with the native command.
- `web/_headers` lets the page fetch nothing but its own files. Keep it that way: the page promises that data is not uploaded.
- Deploy only when asked: `npx wrangler pages deploy target/playground --project-name libscanio --branch main` (Cloudflare Pages, `libscanio.birim.one` and `libscanio.pages.dev`).

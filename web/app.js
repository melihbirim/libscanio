import { SAMPLE_ROWS, SCHEMA } from "./sample.js";
import { fileArgument, quote, split } from "./shell.js";

const $ = (id) => document.getElementById(id);
const PREVIEW_ROWS = 1000;
const MAX_COLUMNS_SHOWN = 40;
const number = new Intl.NumberFormat("en-US");
const size = (n) => n < 1024 ? `${n} B` : n < 1 << 20 ? `${(n / 1024).toFixed(1)} KB` : n < 1 << 30 ? `${(n / 2 ** 20).toFixed(1)} MB` : `${(n / 2 ** 30).toFixed(2)} GB`;
const time = (ms) => ms < 1000 ? `${ms.toFixed(ms < 10 ? 1 : 0)} ms` : `${(ms / 1000).toFixed(2)} s`;
const el = (tag, props = {}, ...kids) => { const e = Object.assign(document.createElement(tag), props); e.append(...kids); return e; };

/** name → { blob, sample, columns } */
const files = new Map();
let busy = false, ready = false, output = null;
/** Files that came while the page was not ready or a command was running. */
let waiting = [];

// ---------- the worker ----------

let worker, calls = new Map(), lastId = 0;

function call(action, options = {}) {
  return new Promise((resolve, reject) => {
    calls.set(++lastId, { resolve, reject });
    worker.postMessage({ id: lastId, action, ...options });
  });
}

async function startWorker() {
  ready = false;
  worker = new Worker("worker.js", { type: "module" });
  worker.onmessage = ({ data: { id, result, error } }) => {
    const { resolve, reject } = calls.get(id);
    calls.delete(id);
    if (error === undefined) resolve(result); else reject(new Error(error));
  };
  worker.onerror = (e) => { for (const c of calls.values()) c.reject(new Error(e.message || "The worker did not start.")); calls.clear(); };
  await call("start");
  for (const [name, { blob }] of files) await call("add", { name, blob });
  ready = true;
}

/** A page's only way to stop WebAssembly is to end the worker it runs in. */
async function cancel() {
  worker.terminate();
  for (const c of calls.values()) c.reject(new Error("Cancelled."));
  calls.clear();
  await startWorker();
  setBusy(false);
}

function setBusy(on) {
  busy = on;
  for (const id of ["run", "sample-csv", "sample-json"]) $(id).disabled = on || !ready;
  $("cancel").hidden = true;
  if (on) setTimeout(() => { $("cancel").hidden = !busy; }, 500);
  else if (ready && waiting.length) loadFiles([]);
}

/** Runs `f` with the buttons off, and shows what goes wrong. */
async function working(f) {
  if (busy || !ready) return;
  setBusy(true);
  try { await f(); } catch (e) { showMessage(e.message, true); }
  if (ready) setBusy(false);
}

// ---------- data ----------

async function add(name, blob, sample = false) {
  await call("add", { name, blob });
  files.set(name, { blob, sample, columns: [] });
  // One row names the columns. A file that cannot be read says why when it is used.
  const { code, shown } = await call("run", { args: [`./${name}`, "--limit", "1"] });
  if (code === 0) files.get(name).columns = parseCsv(shown, 1)[0] ?? [];
  renderFiles();
}

async function loadFiles(list) {
  waiting.push(...list);
  if (busy || !ready) {
    $("load-status").textContent = ready ? "Will be loaded after this command." : "Will be loaded when the page is ready.";
    return;
  }
  list = waiting;
  waiting = [];
  let last;
  await working(async () => {
    for (const file of list) { await add(file.name, file); last = file.name; }
    $("load-status").textContent = "Read from your disk as needed. Nothing is uploaded.";
  });
  if (last) await show(`${fileArgument(last)} --limit 100`);
}

async function loadSample(json) {
  const name = json ? "orders.ndjson" : "orders.csv";
  await working(async () => {
    $("load-status").textContent = `Generating ${number.format(SAMPLE_ROWS)} rows…`;
    const start = performance.now();
    const blob = await call("sample", { json });
    await call("add", { name: "schema.json", blob: new Blob([SCHEMA]) });
    files.set("schema.json", { blob: new Blob([SCHEMA]), schema: true, columns: [] });
    await add(name, blob, true);
    $("load-status").textContent = `${number.format(SAMPLE_ROWS)} rows generated on your device in ${time(performance.now() - start)}.`;
  });
  if (files.has(name)) await show(`${name} --limit 100`);
}

function renderFiles() {
  $("files").replaceChildren();
  for (const [name, file] of files) {
    const about = file.schema ? "rules for --validate, change them by loading your own schema.json" : `${size(file.blob.size)}, ${number.format(file.columns.length)} columns`;
    const head = el("div", { className: "head" }, el("span", { className: "fname", textContent: name }), el("span", { className: "muted small", textContent: about }));
    if (file.sample || file.schema) head.append(el("button", { className: "link", type: "button", textContent: "Download", onclick: () => save(file.blob, name) }));
    head.append(el("button", { className: "link", type: "button", textContent: "Remove", onclick: () => working(async () => { await call("remove", { name }); files.delete(name); renderFiles(); }) }));
    const chips = el("div", { className: "chips" });
    for (const c of file.columns.slice(0, MAX_COLUMNS_SHOWN)) chips.append(el("button", { className: "chip col", type: "button", textContent: c, title: "Insert into the command", onclick: () => insert(c) }));
    if (file.columns.length > MAX_COLUMNS_SHOWN) chips.append(el("span", { className: "muted small", textContent: `and ${file.columns.length - MAX_COLUMNS_SHOWN} more` }));
    $("files").append(el("li", {}, head, ...(file.columns.length ? [chips] : [])));
  }
  renderExamples();
}

/** Inside quotes a name with a space needs no quotes of its own. */
function insert(column) {
  const t = $("command");
  const inQuotes = (t.value.slice(0, t.selectionStart).match(/"/g) ?? []).length % 2 === 1;
  t.setRangeText(inQuotes ? column : quote(column), t.selectionStart, t.selectionEnd, "end");
  t.focus();
}

function examples(name) {
  const { sample, columns } = files.get(name);
  const file = fileArgument(name);
  const first = [["First rows", `${file} --limit 100`], ["Stats", `stats ${file}`]];
  if (!sample) {
    return columns.length ? [...first, ["Count", `${file} --count`], [`Values of ${columns[0]}`, `freq ${file} ${quote(columns[0])}`]] : first;
  }
  const json = name.endsWith(".ndjson");
  const country = json ? "customer.country" : "country", customer = json ? "customer.id" : "customer_id";
  return [...first,
    ["Orders by country", `freq ${file} ${country}`],
    ["Largest orders", `top ${file} amount`],
    ["Filter", `${file} --where "category = books AND amount > 900" --columns order_id,${customer},amount`],
    ["Revenue", `${file} --group-by ${country} --agg amount`],
    ["Validate", `${file} --validate schema.json`],
    json ? ["To CSV", `${file} --format csv`] : ["To NDJSON", `${file} --format ndjson`]];
}

function renderExamples() {
  $("examples").replaceChildren();
  const name = [...files.keys()].filter((n) => !files.get(n).schema).pop();
  const list = name === undefined ? [] : examples(name);
  for (const [label, command] of [...list, ["All options", "--help"]]) {
    $("examples").append(el("button", { className: "chip", type: "button", textContent: label, onclick: () => show(command) }));
  }
}

function save(blob, name) {
  const a = el("a", { href: URL.createObjectURL(blob), download: name });
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 60_000);
}

// ---------- the command ----------

/** The first `limit` records of CSV text. */
function parseCsv(text, limit) {
  const rows = [];
  let row = [], field = "", quoted = false;
  for (let i = 0; i < text.length && rows.length < limit; i++) {
    const c = text[i];
    if (quoted) {
      if (c !== '"') field += c;
      else if (text[i + 1] === '"') { field += c; i++; }
      else quoted = false;
    } else if (c === '"') quoted = true;
    else if (c === ",") { row.push(field); field = ""; }
    else if (c === "\n") { row.push(field.replace(/\r$/, "")); rows.push(row); row = []; field = ""; }
    else field += c;
  }
  return rows;
}

function showMessage(text, bad) {
  $("message").textContent = text;
  $("message").className = bad ? "notice bad" : "notice";
  $("message").hidden = !text;
}

function showTable(rows, header) {
  const width = rows.reduce((w, r) => Math.max(w, r.length), 0);
  const body = header ? rows.slice(1) : rows;
  const cells = Array.from({ length: width }, (_, c) => body.slice(0, 50).map((r) => r[c] ?? ""));
  const numeric = cells.map((values) => values.some((v) => v !== "") && values.every((v) => /^(-?\d+(\.\d+)?(e[+-]?\d+)?)?$/i.test(v)));
  const line = (tag, r) => el("tr", {}, ...Array.from({ length: width }, (_, c) => el(tag, { textContent: r[c] ?? "", className: numeric[c] ? "num" : "" })));
  $("table").replaceChildren(...(header ? [el("thead", {}, line("th", rows[0]))] : []), el("tbody", {}, ...body.map((r) => line("td", r))));
  $("table-wrap").hidden = false;
  $("table-wrap").scrollTo(0, 0);
}

function clearResult() {
  for (const id of ["message", "table-wrap", "text", "truncated", "download"]) $(id).hidden = true;
  $("table").replaceChildren(); $("text").textContent = "";
  output = null;
}

/** Whether the output is CSV: everything but a count, a report or another format. */
function isTable(args) {
  const format = args.lastIndexOf("--format");
  if (args.includes("--count") || args.includes("--help") || (format >= 0 && args[format + 1] !== "csv")) return false;
  return !args.includes("--validate") || args.includes("--valid") || args.includes("--invalid");
}

function showResult(args, r) {
  const fact = (value, label) => el("span", {}, el("b", { textContent: value }), ` ${label}`);
  // After what is wrong with the options comes the whole usage.
  const [problem] = r.stderr.split("\n\nusage:");
  const help = r.code === 0 && r.stderr.startsWith("usage:");
  $("stats").replaceChildren(el("span", { className: "time", textContent: time(r.ms) }), fact(size(r.size), "of output"), fact(size(r.memory), "of engine memory"), fact(String(r.code), "exit code"));
  showMessage(help ? "" : problem.trim(), r.code !== 0);
  const text = help ? r.stderr : r.shown;
  if (!text) return;
  let cut = !r.whole;
  if (isTable(args)) {
    const header = !args.includes("--no-header");
    const rows = parseCsv(text, PREVIEW_ROWS + 2);
    cut ||= rows.length > PREVIEW_ROWS + header;
    showTable(rows.slice(0, PREVIEW_ROWS + header), header);
  } else {
    const lines = text.split("\n", PREVIEW_ROWS + 1);
    cut ||= lines.length > PREVIEW_ROWS && text.length > lines.join("\n").length;
    $("text").textContent = lines.slice(0, PREVIEW_ROWS).join("\n");
    $("text").hidden = false;
    $("text").scrollTo(0, 0);
  }
  $("truncated").hidden = !cut;
  $("truncated").textContent = `Only the first ${number.format(PREVIEW_ROWS)} rows are shown. The download has all of them.`;
  if (r.size) {
    output = { blob: r.output, name: isTable(args) ? "result.csv" : args.includes("ndjson") ? "result.ndjson" : args.includes("--validate") ? "report.json" : "result.txt" };
    $("download").hidden = false;
  }
}

async function runCommand() {
  await working(async () => {
    clearResult();
    $("stats").replaceChildren(el("span", { className: "muted", textContent: "Running…" }));
    try {
      const args = split($("command").value);
      showResult(args, await call("run", { args }));
    } catch (e) {
      $("stats").replaceChildren(el("span", { className: "muted", textContent: "No result." }));
      throw e;
    }
  });
}

function show(command) {
  if (busy) return;
  $("command").value = command;
  return runCommand();
}

// ---------- the page ----------

$("run").onclick = runCommand;
$("cancel").onclick = () => cancel().catch((e) => showMessage(e.message, true));
$("sample-csv").onclick = () => loadSample(false);
$("sample-json").onclick = () => loadSample(true);
$("drop").onclick = () => $("file").click();
$("file").onchange = async (e) => { const list = [...e.target.files]; e.target.value = ""; await loadFiles(list); };
$("download").onclick = () => save(output.blob, output.name);
$("command").onkeydown = (e) => { if (e.key === "Enter" && !e.shiftKey && !e.isComposing) { e.preventDefault(); runCommand(); } };
$("copy").onclick = async () => {
  const text = $("command").value.trim().replace(/^scanio\s+/, "");
  await navigator.clipboard.writeText(`scanio ${text}`);
  $("copy").textContent = "Copied";
  setTimeout(() => { $("copy").textContent = "Copy"; }, 1200);
};

const hasFiles = (e) => e.dataTransfer?.types.includes("Files");
addEventListener("dragover", (e) => { if (hasFiles(e)) { e.preventDefault(); $("overlay").hidden = false; } });
addEventListener("dragleave", (e) => { if (!e.relatedTarget) $("overlay").hidden = true; });
addEventListener("drop", (e) => {
  if (!hasFiles(e)) return;
  e.preventDefault();
  $("overlay").hidden = true;
  loadFiles([...e.dataTransfer.files]);
});

renderExamples();
startWorker().then(() => setBusy(false), (e) => { $("load-status").textContent = ""; showMessage(`The playground could not start: ${e.message}`, true); });

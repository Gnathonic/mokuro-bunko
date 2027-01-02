// The browser package at its JavaScript boundary, in Node, with synthetic models:
//
//   node crates/bunko-web/tests/smoke.mjs <unpacked bunko-web/ folder>
//
// 1. Four synthetic pages give exactly the page JSON, and send exactly the model inputs,
//    that the reviewed #145 head (7a53edd1) gave: the goldens below.
// 2. Bad input (page sizes, model functions that throw, reject or answer with wrong
//    shapes, lengths, batches or classes) rejects read_page's promise. It must never trap
//    the wasm instance (panic = "abort"), so after each the same instance still reads a
//    page to its golden.
import { readFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { pathToFileURL } from "node:url";
import { join, resolve } from "node:path";

const dir = resolve(process.argv[2] ?? "bunko-web");
const { default: init, PageReader, layout_page_json, mokuro_format_version } = await import(
  pathToFileURL(join(dir, "bunko_web.js")).href
);
await init({ module_or_path: readFileSync(join(dir, "bunko_web_bg.wasm")) });

const hash = (data) => createHash("sha256").update(data).digest("hex");
const DICT = "あ\nい\nう\n";
let events = [];

// A detector that marks four text boxes; a recognizer that reads repeating classes.
const detect = async (dims, x) => {
  const [, , h, w] = dims;
  events.push(["det", dims, hash(x)]);
  const data = new Float32Array(h * w);
  for (const [left, top, right, bottom] of [
    [0.08, 0.07, 0.62, 0.18],
    [0.28, 0.36, 0.79, 0.41],
    [0.82, 0.2, 0.91, 0.87],
    [0.12, 0.67, 0.66, 0.77],
  ]) {
    for (let y = Math.round(top * h); y < Math.round(bottom * h); y++) {
      const offset = Math.floor(y * w + (top < 0.1 ? y * 0.1 : 0));
      data.fill(0.95, offset + Math.round(left * w), offset + Math.round(right * w));
    }
  }
  return { dims: [1, 1, h, w], data };
};
const CLASSES = 5; // the dictionary's three, blank and space
const recog = async (dims, x) => {
  const [n, , , w] = dims;
  events.push(["rec", dims, hash(x)]);
  const t = w / 8;
  const cls = Int32Array.from({ length: n * t }, (_, k) => Math.floor(k / 2) % 4);
  return {
    dims: [n, t, CLASSES],
    cls,
    conf: new Float32Array(n * t).fill(0.99),
    blank: new Float32Array(n * t),
  };
};
const page = (w, h) => Uint8Array.from({ length: w * h * 3 }, (_, i) => (i * 127 + (i >> 7) * 3) % 256);

// [width, height, lines, model calls, sha256 of the page JSON, sha256 of the model inputs]
const GOLDEN = [
  [128, 128, 4, 9, "412654ac2cda80ac5b2d8f0bcc09d1ad5ee6dcf9374b87c9d3a4e83a2c223aa2", "0c0b9d4760c39dfc2ed1b55d8d698fd9ef981708a6a8ac74b3c8d28644616f67"],
  [615, 917, 4, 8, "4d0e046b75d7dd403ccef1698eefdd3a02f2b45b8417f8bf1a5c85a402ab9c69", "23f7278240223f7efd6b9980e60b7259592586d33fd831e44da4bd63b296334a"],
  [215, 1900, 3, 9, "f7b2baf6fc80dd7d1f75346c3131d3b70fd885c24ba1a8f35b3eabe3ec230a7c", "4e897b8a06c199f0aff2ad193d01bc9153833b88fc5e090a6545e8d081058900"],
  [1547, 888, 4, 9, "ba74ce1befabaed65ac5694af7ade0ad3327499322e4d56e8a2245af331e17d8", "8fa4e03888c94e78b349fbb4111e15f0333cb1c87a30f2de84ad50f0080acaa8"],
];

let failed = 0;
const fail = (what) => {
  console.log(`FAIL ${what}`);
  failed++;
};

async function golden(reader, [w, h, nLines, nCalls, jsonHash, eventsHash], label = "") {
  events = [];
  const json = await reader.read_page(page(w, h), w, h);
  const { raw } = JSON.parse(json);
  const got = [raw.lines.length, events.length, hash(json), hash(JSON.stringify(events))];
  const want = [nLines, nCalls, jsonHash, eventsHash];
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    fail(`${label}page ${w}x${h}: got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
  } else {
    console.log(`ok   ${label}page ${w}x${h}: ${nLines} lines, ${nCalls} model calls`);
  }
}

const reader = new PageReader(detect, recog, DICT);
if (reader.classes !== CLASSES) fail(`classes ${reader.classes}`);
if (!mokuro_format_version()) fail("mokuro_format_version");
for (const g of GOLDEN) await golden(reader, g);

// Each must reject, and leave the instance working.
const wrapDet = (f) => async (dims, x) => f(await detect(dims, x), dims);
const wrapRec = (f) => async (dims, x) => f(await recog(dims, x), dims);
const BAD = [
  ["bgr too short", {}, (r) => r.read_page(new Uint8Array(1), 128, 128)],
  ["zero width", {}, (r) => r.read_page(new Uint8Array(0), 0, 128)],
  ["side too long", {}, (r) => r.read_page(new Uint8Array(3), 40000, 1)],
  ["too many pixels", {}, (r) => r.read_page(new Uint8Array(3), 30000, 30000)],
  ["detector throws", { det: () => { throw new Error("bad run"); } }],
  ["detector rejects", { det: async () => { throw "rejected"; } }],
  ["detector returns no promise", { det: () => 1 }],
  ["detector data not typed", { det: async () => ({ dims: [1, 1, 2, 2], data: [0, 0, 0, 0] }) }],
  ["detector data short", { det: wrapDet((o) => ({ dims: o.dims, data: o.data.subarray(1) })) }],
  ["detector dims fractional", { det: wrapDet((o) => ({ dims: [1, 1, o.dims[2] + 0.5, o.dims[3]], data: o.data })) }],
  ["detector dims negative", { det: wrapDet((o) => ({ dims: [1, 1, -o.dims[2], o.dims[3]], data: o.data })) }],
  ["detector dims NaN", { det: wrapDet((o) => ({ dims: [1, 1, NaN, o.dims[3]], data: o.data })) }],
  ["detector batch 0", { det: wrapDet((o) => ({ dims: [0, 1, o.dims[2], o.dims[3]], data: new Float32Array(0) })) }],
  ["detector rank 2", { det: wrapDet((o) => ({ dims: [o.dims[2], o.dims[3]], data: o.data })) }],
  ["recognizer batch short", { rec: wrapRec((o, d) => ({ ...o, dims: [d[0] - 1, o.dims[1], CLASSES] })) }],
  ["recognizer cls short", { rec: wrapRec((o) => ({ ...o, cls: o.cls.subarray(1) })) }],
  ["recognizer blank short", { rec: wrapRec((o) => ({ ...o, blank: o.blank.subarray(1) })) }],
  ["recognizer class too large", { rec: wrapRec((o) => ({ ...o, cls: o.cls.map(() => CLASSES) })) }],
  ["recognizer class negative", { rec: wrapRec((o) => ({ ...o, cls: o.cls.map(() => -1) })) }],
  ["recognizer wrong class count", { rec: wrapRec((o) => ({ ...o, dims: [o.dims[0], o.dims[1], CLASSES + 1] })) }],
];
for (const [name, models, call] of BAD) {
  const r = new PageReader(models.det ?? detect, models.rec ?? recog, DICT);
  let outcome;
  try {
    const p = call ? call(r) : r.read_page(page(128, 128), 128, 128);
    if (!(p instanceof Promise)) throw new Error("read_page returned no promise");
    await p;
    outcome = "resolved";
  } catch (e) {
    outcome = e instanceof WebAssembly.RuntimeError ? `trapped: ${e.message}` : "rejected";
    if (outcome === "rejected") console.log(`ok   ${name}: rejected (${String(e).slice(0, 90)})`);
  }
  if (outcome !== "rejected") fail(`${name}: ${outcome}`);
  r.free();
  // the instance still works
  await golden(reader, GOLDEN[0], `after "${name}": `).catch((e) => fail(`after "${name}": ${e}`));
}

if (!layout_page_json("{", true).startsWith("error: ")) fail("layout_page_json of bad JSON");

reader.free();
console.log(failed ? `${failed} failed` : "all ok");
process.exit(failed ? 1 : 0);

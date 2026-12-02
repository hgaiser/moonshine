// Checks the browser's PyroWave decoder (ui/assets/pyrowave.js) on WebGPU in Chromium: decodes
// streams and compares the planes with pixelforge's decoder, and checks the renderer's colours
// (range, matrix, chroma siting, PQ) against known values.
//
//   cargo run --release -p pixelforge-tools --bin pyrowave -- encode in.yuv s.pwv --size WxH --chroma 420|444 --bits 8|16
//   cargo run --release -p pixelforge-tools --bin pyrowave -- decode s.pwv s.ref --bits 8|16
//   xvfb-run -a node ui/tests/pyrowave_webgpu.mjs [s.pwv s.ref 8|16]...
//
// With no stream it checks the renderer only. Under xvfb-run (or with DISPLAY set) Chromium runs
// with a window and uses the GPU (Vulkan); headless, it gets SwiftShader, which decodes but cannot
// show a WebGPU canvas. pixelforge keeps the largest bands and the transform's workgroup memory
// in 16-bit floats, and this decoder rounds the same values, but compilers order the arithmetic
// differently: expect a few samples 1 LSB apart (on NVIDIA under 0.1% of them, on SwiftShader a
// few percent), and nothing further.
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname, extname } from "node:path";
import { fileURLToPath } from "node:url";

const ASSETS = join(dirname(fileURLToPath(import.meta.url)), "../assets");
const args = process.argv.slice(2);
const streams = [];
for (let i = 0; i + 2 < args.length; i += 3) streams.push({ pwv: args[i], ref: args[i + 1], bits: Number(args[i + 2]) });

// A page for the module, and the files it fetches.
const files = new Map(streams.flatMap((s, i) => [[`/s${i}.pwv`, s.pwv], [`/s${i}.ref`, s.ref]]));
const server = createServer((req, res) => {
  const path = req.url.split("?")[0];
  if (path === "/") return res.end("<!doctype html><meta charset=utf-8><body></body>");
  const file = files.get(path) ?? (path.endsWith(".js") ? join(ASSETS, path) : null);
  try {
    const body = readFileSync(file);
    res.writeHead(200, { "content-type": extname(path) === ".js" ? "text/javascript" : "application/octet-stream" });
    res.end(body);
  } catch {
    res.writeHead(404).end();
  }
});
await new Promise(r => server.listen(0, "127.0.0.1", r));
const origin = `http://127.0.0.1:${server.address().port}`;

// Chromium, driven over the DevTools protocol.
const profile = mkdtempSync(join(tmpdir(), "pyrowave-chromium-"));
const port = 9300 + Math.floor(Math.random() * 500);
const flags = (process.env.CHROMIUM_FLAGS ?? "--enable-unsafe-webgpu --enable-features=Vulkan --ignore-gpu-blocklist").split(" ");
const chrome = spawn(process.env.CHROMIUM ?? "chromium", [
  ...(process.env.DISPLAY ? [] : ["--headless=new"]),
  `--remote-debugging-port=${port}`, `--user-data-dir=${profile}`, "--no-first-run", ...flags, `${origin}/`,
], { stdio: "ignore" });
const cleanup = () => { chrome.kill(); server.close(); rmSync(profile, { recursive: true, force: true }); };
const sleep = ms => new Promise(r => setTimeout(r, ms));
let target;
for (let i = 0; i < 100 && !target; i++) {
  await sleep(100);
  try { target = (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).find(t => t.type === "page" && t.url.startsWith(origin)); } catch { /* Not up yet. */ }
}
if (!target) { cleanup(); throw new Error("Chromium did not start"); }
const ws = new WebSocket(target.webSocketDebuggerUrl);
await new Promise(r => ws.onopen = r);
let id = 0;
const pending = new Map();
ws.onmessage = m => { const d = JSON.parse(m.data); pending.get(d.id)?.(d); pending.delete(d.id); };
const evaluate = async expression => {
  const d = await new Promise(r => { pending.set(++id, r); ws.send(JSON.stringify({ id, method: "Runtime.evaluate", params: { expression, awaitPromise: true, returnByValue: true } })); });
  if (d.result?.exceptionDetails) throw new Error(d.result.exceptionDetails.exception?.description ?? "the page threw");
  return d.result.result.value;
};

// Runs in the page.
async function pageMain(streams) {
  const { PyroWaveDecoder, PyroWaveRenderer } = await import("/pyrowave.js");
  const adapter = await navigator.gpu?.requestAdapter();
  if (!adapter) return { error: "no WebGPU adapter" };
  const device = await adapter.requestDevice();
  const errors = [];
  device.addEventListener("uncapturederror", e => errors.push(e.error.message));
  const out = { adapter: `${adapter.info.vendor} ${adapter.info.architecture}`.trim(), streams: [], render: {} };

  async function readPlane(texture) {
    const [w, h] = [texture.width, texture.height];
    const bytesPerRow = Math.ceil(w * 4 / 256) * 256;
    const buffer = device.createBuffer({ size: bytesPerRow * h, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
    const encoder = device.createCommandEncoder();
    encoder.copyTextureToBuffer({ texture }, { buffer, bytesPerRow }, [w, h]);
    device.queue.submit([encoder.finish()]);
    await buffer.mapAsync(GPUMapMode.READ);
    const all = new Float32Array(buffer.getMappedRange().slice(0));
    buffer.destroy();
    const plane = new Float32Array(w * h);
    for (let y = 0; y < h; y++) plane.set(all.subarray(y * bytesPerRow / 4, y * bytesPerRow / 4 + w), y * w);
    return plane;
  }

  const decoder = new PyroWaveDecoder(device);
  for (const [index, { bits }] of streams.entries()) {
    const pwv = new Uint8Array(await (await fetch(`/s${index}.pwv`)).arrayBuffer());
    const ref = new Uint8Array(await (await fetch(`/s${index}.ref`)).arrayBuffer());
    const view = new DataView(pwv.buffer);
    const max = bits === 16 ? 65535 : 255, sample = bits === 16 ? 2 : 1;
    let refOffset = 0, samples = 0, differ = 0, maxDiff = 0, frames = 0;
    for (let offset = 24; offset + 4 <= pwv.length; frames++) {
      const size = view.getUint32(offset, true);
      decoder.decode(pwv.slice(offset + 4, offset + 4 + size));
      offset += 4 + size;
      for (const texture of decoder.planes) {
        const values = await readPlane(texture);
        const theirs = new DataView(ref.buffer, refOffset, values.length * sample);
        refOffset += values.length * sample;
        for (let i = 0; i < values.length; i++) {
          const mine = Math.round(Math.min(Math.max(values[i], 0), 1) * max);
          const d = Math.abs(mine - (sample === 2 ? theirs.getUint16(i * 2, true) : theirs.getUint8(i)));
          if (d) { differ++; maxDiff = Math.max(maxDiff, d); }
        }
        samples += values.length;
      }
    }
    out.streams.push({ frames, samples, differ, maxDiff, referenceLeft: ref.length - refOffset });
  }
  decoder.destroy();

  // The renderer, on hand-made planes.
  const renderer = new PyroWaveRenderer(device, null);
  const f16 = h => { const e = (h >> 10) & 31, m = h & 1023, s = h >> 15 ? -1 : 1; return e ? s * (1 + m / 1024) * 2 ** (e - 15) : s * m * 2 ** -24; };
  async function render(w, h, planes, header, tenBit) {
    const textures = planes.map(({ w: pw, h: ph, values }) => {
      const t = device.createTexture({ size: [pw, ph], format: "r32float", usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST });
      device.queue.writeTexture({ texture: t }, new Float32Array(values), { bytesPerRow: pw * 4 }, [pw, ph]);
      return t;
    });
    const target = device.createTexture({ size: [w, h], format: "rgba16float", usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC });
    const buffer = device.createBuffer({ size: 256 * h, usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ });
    const encoder = device.createCommandEncoder();
    renderer.record(encoder, target.createView(), textures, header, tenBit);
    encoder.copyTextureToBuffer({ texture: target }, { buffer, bytesPerRow: 256 }, [w, h]);
    device.queue.submit([encoder.finish()]);
    await buffer.mapAsync(GPUMapMode.READ);
    const raw = new Uint16Array(buffer.getMappedRange().slice(0));
    const pixels = [];
    for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) pixels.push([0, 1, 2].map(c => f16(raw[y * 128 + x * 4 + c])));
    return pixels;
  }
  const color = (o = {}) => ({ bt2020Primaries: false, pq: false, bt2020Matrix: false, limitedRange: false, chromaSitingLeft: false, ...o });
  const flat = (w, h, v) => ({ w, h, values: new Array(w * h).fill(v) });
  const one = async (y, cb, cr, c, tenBit) => (await render(1, 1, [flat(1, 1, y), flat(1, 1, cb), flat(1, 1, cr)], { yuv444: true, color: c }, tenBit))[0];
  const limited = color({ limitedRange: true });
  const kr = 0.2126, kb = 0.0722;
  out.render.black = await one(16 / 255, 128 / 255, 128 / 255, limited, false);
  out.render.white = await one(235 / 255, 128 / 255, 128 / 255, limited, false);
  out.render.red = await one((16 + 219 * kr) / 255, (128 + 224 * (-kr / (2 * (1 - kb)))) / 255, (128 + 224 * 0.5) / 255, limited, false);
  const pqCode = nits => { const m1 = 2610 / 16384, m2 = 2523 / 4096 * 128, c1 = 3424 / 4096, c2 = 2413 / 4096 * 32, c3 = 2392 / 4096 * 32; const l = (nits / 10000) ** m1; return ((c1 + c2 * l) / (1 + c3 * l)) ** m2; };
  const ten = e => (64 + 876 * e) * 64 / 65535, neutral10 = 512 * 64 / 65535;
  const hdr = color({ limitedRange: true, pq: true, bt2020Matrix: true, bt2020Primaries: true });
  out.render.pq203 = await one(ten(pqCode(203)), neutral10, neutral10, hdr, true);
  out.render.pq1000 = await one(ten(pqCode(1000)), neutral10, neutral10, hdr, true);
  // 4:2:0, chroma sited left (at luma x = 0 and 2) and centred: Cr raised at the first sample.
  const raised = (128 + 224 * 0.25) / 255;
  const siting = left => render(4, 2, [flat(4, 2, (16 + 219 * 0.5) / 255), flat(2, 1, 128 / 255), { w: 2, h: 1, values: [raised, 128 / 255] }],
    { yuv444: false, color: color({ limitedRange: true, chromaSitingLeft: left }) }, false);
  out.render.left = (await siting(true)).slice(0, 4).map(p => p[0]);
  out.render.centre = (await siting(false)).slice(0, 4).map(p => p[0]);
  renderer.destroy();
  out.errors = errors;
  device.destroy();
  return out;
}

let failures = 0;
const check = (ok, what) => { if (!ok) { failures++; console.error(`FAILED: ${what}`); } };
try {
  // The page, once it is loaded: before that, the module has no origin to load from.
  for (let i = 0; i < 100 && !(await evaluate(`location.origin === ${JSON.stringify(origin)} && document.readyState === "complete"`)); i++) await sleep(100);
  const out = await evaluate(`(${pageMain})(${JSON.stringify(streams.map(s => ({ bits: s.bits })))})`);
  if (out.error) throw new Error(out.error);
  console.log(`WebGPU adapter: ${out.adapter}`);
  out.streams.forEach((s, i) => {
    console.log(`${streams[i].pwv}: ${s.frames} frames, ${s.differ} of ${s.samples} samples differ, by at most ${s.maxDiff}`);
    check(s.referenceLeft === 0, `${streams[i].pwv}: the reference has ${s.referenceLeft} bytes more than the decoded frames`);
    // At most 1 LSB of 8 bits, in the 16-bit samples too.
    check(s.maxDiff <= (streams[i].bits === 16 ? 257 : 1), `${streams[i].pwv}: samples differ by ${s.maxDiff}`);
  });
  const near = (a, b, e = 0.002) => a.every((v, i) => Math.abs(v - b[i]) <= e);
  const r = out.render;
  check(near(r.black, [0, 0, 0]), `limited-range black is ${r.black}`);
  check(near(r.white, [1, 1, 1]), `limited-range white is ${r.white}`);
  check(near(r.red, [1, 0, 0]), `BT.709 red is ${r.red}`);
  check(near(r.pq203, [1, 1, 1]), `203 nits of PQ is ${r.pq203}, not SDR white`);
  check(near(r.pq1000, [1.997, 1.997, 1.997], 0.005), `1000 nits of PQ is ${r.pq1000}`);
  check(near(r.left, [0.8937, 0.6968, 0.5, 0.5]), `chroma sited left gives ${r.left}`);
  check(near(r.centre, [0.8937, 0.7953, 0.5984, 0.5]), `centred chroma gives ${r.centre}`);
  check(out.errors.length === 0, `WebGPU errors: ${out.errors.join("; ")}`);
  console.log(failures ? `${failures} checks failed` : "all checks passed");
} finally {
  cleanup();
}
process.exit(failures ? 1 : 0);

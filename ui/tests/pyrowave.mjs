// Checks the browser's PyroWave block layout and frame parsing (ui/assets/pyrowave.js) against
// the values of pixelforge's layout tests and the specification's block index loop.
// node ui/tests/pyrowave.mjs [frame.pwv]
//
// With a .pwv file (pixelforge's `pyrowave` tool writes them), it also parses every frame of it.
// The decoding itself needs WebGPU: see the PyroWave section of AGENTS.md.
import { readFileSync } from "node:fs";
import { Layout, frameHeader, scanFrame } from "../assets/pyrowave.js";

let checks = 0, failures = 0;
const check = (ok, what) => {
  checks++;
  if (!ok) {
    failures++;
    console.error(`FAILED: ${what}`);
  }
};

/// The block index loop of the specification, written out as it is there.
function specBlockCount(width, height, yuv420) {
  const align = v => Math.max(Math.ceil(v / 32) * 32, 128);
  const [aw, ah] = [align(width), align(height)];
  let count = 0;
  for (let level = 4; level >= 0; level--) {
    for (let component = 0; component < 3; component++) {
      if (level === 0 && component !== 0 && yuv420) continue;
      for (let band = level === 4 ? 0 : 1; band < 4; band++) {
        count += Math.ceil((aw >> (level + 1)) / 32) * Math.ceil((ah >> (level + 1)) / 32);
      }
    }
  }
  return count;
}

for (const [w, h] of [[1920, 1080], [2, 2], [334, 218], [3840, 2160], [16384, 16]]) {
  for (const yuv444 of [false, true]) {
    check(new Layout(w, h, yuv444).count === specBlockCount(w, h, !yuv444), `block count of ${w}x${h} ${yuv444 ? "4:4:4" : "4:2:0"}`);
  }
}

const layout = new Layout(1920, 1080, false);
check(layout.alignedWidth === 1920 && layout.alignedHeight === 1088, "1080p aligns to 1920x1088");
check(layout.bands[0][4][0].offset === 0, "Y LL is first");
check(layout.bands[0][4][1].offset === 4, "Y HL of the last level starts at block 4");
check(layout.bands[1][4][0].offset === 16, "Cb LL starts at block 16");
const last = layout.bands[0][0][3];
check(last.offset + last.stride * last.rows === layout.count, "Y HH of level 0 is last");
check(layout.bands[1][0].length === 0, "4:2:0 has no chroma at level 0");
check(String(layout.planeSize(1)) === "960,540", "4:2:0 chroma planes are half the size");

// A start-of-frame header: 1920x1080, sequence 3, 4:4:4, HDR10, limited range.
const header = new Uint8Array(8);
const view = new DataView(header.buffer);
view.setUint32(0, (1919 | (1079 << 14) | (3 << 28) | (1 << 31)) >>> 0, true);
view.setUint32(4, (5 | (1 << 26) | (1 << 27) | (1 << 28) | (1 << 29) | (1 << 30)) >>> 0, true);
const parsed = frameHeader(header);
check(parsed.width === 1920 && parsed.height === 1080 && parsed.sequence === 3 && parsed.totalBlocks === 5, "header size, sequence and blocks");
check(parsed.yuv444 && parsed.color.pq && parsed.color.bt2020Matrix && parsed.color.bt2020Primaries, "header chroma and colour");
check(parsed.color.limitedRange && !parsed.color.chromaSitingLeft, "header range and siting");

// A block header: block 7, 3 words, not extended. Blocks that a frame does not have are missing.
const small = new Layout(128, 128, true);
const frame = new Uint8Array(8 + 12);
const fv = new DataView(frame.buffer);
fv.setUint32(0, (127 | (127 << 14) | (1 << 31)) >>> 0, true);
fv.setUint32(4, (1 << 26) >>> 0, true);
fv.setUint32(8, 1 | (3 << 16), true);
fv.setUint32(12, 7 << 8, true);
const { offsets } = scanFrame(frame, small);
check(offsets[7] === 2, "a block's offset is in words from the start of the frame");
check(offsets.every((o, i) => i === 7 || o === 0xffffffff), "blocks a frame does not have are missing");
let threw = false;
try { scanFrame(frame.subarray(0, 16), small); } catch { threw = true; }
check(threw, "a cut block is an error");

if (process.argv[2]) {
  const pwv = readFileSync(process.argv[2]);
  const pv = new DataView(pwv.buffer, pwv.byteOffset, pwv.byteLength);
  let offset = 24, frames = 0;
  while (offset + 4 <= pwv.length) {
    const size = pv.getUint32(offset, true);
    const bytes = new Uint8Array(pwv.subarray(offset + 4, offset + 4 + size));
    const h = frameHeader(bytes);
    const { offsets: o } = scanFrame(bytes, new Layout(h.width, h.height, h.yuv444));
    check(o.filter(x => x !== 0xffffffff).length === h.totalBlocks, `frame ${frames} has the blocks its header counts`);
    offset += 4 + size;
    frames++;
  }
  console.log(`${frames} frames of ${process.argv[2]} parsed`);
}

console.log(`${checks - failures} of ${checks} checks passed`);
process.exit(failures ? 1 : 0);

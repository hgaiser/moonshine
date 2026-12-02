// Copyright (c) 2025 Hans-Kristian Arntzen
// SPDX-License-Identifier: MIT
//
// Permission is hereby granted, free of charge, to any person obtaining
// a copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to
// permit persons to whom the Software is furnished to do so, subject to
// the following conditions:
//
// The above copyright notice and this permission notice shall be
// included in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
// TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// PyroWave's decoding shaders in WGSL, for pyrowave.js: wavelet_dequant.comp and idwt.comp of
// https://github.com/Themaister/pyrowave (bitstream v1), ported for WebGPU by Moonshine. WebGPU has
// no subgroups and no f16 everywhere, so the scans go through workgroup memory, and quantizeToF16
// rounds what the GLSL stores as 16-bit floats (the largest bands, and the inverse transform's
// workgroup memory), so the results match pixelforge's Vulkan decoder.

/// Dequantizes one 32x32 block of a band per workgroup.
export const DEQUANT_WGSL = /* wgsl */ `
struct Registers {
  output_layer: i32,
  block_offset_32x32: i32,
  block_stride_32x32: i32,
  // 1 when the band is kept in 16-bit floats.
  fp16: u32,
}

@group(0) @binding(0) var dequant_img: texture_storage_2d_array<r32float, write>;
@group(0) @binding(1) var<storage, read> payload_offsets: array<u32>;
@group(0) @binding(2) var<storage, read> payload: array<u32>;
@group(0) @binding(3) var<uniform> registers: Registers;

const Q_PLANES_OFFSET: u32 = 16u;
const QUANT_SCALE_OFFSET: u32 = 20u;
const QUANT_SCALE_BITS: u32 = 4u;
const MAX_SCALE_EXP: i32 = 4;

var<workgroup> shared_offset: u32;
var<workgroup> shared_sign_offset: u32;
var<workgroup> shared_plane_byte_offsets: array<u32, 16>;
var<workgroup> shared_plane_byte_costs: array<u32, 16>;
var<workgroup> shared_scan: array<u32, 128>;

fn read_u8(index: u32) -> u32 {
  return (payload[index >> 2u] >> ((index & 3u) * 8u)) & 0xffu;
}

fn read_u16(index: u32) -> u32 {
  return (payload[index >> 1u] >> ((index & 1u) * 16u)) & 0xffffu;
}

fn decode_quant_scale(code: u32) -> f32 {
  return f32(code) / 8.0 + 0.25;
}

fn decode_quant(quant_code: u32) -> f32 {
  // Custom FP formulation for numbers in (0, 16) range.
  let e = MAX_SCALE_EXP - i32(quant_code >> 3u);
  let m = i32(quant_code & 7u);
  return f32(8 + m) * ldexp(1.0, e - 3);
}

fn store(coord: vec2<i32>, value: f32) {
  let size = vec2<i32>(textureDimensions(dequant_img));
  if (all(coord < size)) {
    var v = value;
    if (registers.fp16 != 0u) {
      v = quantizeToF16(v);
    }
    textureStore(dequant_img, coord, registers.output_layer, vec4<f32>(v));
  }
}

@compute @workgroup_size(128)
fn main(@builtin(local_invocation_index) local_index: u32, @builtin(workgroup_id) group: vec3<u32>) {
  let block_index_32x32 = u32(registers.block_offset_32x32 + i32(group.y) * registers.block_stride_32x32 + i32(group.x));

  let block_local_index = local_index & 7u;
  let block_x = (local_index >> 3u) & 3u;
  let block_y = (local_index >> 5u) & 3u;
  let linear_block = block_y * 4u + block_x;

  // Each thread individually decodes 8 values, a 4x2 subblock (unswizzle8x8(block_local_index << 3)).
  let local_coord = vec2<i32>(i32((block_local_index >> 2u) << 2u), i32((block_local_index & 3u) << 1u));
  let coord = vec2<i32>(group.xy) * 32 + 8 * vec2<i32>(i32(block_x), i32(block_y)) + local_coord;

  if (local_index == 0u) {
    shared_offset = payload_offsets[block_index_32x32];
  }
  let offset_u32 = workgroupUniformLoad(&shared_offset);
  if (offset_u32 == 0xffffffffu) {
    for (var k = 0; k < 8; k++) {
      store(coord + vec2<i32>(k >> 1, k & 1), 0.0);
    }
    return;
  }

  let ballot = payload[offset_u32] & 0xffffu;
  let q_code = payload[offset_u32 + 1u] & 0xffu;
  let ballot_count = countOneBits(ballot);

  if (local_index < 16u) {
    var control_word = 0u;
    var q_bits = 0u;
    if (extractBits(ballot, local_index, 1u) != 0u) {
      let local_code_offset = countOneBits(extractBits(ballot, 0u, local_index));
      control_word = read_u16(offset_u32 * 2u + 4u + local_code_offset);
      q_bits = read_u8(offset_u32 * 4u + 8u + ballot_count * 2u + local_code_offset) & 0xfu;
    }
    let lsbs = control_word & 0x5555u;
    var msbs = control_word & 0xaaaau;
    msbs |= msbs >> 1u;
    shared_plane_byte_costs[local_index] = countOneBits(lsbs) + countOneBits(msbs) + q_bits * 8u;
  }
  workgroupBarrier();
  if (local_index < 16u) {
    var byte_start = offset_u32 * 4u + 8u + 3u * ballot_count;
    for (var i = 0u; i < local_index; i++) {
      byte_start += shared_plane_byte_costs[i];
    }
    shared_plane_byte_offsets[local_index] = byte_start;
    if (local_index == 15u) {
      shared_sign_offset = 8u * (byte_start + shared_plane_byte_costs[15]);
    }
  }
  workgroupBarrier();

  var v: array<f32, 8>;
  var significant_count = 0u;
  if (extractBits(ballot, linear_block, 1u) != 0u) {
    let local_code_offset = countOneBits(extractBits(ballot, 0u, linear_block));
    let code_word = read_u16(offset_u32 * 2u + 4u + local_code_offset);
    let control_word2 = read_u8(offset_u32 * 4u + 8u + ballot_count * 2u + local_code_offset);
    let q_bits = control_word2 & 0xfu;

    if (code_word != 0u) {
      // The offset of this thread's 4x2 subblock's planes.
      let bit_offset = 2u * block_local_index;
      let lsbs = code_word & 0x5555u;
      var msbs = code_word & 0xaaaau;
      msbs |= msbs >> 1u;
      var byte_offset = countOneBits(extractBits(lsbs, 0u, bit_offset)) +
        countOneBits(extractBits(msbs, 0u, bit_offset)) +
        q_bits * block_local_index + shared_plane_byte_offsets[linear_block];
      let plane_iterations = i32(q_bits + extractBits(code_word, bit_offset, 2u));
      var decoded_abs: array<u32, 8>;
      for (var q = plane_iterations - 1; q >= 0; q--) {
        let bits = read_u8(byte_offset);
        for (var b = 0u; b < 8u; b++) {
          decoded_abs[b] |= extractBits(bits, b, 1u) << u32(q);
        }
        byte_offset++;
      }
      let inv_scale = decode_quant(q_code) *
        decode_quant_scale(extractBits(control_word2, QUANT_SCALE_OFFSET - 16u, QUANT_SCALE_BITS));
      for (var k = 0; k < 8; k++) {
        var value = f32(decoded_abs[k]);
        if (value != 0.0) {
          value += 0.5;
          significant_count++;
        }
        v[k] = value * inv_scale;
      }
    }
  }

  // The sign bits of the block's significant coefficients follow its planes, in thread order.
  shared_scan[local_index] = significant_count;
  workgroupBarrier();
  for (var stride = 1u; stride < 128u; stride *= 2u) {
    var up = 0u;
    if (local_index >= stride) {
      up = shared_scan[local_index - stride];
    }
    workgroupBarrier();
    shared_scan[local_index] += up;
    workgroupBarrier();
  }
  let sign_offset = shared_sign_offset + shared_scan[local_index] - significant_count;

  var sign_word = payload[sign_offset / 32u];
  let sign_word_upper = payload[sign_offset / 32u + 1u];
  let masked_sign_offset = sign_offset & 31u;
  if (masked_sign_offset != 0u) {
    sign_word = (sign_word >> masked_sign_offset) | (sign_word_upper << (32u - masked_sign_offset));
  }

  var sign_counter = 0u;
  for (var k = 0; k < 8; k++) {
    if (v[k] != 0.0) {
      v[k] *= 1.0 - 2.0 * f32(extractBits(sign_word, sign_counter, 1u));
      sign_counter++;
    }
    store(coord + vec2<i32>(k >> 1, k & 1), v[k]);
  }
}
`;

/// The inverse CDF 9/7 transform of one level: one 32x32 output block per workgroup, from the
/// level's four bands. The workgroup works on the block transposed, as the GLSL does.
export const IDWT_WGSL = /* wgsl */ `
struct Registers {
  // Height and width of the bands (transposed).
  resolution: vec2<i32>,
  // Bit 0: add the DC offset (the output is a plane). Bit 1: round the output to 16-bit floats.
  flags: u32,
  pad: u32,
}

@group(0) @binding(0) var bands: texture_2d_array<f32>;
@group(0) @binding(1) var output_img: texture_storage_2d<r32float, write>;
@group(0) @binding(2) var<uniform> registers: Registers;

const APRON: i32 = 4;
const APRON_HALF: i32 = 2;
const BLOCK_SIZE: i32 = 32;
const BLOCK_SIZE_HALF: i32 = 16;

const ALPHA: f32 = -1.586134342059924;
const BETA: f32 = -0.052980118572961;
const GAMMA: f32 = 0.882911075530934;
const DELTA: f32 = 0.443506852043971;
const K: f32 = 1.230174104914001;
const INV_K: f32 = 1.0 / 1.230174104914001;

// f16 pairs in the GLSL.
var<workgroup> shared_block: array<array<vec2<f32>, 41>, 20>;

var<private> local_index: u32;

fn load_shared(y: i32, x: i32) -> vec2<f32> {
  return shared_block[y][x];
}

fn store_shared(y: i32, x: i32, v: vec2<f32>) {
  shared_block[y][x] = quantizeToF16(v);
}

fn unswizzle8x8(index: u32) -> vec2<i32> {
  var y = extractBits(index, 0u, 1u);
  var x = extractBits(index, 1u, 2u);
  y |= extractBits(index, 3u, 2u) << 1u;
  x |= extractBits(index, 5u, 1u) << 2u;
  return vec2<i32>(i32(x), i32(y));
}

// The sampler's MIRRORED_REPEAT.
fn mirror(t: i32, n: i32) -> i32 {
  if (t < 0) {
    return -1 - t;
  }
  if (t >= n) {
    return 2 * n - 1 - t;
  }
  return t;
}

// The band's sample at transposed coordinate c.
fn fetch(c: vec2<i32>, layer: i32) -> f32 {
  let res = registers.resolution;
  return textureLoad(bands, vec2<i32>(mirror(c.y, res.y), mirror(c.x, res.x)), layer, 0).x;
}

// What textureGather(...).wxzy returns in the GLSL at generate_mirror_uv(coord, even_x, even_y).
fn gather(coord: vec2<i32>, even_x: bool, even_y: bool, layer: i32) -> vec4<f32> {
  let res = registers.resolution;
  var start = coord;
  if (even_x && coord.x < 0) { start.x -= 1; }
  if (even_y && coord.y < 0) { start.y -= 1; }
  if (!even_x && coord.x + 1 >= res.x) { start.x += 1; }
  if (!even_y && coord.y + 1 >= res.y) { start.y += 1; }
  return vec4<f32>(
    fetch(start, layer),
    fetch(start + vec2<i32>(1, 0), layer),
    fetch(start + vec2<i32>(0, 1), layer),
    fetch(start + vec2<i32>(1, 1), layer));
}

fn write_shared_4x4(coord: vec2<i32>, texels0: vec4<f32>, texels1: vec4<f32>, texels2: vec4<f32>, texels3: vec4<f32>) {
  store_shared(coord.y + 0, 2 * coord.x + 0, vec2<f32>(texels0.x, texels2.x));
  store_shared(coord.y + 0, 2 * coord.x + 1, vec2<f32>(texels1.x, texels3.x));
  store_shared(coord.y + 0, 2 * coord.x + 2, vec2<f32>(texels0.y, texels2.y));
  store_shared(coord.y + 0, 2 * coord.x + 3, vec2<f32>(texels1.y, texels3.y));
  store_shared(coord.y + 1, 2 * coord.x + 0, vec2<f32>(texels0.z, texels2.z));
  store_shared(coord.y + 1, 2 * coord.x + 1, vec2<f32>(texels1.z, texels3.z));
  store_shared(coord.y + 1, 2 * coord.x + 2, vec2<f32>(texels0.w, texels2.w));
  store_shared(coord.y + 1, 2 * coord.x + 3, vec2<f32>(texels1.w, texels3.w));
}

fn load_4x4(base: vec2<i32>, local: vec2<i32>) {
  let c = base + local;
  write_shared_4x4(local,
    gather(c, true, true, 0),
    gather(c, false, true, 2),
    gather(c, true, false, 1),
    gather(c, false, false, 3));
}

fn load_image_with_apron(group: vec2<i32>) {
  let base_coord = group * BLOCK_SIZE_HALF - APRON_HALF;
  load_4x4(base_coord, 2 * unswizzle8x8(local_index));

  let local_coord_horiz = vec2<i32>(BLOCK_SIZE_HALF + 2 * i32(local_index % 2u), 2 * i32(local_index / 2u));
  if (local_coord_horiz.y < BLOCK_SIZE_HALF + 2 * APRON_HALF) {
    load_4x4(base_coord, local_coord_horiz);
  }

  let local_coord_vert = local_coord_horiz.yx;
  if (local_coord_vert.x < BLOCK_SIZE_HALF) {
    load_4x4(base_coord, local_coord_vert);
  }

  workgroupBarrier();
}

fn inverse_transform8x2() {
  var values: array<vec2<f32>, 16>;
  let local_coord = vec2<i32>(8 * i32(local_index % 4u), i32(local_index / 4u));

  for (var i = 0; i < 16; i += 2) {
    values[i + 0] = load_shared(local_coord.y, local_coord.x + i + 0) * K;
    values[i + 1] = load_shared(local_coord.y, local_coord.x + i + 1) * INV_K;
  }

  // CDF 9/7 lifting steps.
  for (var i = 2; i < 15; i += 2) { values[i] -= DELTA * (values[i - 1] + values[i + 1]); }
  for (var i = 3; i < 14; i += 2) { values[i] -= GAMMA * (values[i - 1] + values[i + 1]); }
  for (var i = 4; i < 13; i += 2) { values[i] -= BETA * (values[i - 1] + values[i + 1]); }
  for (var i = 5; i < 12; i += 2) { values[i] -= ALPHA * (values[i - 1] + values[i + 1]); }

  // Avoid WAR hazard.
  workgroupBarrier();

  for (var i = APRON_HALF; i < 8 - APRON_HALF; i++) {
    let a = values[2 * i + 0];
    let b = values[2 * i + 1];
    // Transpose the 2x2 block, and write it transposed.
    let y_coord = (local_coord.x >> 1u) + (i - APRON_HALF);
    store_shared(y_coord, 2 * local_coord.y + 0, vec2<f32>(a.x, b.x));
    store_shared(y_coord, 2 * local_coord.y + 1, vec2<f32>(a.y, b.y));
  }
}

fn inverse_transform4x2(active_lane: bool, y_offset: i32) {
  var values: array<vec2<f32>, 12>;
  let local_coord = vec2<i32>(4 * i32(local_index % 8u), i32(local_index / 8u) + y_offset);

  if (active_lane) {
    for (var i = 0; i < 12; i += 2) {
      values[i + 0] = load_shared(local_coord.y, local_coord.x + i + 0) * K;
      values[i + 1] = load_shared(local_coord.y, local_coord.x + i + 1) * INV_K;
    }
    for (var i = 2; i < 11; i += 2) { values[i] -= DELTA * (values[i - 1] + values[i + 1]); }
    for (var i = 3; i < 10; i += 2) { values[i] -= GAMMA * (values[i - 1] + values[i + 1]); }
    for (var i = 4; i < 9; i += 2) { values[i] -= BETA * (values[i - 1] + values[i + 1]); }
    for (var i = 5; i < 8; i += 2) { values[i] -= ALPHA * (values[i - 1] + values[i + 1]); }
  }

  // Avoid WAR hazard.
  workgroupBarrier();

  if (active_lane) {
    for (var i = APRON_HALF; i < 6 - APRON_HALF; i++) {
      let a = values[2 * i + 0];
      let b = values[2 * i + 1];
      let y_coord = (local_coord.x >> 1u) + (i - APRON_HALF);
      store_shared(y_coord, 2 * local_coord.y + 0, vec2<f32>(a.x, b.x));
      store_shared(y_coord, 2 * local_coord.y + 1, vec2<f32>(a.y, b.y));
    }
  }
}

fn store_output(coord: vec2<i32>, value: f32) {
  let size = vec2<i32>(textureDimensions(output_img));
  if (all(coord < size)) {
    var v = value;
    if ((registers.flags & 2u) != 0u) {
      v = quantizeToF16(v);
    }
    textureStore(output_img, coord, vec4<f32>(v));
  }
}

@compute @workgroup_size(64)
fn main(@builtin(local_invocation_index) index: u32, @builtin(workgroup_id) group_id: vec3<u32>) {
  local_index = index;
  let group = vec2<i32>(group_id.xy);

  load_image_with_apron(group);

  // Horizontal transform, and the apron's too.
  inverse_transform8x2();
  inverse_transform4x2(local_index < 32u, BLOCK_SIZE_HALF);

  workgroupBarrier();

  // Vertical transform.
  inverse_transform8x2();

  workgroupBarrier();

  let local_coord = unswizzle8x8(local_index);
  for (var y = local_coord.y; y < BLOCK_SIZE_HALF; y += 8) {
    for (var x = local_coord.x; x < BLOCK_SIZE; x += 8) {
      var v = load_shared(y, x);
      if ((registers.flags & 1u) != 0u) {
        v += vec2<f32>(0.5);
      }
      let base = BLOCK_SIZE * group.yx;
      store_output(vec2<i32>(2 * y + 0, x) + base, v.x);
      store_output(vec2<i32>(2 * y + 1, x) + base, v.y);
    }
  }
}
`;

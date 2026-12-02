// PyroWave in the browser: decodes the frames of a PyroWave stream on WebGPU and draws them on a
// canvas. PyroWave (https://github.com/Themaister/pyrowave, bitstream v1) is an intra-only wavelet
// codec: every frame stands alone, so a lost frame needs no key frame. WebCodecs has no PyroWave.
//
// A frame is a start-of-frame header and the 32x32 blocks of coefficients that are not empty, in
// any order. The decoder finds each block by its index, dequantizes the blocks into the wavelet
// bands (one dispatch per band) and runs the inverse transform from the smallest level up (one
// dispatch per level and component). The shaders are in pyrowave-shaders.js.

import { DEQUANT_WGSL, IDWT_WGSL } from "./pyrowave-shaders.js";

export const DECOMPOSITION_LEVELS = 5;
const NUM_COMPONENTS = 3;
const NUM_BANDS = 4;
const ALIGNMENT = 1 << DECOMPOSITION_LEVELS;
const MINIMUM_IMAGE_SIZE = 4 << DECOMPOSITION_LEVELS;
/// The levels whose bands the Vulkan decoder keeps in 16-bit floats.
const FP16_LEVELS = 2;
/// A block that did not arrive.
const MISSING = 0xffffffff;
/// Zeros after the payload, so that no block makes the shader read past it (as in pixelforge).
const PAYLOAD_PADDING = 4096;

/// The start-of-frame header (8 bytes at `offset`), or null when the bytes there are a block.
export function parseSequenceHeader(view, offset) {
  const w0 = view.getUint32(offset, true);
  const w1 = view.getUint32(offset + 4, true);
  if (!(w0 & 0x80000000)) return null;
  const bit = n => ((w1 >>> n) & 1) === 1;
  return {
    width: (w0 & 0x3fff) + 1,
    height: ((w0 >>> 14) & 0x3fff) + 1,
    sequence: (w0 >>> 28) & 0x7,
    totalBlocks: w1 & 0xffffff,
    code: (w1 >>> 24) & 0x3,
    yuv444: bit(26),
    color: {
      bt2020Primaries: bit(27),
      pq: bit(28),
      bt2020Matrix: bit(29),
      limitedRange: bit(30),
      chromaSitingLeft: bit(31),
    },
  };
}

/// The block layout of a frame, as pixelforge's `Layout`: band offsets in blocks, by
/// `[component][level][band]`, numbered from the smallest level.
export class Layout {
  constructor(width, height, yuv444) {
    this.width = width;
    this.height = height;
    this.yuv444 = yuv444;
    this.alignedWidth = Math.max(Math.ceil(width / ALIGNMENT) * ALIGNMENT, MINIMUM_IMAGE_SIZE);
    this.alignedHeight = Math.max(Math.ceil(height / ALIGNMENT) * ALIGNMENT, MINIMUM_IMAGE_SIZE);
    this.bands = [...Array(NUM_COMPONENTS)].map(() => [...Array(DECOMPOSITION_LEVELS)].map(() => []));
    this.count = 0;
    for (let level = DECOMPOSITION_LEVELS - 1; level >= 0; level--) {
      for (let component = 0; component < NUM_COMPONENTS; component++) {
        if (!this.hasComponent(level, component)) continue;
        const [w, h] = this.bandSize(level);
        const stride = Math.ceil(w / 32), rows = Math.ceil(h / 32);
        for (let band = firstBand(level); band < NUM_BANDS; band++) {
          this.bands[component][level][band] = { offset: this.count, stride, rows };
          this.count += stride * rows;
        }
      }
    }
  }

  /// Whether `component` has bands at `level`: chroma has none at level 0 in 4:2:0.
  hasComponent(level, component) {
    return !(level === 0 && component !== 0 && !this.yuv444);
  }

  /// The width and height of each band at `level`.
  bandSize(level) {
    return [this.alignedWidth >> (level + 1), this.alignedHeight >> (level + 1)];
  }

  /// The size of the planes of `component`.
  planeSize(component) {
    if (component === 0 || this.yuv444) return [this.width, this.height];
    return [Math.ceil(this.width / 2), Math.ceil(this.height / 2)];
  }
}

function firstBand(level) {
  return level === DECOMPOSITION_LEVELS - 1 ? 0 : 1;
}

/// Where each block of `bytes` (a whole frame) starts, in 32-bit words, by block index:
/// `MISSING` for blocks that the frame does not have. Throws on a malformed frame.
export function scanFrame(bytes, layout) {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const offsets = new Uint32Array(layout.count).fill(MISSING);
  let header = null;
  let offset = 0;
  while (offset + 8 <= bytes.length) {
    const sequence = parseSequenceHeader(view, offset);
    if (sequence) {
      header = sequence;
      offset += 8;
      continue;
    }
    const w0 = view.getUint32(offset, true);
    const w1 = view.getUint32(offset + 4, true);
    const size = ((w0 >>> 16) & 0xfff) * 4;
    const index = w1 >>> 8;
    if (size < 8 || offset + size > bytes.length) throw new Error(`a block of ${size} bytes with ${bytes.length - offset} left`);
    if (index >= layout.count) throw new Error(`block ${index} of ${layout.count}`);
    if (offsets[index] === MISSING) offsets[index] = offset / 4;
    offset += size;
  }
  if (offset !== bytes.length) throw new Error(`${bytes.length - offset} bytes left over`);
  return { offsets, header };
}

/// The first start-of-frame header in a frame.
export function frameHeader(bytes) {
  if (bytes.length < 8 || bytes.byteOffset % 4) return null;
  return parseSequenceHeader(new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength), 0);
}

/// Decodes PyroWave frames into three planes (Y, Cb, Cr: `r32float` textures, values 0 to 1).
export class PyroWaveDecoder {
  constructor(device) {
    this.device = device;
    this.dequant = device.createComputePipeline({
      label: "PyroWave dequantization",
      layout: "auto",
      compute: { module: device.createShaderModule({ code: DEQUANT_WGSL }), entryPoint: "main" },
    });
    this.idwt = device.createComputePipeline({
      label: "PyroWave inverse transform",
      layout: "auto",
      compute: { module: device.createShaderModule({ code: IDWT_WGSL }), entryPoint: "main" },
    });
    this.session = null;
  }

  /// Decode a whole frame (a Uint8Array, 4-byte aligned) into `this.planes`, and return its
  /// start-of-frame header. The work is queued; WebGPU orders what reads the planes after it.
  decode(bytes) {
    const header = frameHeader(bytes);
    if (!header || header.code !== 0) throw new Error("the frame does not start with a start-of-frame header");
    const s = this.session;
    if (!s || s.layout.width !== header.width || s.layout.height !== header.height || s.layout.yuv444 !== header.yuv444) {
      this.destroySession();
      this.session = this.createSession(new Layout(header.width, header.height, header.yuv444));
    }
    const session = this.session;
    const { offsets } = scanFrame(bytes, session.layout);
    this.device.queue.writeBuffer(session.offsets, 0, offsets);

    const size = bytes.length + PAYLOAD_PADDING;
    if (!session.payload || session.payload.size < size) {
      session.payload?.destroy();
      session.payload = this.device.createBuffer({
        label: "PyroWave payload",
        size: Math.max(size * 2, 1 << 20),
        usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST,
      });
      session.dequantGroups = null;
    }
    // The bytes after the frame's, up to the padding, are zero.
    const padded = new Uint8Array(size);
    padded.set(bytes);
    this.device.queue.writeBuffer(session.payload, 0, padded);
    session.dequantGroups ??= session.dequantPasses.map(pass => this.device.createBindGroup({
      layout: this.dequant.getBindGroupLayout(0),
      entries: [
        { binding: 0, resource: pass.view },
        { binding: 1, resource: { buffer: session.offsets } },
        { binding: 2, resource: { buffer: session.payload } },
        { binding: 3, resource: { buffer: pass.uniform } },
      ],
    }));

    const encoder = this.device.createCommandEncoder({ label: "PyroWave decode" });
    const compute = encoder.beginComputePass();
    compute.setPipeline(this.dequant);
    session.dequantPasses.forEach((pass, i) => {
      compute.setBindGroup(0, session.dequantGroups[i]);
      compute.dispatchWorkgroups(pass.groups[0], pass.groups[1]);
    });
    compute.setPipeline(this.idwt);
    for (const pass of session.idwtPasses) {
      compute.setBindGroup(0, pass.group);
      compute.dispatchWorkgroups(pass.groups[0], pass.groups[1]);
    }
    compute.end();
    this.device.queue.submit([encoder.finish()]);
    return header;
  }

  /// The planes of the last frame decoded.
  get planes() {
    return this.session?.planes ?? null;
  }

  get layout() {
    return this.session?.layout ?? null;
  }

  createSession(layout) {
    const device = this.device;
    const usage = GPUTextureUsage.STORAGE_BINDING | GPUTextureUsage.TEXTURE_BINDING;
    // Per component and level, the four bands (LL, HL, LH, HH) as layers.
    const bands = [...Array(NUM_COMPONENTS)].map((_, component) => [...Array(DECOMPOSITION_LEVELS)].map((_, level) => {
      if (!layout.hasComponent(level, component)) return null;
      const [width, height] = layout.bandSize(level);
      return device.createTexture({ size: [width, height, NUM_BANDS], format: "r32float", usage });
    }));
    const planes = [0, 1, 2].map(component => {
      const [width, height] = layout.planeSize(component);
      return device.createTexture({
        label: `PyroWave plane ${component}`,
        size: [width, height],
        format: "r32float",
        usage: usage | GPUTextureUsage.COPY_SRC,
      });
    });
    const uniform = words => {
      const buffer = device.createBuffer({ size: 16, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
      device.queue.writeBuffer(buffer, 0, new Int32Array(words));
      return buffer;
    };
    const uniforms = [];

    // The bands in the order pixelforge dispatches them: by level from the largest.
    const dequantPasses = [];
    for (let level = 0; level < DECOMPOSITION_LEVELS; level++) {
      for (let component = 0; component < NUM_COMPONENTS; component++) {
        if (!layout.hasComponent(level, component)) continue;
        const view = bands[component][level].createView({ dimension: "2d-array" });
        for (let band = firstBand(level); band < NUM_BANDS; band++) {
          const blocks = layout.bands[component][level][band];
          const buffer = uniform([band, blocks.offset, blocks.stride, level < FP16_LEVELS ? 1 : 0]);
          uniforms.push(buffer);
          dequantPasses.push({ view, uniform: buffer, groups: [blocks.stride, blocks.rows] });
        }
      }
    }

    const idwtPasses = [];
    for (let level = DECOMPOSITION_LEVELS - 1; level >= 0; level--) {
      const [w, h] = layout.bandSize(level);
      for (let component = 0; component < NUM_COMPONENTS; component++) {
        if (!layout.hasComponent(level, component)) continue;
        const toPlane = level === 0 || !layout.hasComponent(level - 1, component);
        const target = toPlane
          ? planes[component].createView()
          : bands[component][level - 1].createView({ dimension: "2d", baseArrayLayer: 0, arrayLayerCount: 1 });
        const flags = toPlane ? 1 : (level - 1 < FP16_LEVELS ? 2 : 0);
        const buffer = uniform([h, w, flags, 0]);
        uniforms.push(buffer);
        idwtPasses.push({
          group: device.createBindGroup({
            layout: this.idwt.getBindGroupLayout(0),
            entries: [
              { binding: 0, resource: bands[component][level].createView({ dimension: "2d-array" }) },
              { binding: 1, resource: target },
              { binding: 2, resource: { buffer } },
            ],
          }),
          groups: [Math.ceil(h / 16), Math.ceil(w / 16)],
        });
      }
    }

    return {
      layout,
      bands,
      planes,
      uniforms,
      offsets: device.createBuffer({ size: layout.count * 4, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST }),
      payload: null,
      dequantPasses,
      dequantGroups: null,
      idwtPasses,
    };
  }

  destroySession() {
    const s = this.session;
    if (!s) return;
    for (const texture of [...s.bands.flat(), ...s.planes]) texture?.destroy();
    for (const buffer of [...s.uniforms, s.offsets, s.payload]) buffer?.destroy();
    this.session = null;
  }

  destroy() {
    this.destroySession();
  }
}

/// Converts the planes to RGB and draws them on a canvas: the frame header's matrix, range,
/// chroma siting and transfer. A PQ (HDR10) frame goes to a canvas in extended range, which
/// shows it in HDR where the browser and the display can.
const RENDER_WGSL = /* wgsl */ `
struct Params {
  // Bit 0: limited range. Bit 1: BT.2020 matrix. Bit 2: PQ transfer. Bit 3: BT.2020 primaries.
  // Bit 4: 4:2:0. Bit 5: chroma sited on the left. Bit 6: 10-bit samples.
  flags: u32,
  // The luminance of SDR white, in nits, that a PQ frame is shown relative to.
  sdr_white: f32,
}

@group(0) @binding(0) var plane_y: texture_2d<f32>;
@group(0) @binding(1) var plane_cb: texture_2d<f32>;
@group(0) @binding(2) var plane_cr: texture_2d<f32>;
@group(0) @binding(3) var<uniform> params: Params;

struct Vertex {
  @builtin(position) position: vec4<f32>,
}

@vertex
fn vertex_main(@builtin(vertex_index) index: u32) -> Vertex {
  let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
  return Vertex(vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0));
}

fn load(plane: texture_2d<f32>, p: vec2<i32>) -> f32 {
  let size = vec2<i32>(textureDimensions(plane));
  return textureLoad(plane, clamp(p, vec2<i32>(0), size - 1), 0).x;
}

// Chroma at a chroma-plane position, linearly interpolated.
fn chroma(plane: texture_2d<f32>, at: vec2<f32>) -> f32 {
  let base = floor(at);
  let f = at - base;
  let p = vec2<i32>(base);
  let top = mix(load(plane, p), load(plane, p + vec2<i32>(1, 0)), f.x);
  let bottom = mix(load(plane, p + vec2<i32>(0, 1)), load(plane, p + vec2<i32>(1, 1)), f.x);
  return mix(top, bottom, f.y);
}

fn pq_eotf(e: vec3<f32>) -> vec3<f32> {
  let m1 = 2610.0 / 16384.0;
  let m2 = 2523.0 / 4096.0 * 128.0;
  let c1 = 3424.0 / 4096.0;
  let c2 = 2413.0 / 4096.0 * 32.0;
  let c3 = 2392.0 / 4096.0 * 32.0;
  let p = pow(clamp(e, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / m2));
  return 10000.0 * pow(max(p - c1, vec3<f32>(0.0)) / (c2 - c3 * p), vec3<f32>(1.0 / m1));
}

// sRGB's encoding, extended to values below 0 and above 1.
fn srgb_oetf(l: vec3<f32>) -> vec3<f32> {
  let a = abs(l);
  let e = select(1.055 * pow(a, vec3<f32>(1.0 / 2.4)) - 0.055, 12.92 * a, a <= vec3<f32>(0.0031308));
  return sign(l) * e;
}

@fragment
fn fragment_main(vertex: Vertex) -> @location(0) vec4<f32> {
  let flags = params.flags;
  let p = vec2<i32>(vertex.position.xy);
  var y = load(plane_y, p);
  var c: vec2<f32>;
  if ((flags & 16u) != 0u) {
    // 4:2:0: chroma sample (i, j) sits at luma (2i, 2j + 0.5) when sited left, else (2i + 0.5, 2j + 0.5).
    let offset = select(0.5, 0.0, (flags & 32u) != 0u);
    let at = (vertex.position.xy - vec2<f32>(0.5) - vec2<f32>(offset, 0.5)) / 2.0;
    c = vec2<f32>(chroma(plane_cb, at), chroma(plane_cr, at));
  } else {
    c = vec2<f32>(load(plane_cb, p), load(plane_cr, p));
  }

  // The samples' codes, then normalized Y' (0 to 1) and Cb, Cr (-0.5 to 0.5).
  var yn: f32;
  var cn: vec2<f32>;
  if ((flags & 64u) != 0u) {
    // 10-bit codes in the high bits of 16-bit samples.
    let ycode = y * 65535.0 / 64.0;
    let ccode = c * 65535.0 / 64.0;
    if ((flags & 1u) != 0u) {
      yn = (ycode - 64.0) / 876.0;
      cn = (ccode - 512.0) / 896.0;
    } else {
      yn = ycode / 1023.0;
      cn = ccode / 1023.0 - 0.5;
    }
  } else {
    let ycode = y * 255.0;
    let ccode = c * 255.0;
    if ((flags & 1u) != 0u) {
      yn = (ycode - 16.0) / 219.0;
      cn = (ccode - 128.0) / 224.0;
    } else {
      yn = y;
      cn = c - 0.5;
    }
  }

  var kr = 0.2126;
  var kb = 0.0722;
  if ((flags & 2u) != 0u) {
    kr = 0.2627;
    kb = 0.0593;
  }
  let kg = 1.0 - kr - kb;
  let r = yn + 2.0 * (1.0 - kr) * cn.y;
  let b = yn + 2.0 * (1.0 - kb) * cn.x;
  let g = (yn - kr * r - kb * b) / kg;
  var rgb = vec3<f32>(r, g, b);

  if ((flags & 4u) != 0u) {
    // PQ: to light relative to SDR white, to BT.709 primaries, and sRGB-encoded in extended range.
    var light = pq_eotf(rgb) / params.sdr_white;
    if ((flags & 8u) != 0u) {
      light = mat3x3<f32>(
        vec3<f32>(1.6605, -0.1246, -0.0182),
        vec3<f32>(-0.5876, 1.1329, -0.1006),
        vec3<f32>(-0.0728, -0.0083, 1.1187)) * light;
    }
    rgb = srgb_oetf(light);
  } else {
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
  }
  return vec4<f32>(rgb, 1.0);
}
`;

/// The flags of the render shader for a frame header, and whether the samples are 10-bit.
export function renderFlags(header, tenBit) {
  const c = header.color;
  return (c.limitedRange ? 1 : 0) | (c.bt2020Matrix ? 2 : 0) | (c.pq ? 4 : 0) | (c.bt2020Primaries ? 8 : 0)
    | (header.yuv444 ? 0 : 16) | (c.chromaSitingLeft ? 32 : 0) | (tenBit ? 64 : 0);
}

/// The luminance of SDR white (ITU-R BT.2408), that a PQ frame is shown relative to.
export const SDR_WHITE_NITS = 203;

/// Draws decoded planes on a canvas.
export class PyroWaveRenderer {
  constructor(device, canvas) {
    this.device = device;
    this.canvas = canvas;
    this.context = canvas?.getContext("webgpu");
    this.format = "rgba16float";
    this.pipeline = device.createRenderPipeline({
      label: "PyroWave to RGB",
      layout: "auto",
      vertex: { module: device.createShaderModule({ code: RENDER_WGSL }), entryPoint: "vertex_main" },
      fragment: {
        module: device.createShaderModule({ code: RENDER_WGSL }),
        entryPoint: "fragment_main",
        targets: [{ format: this.format }],
      },
      primitive: { topology: "triangle-list" },
    });
    this.params = device.createBuffer({ size: 16, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
    this.hdr = null;
    this.group = null;
    this.planes = null;
  }

  /// Draw `planes` (of a frame with `header`) at their size.
  draw(planes, header, tenBit) {
    const [width, height] = [planes[0].width, planes[0].height];
    const hdr = header.color.pq;
    if (this.canvas.width !== width || this.canvas.height !== height || this.hdr !== hdr) {
      this.canvas.width = width;
      this.canvas.height = height;
      this.hdr = hdr;
      // Extended range shows light above SDR white, where the display can.
      this.context.configure({
        device: this.device,
        format: this.format,
        alphaMode: "opaque",
        colorSpace: "srgb",
        toneMapping: { mode: hdr ? "extended" : "standard" },
      });
    }
    const encoder = this.device.createCommandEncoder({ label: "PyroWave draw" });
    this.record(encoder, this.context.getCurrentTexture().createView(), planes, header, tenBit);
    this.device.queue.submit([encoder.finish()]);
  }

  /// Record drawing `planes` into `view` (`rgba16float`, the planes' size).
  record(encoder, view, planes, header, tenBit) {
    if (this.planes !== planes) {
      this.planes = planes;
      this.group = this.device.createBindGroup({
        layout: this.pipeline.getBindGroupLayout(0),
        entries: [
          ...planes.map((plane, binding) => ({ binding, resource: plane.createView() })),
          { binding: 3, resource: { buffer: this.params } },
        ],
      });
    }
    const params = new ArrayBuffer(16);
    new Uint32Array(params, 0, 1)[0] = renderFlags(header, tenBit);
    new Float32Array(params, 4, 1)[0] = SDR_WHITE_NITS;
    this.device.queue.writeBuffer(this.params, 0, params);

    const pass = encoder.beginRenderPass({
      colorAttachments: [{
        view,
        loadOp: "clear",
        storeOp: "store",
        clearValue: [0, 0, 0, 1],
      }],
    });
    pass.setPipeline(this.pipeline);
    pass.setBindGroup(0, this.group);
    pass.draw(3);
    pass.end();
  }

  destroy() {
    this.params.destroy();
    try { this.context.unconfigure(); } catch { /* Not configured. */ }
  }
}

/// Whether this browser can decode PyroWave: it needs WebGPU.
export async function pyrowaveAdapter() {
  if (!navigator.gpu) return null;
  try {
    return await navigator.gpu.requestAdapter({ powerPreference: "high-performance" });
  } catch {
    return null;
  }
}

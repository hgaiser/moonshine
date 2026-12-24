// The browser stream: a Moonshine client in the control panel.
//
// WebTransport carries the stream (see ui/src/stream.rs for the protocol): video and audio as
// datagrams, control messages and input on one bidirectional stream. While an application in the
// session records, the microphone goes to the server too (Opus, in datagrams). WebCodecs decodes the video
// (shown in a <video> element, or drawn on a canvas) and the audio (played through an
// AudioWorklet). PyroWave, which WebCodecs does not have, is decoded with WebGPU (pyrowave.js) and
// drawn on a canvas. Input goes to the server as Moonlight input packets, so the server handles it as
// it handles Moonlight's.
//
// play.js opens a stream with `window.MoonshineStream.open(...)`.

import { FrameShards, parseVideoDatagram } from "/fec.js";
import { OnScreenPad } from "/stream-pad.js";
import { ExtensionControl } from "/control.js";

const CLIENT = { start: 1, input: 2, keyFrame: 3, stop: 4, ping: 5, invalidate: 6, control: 7 };
const SERVER = { ready: 1, feedback: 2, ended: 3, pong: 4, error: 5, microphone: 6 };
const DATAGRAM = { video: 1, audio: 2, microphone: 3 };

// A frame that is still incomplete this long after a newer frame arrived is lost. The server sends
// a frame's datagrams before the next frame's, so only reordering on the way delays them. Short,
// because the encoder must still hold a reference from before the loss.
const LOSS_TIMEOUT_MS = 40;
// How often to ask again for a key frame while the stream waits for one (backs off up to max).
const KEY_FRAME_RETRY_MS = 250;
const KEY_FRAME_RETRY_MAX_MS = 2000;
// Minimum interval between console warnings for incomplete frames.
const LOSS_LOG_INTERVAL_MS = 2000;
// Incoming WebTransport datagrams to buffer so a large key-frame burst does not drop head shards.
const INCOMING_DATAGRAM_BUFFER = 4096;
// How long to wait for the recovery frame after a loss (plus the round trip), before a key frame.
const RECOVERY_TIMEOUT_MS = 250;
// A decoder error this soon after a recovery frame means that the decoder cannot use them.
const RECOVERY_ERROR_MS = 1000;
// The audio buffer target.
const AUDIO_TARGET_S = 0.03;
// The microphone: Opus packets of 10 ms, with in-band FEC against lost packets.
const MICROPHONE_PACKET_S = 0.01;
const MICROPHONE_BITRATE = 32000;

// Moonlight input packet types.
const INPUT = {
  keyDown: 0x03, keyUp: 0x04, mouseAbsolute: 0x05, mouseRelative: 0x07, buttonDown: 0x08, buttonUp: 0x09,
  scroll: 0x0a, hscroll: 0x55000001, touch: 0x55000002, gamepadArrival: 0x55000004, gamepadUpdate: 0x0c,
};
const RUMBLE_DATA = 0x010b;

// Trackpad mode for touch screens (as in Moonlight): one finger moves the mouse relative to where
// it is, a tap clicks, a two-finger tap right-clicks, two fingers scroll, and a tap followed by a
// touch that stays down drags.
const TAP_MS = 250; // A touch shorter than this, that does not move, is a tap.
const TAP_SLOP_PX = 10; // How far a tap can move.
const DRAG_GAP_MS = 300; // A touch this soon after a tap starts a drag.
const SCROLL_SCALE = 2; // Scroll units per CSS pixel of two-finger movement.

const isTouchDevice = () => navigator.maxTouchPoints > 0 && Boolean(window.matchMedia?.("(pointer: coarse)").matches);

// KeyboardEvent.code to Windows virtual-key code (what Moonlight sends).
const VK = (() => {
  const map = {
    Backspace: 0x08, Tab: 0x09, Enter: 0x0d, NumpadEnter: 0x0d, Pause: 0x13, CapsLock: 0x14, Escape: 0x1b, Space: 0x20,
    PageUp: 0x21, PageDown: 0x22, End: 0x23, Home: 0x24, ArrowLeft: 0x25, ArrowUp: 0x26, ArrowRight: 0x27, ArrowDown: 0x28,
    PrintScreen: 0x2c, Insert: 0x2d, Delete: 0x2e, MetaLeft: 0x5b, MetaRight: 0x5c, NumpadMultiply: 0x6a, NumpadAdd: 0x6b,
    NumpadComma: 0x6c, NumpadSubtract: 0x6d, NumpadDecimal: 0x6e, NumpadDivide: 0x6f, NumLock: 0x90, ScrollLock: 0x91,
    ShiftLeft: 0xa0, ShiftRight: 0xa1, ControlLeft: 0xa2, ControlRight: 0xa3, AltLeft: 0xa4, AltRight: 0xa5,
    Semicolon: 0xba, Equal: 0xbb, Comma: 0xbc, Minus: 0xbd, Period: 0xbe, Slash: 0xbf, Backquote: 0xc0,
    BracketLeft: 0xdb, Backslash: 0xdc, BracketRight: 0xdd, Quote: 0xde, IntlBackslash: 0xe2,
  };
  for (let i = 0; i < 26; i++) map["Key" + String.fromCharCode(65 + i)] = 0x41 + i;
  for (let i = 0; i < 10; i++) { map["Digit" + i] = 0x30 + i; map["Numpad" + i] = 0x60 + i; }
  for (let i = 1; i <= 24; i++) map["F" + i] = 0x6f + i;
  return map;
})();

// Gamepad API "standard" mapping to Moonlight button flags (bit 16 and up go in the second field).
const PAD_BUTTONS = [
  0x1000, 0x2000, 0x4000, 0x8000, // A B X Y
  0x0100, 0x0200, 0, 0, // LB RB (LT and RT are analog)
  0x0020, 0x0010, 0x0040, 0x0080, // back start LS RS
  0x0001, 0x0002, 0x0004, 0x0008, // dpad up down left right
  0x0400, 0x100000, // home, touchpad
];

const CODEC_TESTS = {
  hevc: "hvc1.1.6.L153.B0",
  h264: "avc1.640033",
  av1: "av01.0.13M.08",
};

/// The names that the control panel shows for the codecs.
const CODEC_NAMES = { hevc: "HEVC", h264: "H.264", av1: "AV1", pyrowave: "PyroWave" };

// 10-bit (HDR) profiles: HEVC Main 10, AV1 Main at 10 bits.
const CODEC_TESTS_10BIT = {
  hevc: "hvc1.2.4.L153.B0",
  av1: "av01.0.13M.10",
};

/// Whether this browser can decode PyroWave: it needs WebGPU.
let pyrowaveSupport = null;
function canDecodePyroWave() {
  pyrowaveSupport ??= import("/pyrowave.js").then(m => m.pyrowaveAdapter()).then(Boolean).catch(() => false);
  return pyrowaveSupport;
}

/// The codecs this browser decodes (in 10 bits with `tenBit`), best (hardware) first. PyroWave,
/// last, only when the user chooses it.
async function decodableCodecs(tenBit = false) {
  const found = [];
  if (typeof VideoDecoder !== "undefined") found.push(...await videoDecoderCodecs(tenBit));
  if (await canDecodePyroWave()) found.push("pyrowave");
  return found;
}

/// The codecs WebCodecs decodes here, plus which ones support "prefer-hardware".
const hardwareCodecs = new Set();
async function videoDecoderCodecs(tenBit) {
  const found = [];
  for (const acceleration of ["prefer-hardware", "no-preference"]) {
    for (const [name, codec] of Object.entries(tenBit ? CODEC_TESTS_10BIT : CODEC_TESTS)) {
      if (found.includes(name)) continue;
      try {
        const { supported } = await VideoDecoder.isConfigSupported({ codec, hardwareAcceleration: acceleration, optimizeForLatency: true });
        if (supported) {
          found.push(name);
          if (acceleration === "prefer-hardware") hardwareCodecs.add(`${name}:${tenBit ? 10 : 8}`);
        }
      } catch { /* Not supported. */ }
    }
  }
  return found;
}

/// What is missing for streaming in this browser, or null.
function missingFeatures() {
  if (!window.isSecureContext) return "Open the control panel over HTTPS to stream. Browsers allow streaming only on secure pages.";
  if (typeof WebTransport === "undefined") return "This browser has no WebTransport. Use a recent Chrome, Edge, Firefox or Safari.";
  if (typeof VideoDecoder === "undefined") return "This browser has no WebCodecs video decoder. Use a recent Chrome, Edge, Firefox or Safari.";
  return null;
}

// ---------- Bitstream helpers ----------

/// The NAL units of an Annex B bitstream: [type byte offset, end offset].
function* nalUnits(data) {
  let i = 0, start = -1;
  while (i + 3 <= data.length) {
    if (data[i] === 0 && data[i + 1] === 0 && (data[i + 2] === 1 || (data[i + 2] === 0 && data[i + 3] === 1))) {
      const header = i + (data[i + 2] === 1 ? 3 : 4);
      if (start >= 0) yield [start, i];
      start = header;
      i = header;
    } else i++;
  }
  if (start >= 0) yield [start, data.length];
}

/// Remove emulation prevention bytes (00 00 03).
function unescape(nal) {
  const out = [];
  for (let i = 0; i < nal.length; i++) {
    if (i >= 2 && nal[i] === 3 && nal[i - 1] === 0 && nal[i - 2] === 0) continue;
    out.push(nal[i]);
  }
  return out;
}

const hex = (n, width = 2) => n.toString(16).toUpperCase().padStart(width, "0");

/// The WebCodecs codec string for a key frame, from its parameter sets.
function codecString(codec, data, tenBit) {
  if (codec === "h264") {
    for (const [s, e] of nalUnits(data)) {
      if ((data[s] & 0x1f) === 7 && e - s >= 4) return `avc1.${hex(data[s + 1])}${hex(data[s + 2])}${hex(data[s + 3])}`.toLowerCase();
    }
    return CODEC_TESTS.h264;
  }
  if (codec === "hevc") {
    for (const [s, e] of nalUnits(data)) {
      if (((data[s] >> 1) & 0x3f) !== 33) continue; // SPS
      const sps = unescape(data.subarray(s + 2, Math.min(e, s + 40)));
      if (sps.length < 13) break;
      const profile = sps[1] & 0x1f, tier = (sps[1] >> 5) & 1, level = sps[12];
      return `hvc1.${profile}.${profile === 2 ? 4 : 6}.${tier ? "H" : "L"}${level}.B0`;
    }
    return tenBit ? CODEC_TESTS_10BIT.hevc : CODEC_TESTS.hevc;
  }
  return tenBit ? CODEC_TESTS_10BIT.av1 : CODEC_TESTS.av1;
}

// ---------- Moonlight input packets ----------

function packet(type, size) {
  const buffer = new ArrayBuffer(4 + size);
  const view = new DataView(buffer);
  view.setUint32(0, type >>> 0, true);
  return { buffer, view };
}

function keyPacket(down, vk, modifiers) {
  const { buffer, view } = packet(down ? INPUT.keyDown : INPUT.keyUp, 6);
  view.setUint16(5, vk, true);
  view.setUint8(7, modifiers);
  return buffer;
}

function modifiersOf(e) {
  return (e.shiftKey ? 0x01 : 0) | (e.ctrlKey ? 0x02 : 0) | (e.altKey ? 0x04 : 0) | (e.metaKey ? 0x08 : 0);
}

// For each channel in Vorbis order (what an OpusHead mapping uses), its index in WAVE order (what
// the server's mapping uses, and what WebAudio and the decoders output). Tested in Chromium and
// Firefox: with this, channel n of the server comes out as channel n.
const WAVE_OF_VORBIS = { 6: [0, 2, 1, 4, 5, 3], 8: [0, 2, 1, 6, 7, 4, 5, 3] };

/// The OpusHead (RFC 7845) for a multistream layout, mapping family 1.
function opusHead(params) {
  const channels = params.audio_channels;
  const head = new Uint8Array(21 + channels), view = new DataView(head.buffer);
  head.set([..."OpusHead"].map(c => c.charCodeAt(0)));
  head[8] = 1; // version
  head[9] = channels;
  view.setUint16(10, 0, true); // pre-skip
  view.setUint32(12, params.audio_sample_rate, true);
  view.setInt16(16, 0, true); // output gain
  head[18] = 1; // mapping family: Vorbis order
  head[19] = params.audio_streams;
  head[20] = params.audio_coupled_streams;
  head.set(WAVE_OF_VORBIS[channels].map(w => params.audio_mapping[w]), 21);
  return head;
}

const clamp16 = v => Math.max(-32768, Math.min(32767, Math.round(v)));

// ---------- Renderers ----------

/// Whether this browser can show the frames in a <video> element.
const canPlayFrames = () => typeof MediaStreamTrackGenerator !== "undefined";

/// Shows frames in a <video> element, through a generated video track (Chromium). The browser
/// shows an HDR (PQ) frame in HDR on an HDR display, which a canvas cannot. Not slower than the
/// canvas (a test on Android: 20 ms against 22.5 ms to the expected display time).
class VideoRenderer {
  constructor(video) {
    this.video = video;
    this.track = new MediaStreamTrackGenerator({ kind: "video" });
    this.writer = this.track.writable.getWriter();
    this.pending = 0;
    video.srcObject = new MediaStream([this.track]);
    this.play();
  }

  /// Takes the frame: the track closes it once it was written.
  draw(frame) {
    // A frame is still waiting: drop this one rather than queue behind it.
    if (this.pending > 1) { frame.close(); return; }
    this.pending++;
    this.writer.write(frame).catch(() => frame.close()).finally(() => this.pending--);
  }

  play() {
    this.video.play().catch(() => { /* Played after the next user gesture. */ });
  }

  close() {
    this.writer.close().catch(() => {});
    this.track.stop();
    this.video.srcObject = null;
  }
}

/// Draws frames on a 2D canvas, for browsers without generated video tracks. The browser converts
/// each frame from its color space (in the bitstream) to the canvas's sRGB: an HDR (PQ) frame is
/// tone-mapped to SDR. Coalesces to the latest frame per animation frame so slow synchronous
/// `drawImage` calls (e.g. VA-API readback on Wayland) do not pile up and starve datagram reads.
class CanvasRenderer {
  constructor(canvas, width, height) {
    canvas.width = width;
    canvas.height = height;
    this.view = canvas;
    this.context = canvas.getContext("2d", { alpha: false, desynchronized: true });
    this.pending = null;
    this.raf = 0;
  }

  /// Takes the frame and closes it once drawn, or replaces an older unrendered frame.
  draw(frame) {
    this.pending?.close();
    this.pending = frame;
    if (this.raf) return;
    this.raf = requestAnimationFrame(() => {
      this.raf = 0;
      const next = this.pending;
      this.pending = null;
      if (!next) return;
      this.context.drawImage(next, 0, 0, this.view.width, this.view.height);
      next.close();
    });
  }

  play() {}

  close() {
    if (this.raf) { cancelAnimationFrame(this.raf); this.raf = 0; }
    this.pending?.close();
    this.pending = null;
  }
}

/// Decodes PyroWave frames with WebGPU and draws them on a canvas. In HDR the canvas shows light
/// above SDR white where the browser and the display can.
class PyroWaveRenderer {
  static async create(canvas, onLost) {
    const pyrowave = await import("/pyrowave.js");
    const adapter = await pyrowave.pyrowaveAdapter();
    if (!adapter) throw new Error("this browser has no WebGPU, which PyroWave needs");
    const device = await adapter.requestDevice();
    device.lost.then(info => { if (info.reason !== "destroyed") onLost(info.message); });
    return new PyroWaveRenderer(pyrowave, device, canvas);
  }

  constructor(pyrowave, device, canvas) {
    this.device = device;
    this.decoder = new pyrowave.PyroWaveDecoder(device);
    this.renderer = new pyrowave.PyroWaveRenderer(device, canvas);
    this.pending = 0;
    // The newest frame that waits for the GPU, which drops the frames before it.
    this.waiting = null;
    this.closed = false;
  }

  /// Decode and draw a frame (a Uint8Array). Calls `done` with the time to the end of the decode
  /// on the GPU, and the frame header, or with null when a newer frame replaced it while it waited
  /// for the GPU. Throws on a malformed frame.
  draw(data, tenBit, done) {
    // The decoder reads the frame as 32-bit words.
    const bytes = data.byteOffset % 4 ? data.slice() : data;
    if (this.pending > 1) {
      // The GPU is behind. Every frame stands alone, so only the newest has to wait: it is drawn
      // once the GPU is free, also when no frame comes after it (a static screen).
      this.waiting?.done(null);
      this.waiting = { bytes, tenBit, done };
      return;
    }
    this.submit(bytes, tenBit, done);
  }

  submit(bytes, tenBit, done) {
    const started = performance.now();
    const header = this.decoder.decode(bytes);
    // Resolves once the work submitted so far, the decode, is done.
    this.device.queue.onSubmittedWorkDone().then(() => done(performance.now() - started, header));
    this.renderer.draw(this.decoder.planes, header, tenBit);
    this.pending++;
    this.device.queue.onSubmittedWorkDone().then(() => {
      this.pending--;
      const next = this.waiting;
      this.waiting = null;
      if (next && !this.closed) {
        try {
          this.submit(next.bytes, next.tenBit, next.done);
        } catch (e) {
          console.warn("A PyroWave frame could not be decoded:", e);
        }
      }
    });
  }

  play() {}

  close() {
    this.closed = true;
    this.decoder.destroy();
    this.renderer.destroy();
    this.device.destroy();
  }
}

// ---------- The player ----------

class Player {
  constructor(options) {
    this.options = options;
    this.closed = false;
    this.held = new Set();
    this.buttons = new Set();
    this.pads = new Map(); // gamepad.index (or "screen", the on-screen controller) -> { slot, state }
    this.stats = { frames: 0, lost: 0, recovered: 0, bytes: 0, decodeMs: [], receiveMs: [], rtt: null, since: performance.now(), keyRequests: 0, recoveries: 0 };
    this.totals = { frames: 0, audioPackets: 0 };
    this.frames = new Map();
    this.next = null;
    this.waitingKey = true;
    this.lastKeyRequest = 0;
    this.keyRetryMs = KEY_FRAME_RETRY_MS;
    this.lastLossLog = 0;
    this.droppedIncoming = null;
    this.preferHardware = false;
    // After a loss: { lost (the first lost frame), since }, until a recovery frame or key frame.
    this.recovering = null;
    // Reference frame invalidation; off when the decoder fails on a recovery frame.
    this.invalidation = true;
    this.lastRecovery = -Infinity;
    this.decodeStart = new Map();
    this.audioSequence = null;
    this.listeners = [];
    this.touchMode = localStorage.getItem("stream-touch-mode") === "direct" ? "direct" : "trackpad";
    this.touches = new Map(); // pointerId -> { x, y } (CSS pixels), for trackpad mode
    this.gesture = null;
    this.lastTap = null;
    this.rest = { x: 0, y: 0, scroll: 0 };
  }

  // -- UI --

  buildUi() {
    // The <video> element where the browser can feed it; the canvas otherwise, or when asked
    // (options.renderer "canvas", or localStorage "moonshine-stream-renderer" = "canvas", to compare).
    const forced = this.options.renderer ?? localStorage.getItem("moonshine-stream-renderer");
    // PyroWave draws on a canvas of its own.
    this.useVideo = canPlayFrames() && forced !== "canvas" && this.options.codec !== "pyrowave";
    const root = document.createElement("div");
    root.className = "stream-root";
    root.innerHTML = `
      ${this.useVideo
        ? `<video class="stream-video" tabindex="0" aria-label="The stream" muted playsinline disablepictureinpicture disableremoteplayback></video>`
        : `<canvas class="stream-video" tabindex="0" aria-label="The stream"></canvas>`}
      <div class="stream-edge" aria-hidden="true"></div>
      <div class="stream-bar" role="toolbar" aria-label="Stream">
        <span class="stream-title"></span>
        <button class="btn sm" data-act="fullscreen" title="Ctrl+Alt+Shift+X">Full screen</button>
        <button class="btn sm" data-act="touch" hidden></button>
        <button class="btn sm" data-act="pad" aria-pressed="false">Controller</button>
        <button class="btn sm" data-act="stats">Statistics</button>
        <button class="btn sm" data-act="disconnect" title="Ctrl+Alt+Shift+Q">Disconnect</button>
        <button class="btn sm danger" data-act="stop">Stop session</button>
      </div>
      <div class="stream-status" role="status"></div>
      <pre class="stream-stats" hidden></pre>
      <p class="stream-hint" hidden></p>`;
    document.body.appendChild(root);
    document.documentElement.classList.add("streaming");
    this.root = root;
    this.view = root.querySelector(".stream-video");
    this.status = root.querySelector(".stream-status");
    this.statsBox = root.querySelector(".stream-stats");
    this.statsBox.hidden = !this.options.stats;
    root.querySelector(".stream-title").textContent = this.options.title || "Stream";
    // Touch screens have no hover: a tap on the top edge shows the bar, a tap on the picture hides it.
    root.querySelector(".stream-edge").addEventListener("pointerdown", () => root.classList.add("bar-open"));
    this.view.addEventListener("pointerdown", () => root.classList.remove("bar-open"), true);
    root.querySelector(".stream-bar").addEventListener("click", e => {
      const action = e.target.closest("button")?.dataset.act;
      if (action === "fullscreen") this.toggleFullscreen();
      if (action === "stats") this.statsBox.hidden = !this.statsBox.hidden;
      if (action === "touch") this.setTouchMode(this.touchMode === "trackpad" ? "direct" : "trackpad");
      if (action === "pad") this.setScreenPad(!this.screenPad.visible);
      if (action === "disconnect") this.close("You disconnected. The session keeps running for a while; join it again from the control panel.");
      if (action === "stop") { this.send(CLIENT.stop); this.close("The session stopped."); }
    });
    this.setStatus("Connecting…");
    if (isTouchDevice()) this.root.querySelector('[data-act="touch"]').hidden = false;
    this.setTouchMode(this.touchMode);
    this.screenPad = new OnScreenPad(root, (flags, lt, rt, axes) => {
      const entry = this.pads.get("screen");
      if (entry) this.sendPadUpdate(entry.slot, flags, lt, rt, axes);
    });
    root.querySelector(".stream-edge").before(this.screenPad.root);
  }

  /// Show or hide the on-screen controller. Shown, it is a gamepad in the first free slot, as a
  /// physical pad; hidden, it disconnects.
  setScreenPad(show) {
    const button = this.root.querySelector('[data-act="pad"]');
    if (!show) {
      this.screenPad.hide();
      this.root.classList.remove("pad-on");
      const entry = this.pads.get("screen");
      if (entry) {
        this.pads.delete("screen");
        this.sendPadUpdate(entry.slot, 0, 0, 0, [0, 0, 0, 0]);
      }
      button.setAttribute("aria-pressed", "false");
      return;
    }
    if (this.pads.has("screen")) return;
    const slot = this.freeSlot();
    if (slot === null) { this.hint("Four gamepads are connected already. The on-screen controller cannot connect."); return; }
    this.pads.set("screen", { slot, state: "" });
    this.screenPad.show();
    this.root.classList.add("pad-on");
    this.sendArrival({ id: "on-screen controller", vibrationActuator: navigator.vibrate ? {} : null }, slot);
    button.setAttribute("aria-pressed", "true");
  }

  /// The first gamepad slot that no pad uses, or null.
  freeSlot() {
    const used = new Set([...this.pads.values()].map(p => p.slot));
    for (let slot = 0; slot < 4; slot++) if (!used.has(slot)) return slot;
    return null;
  }

  /// "trackpad": touch moves the mouse like a laptop's touchpad. "direct": touches go to the
  /// computer as touches, where they are on the picture.
  setTouchMode(mode) {
    this.endGesture(false);
    this.touchMode = mode;
    localStorage.setItem("stream-touch-mode", mode);
    const button = this.root.querySelector('[data-act="touch"]');
    button.textContent = mode === "trackpad" ? "Touch: trackpad" : "Touch: direct";
    button.title = mode === "trackpad"
      ? "Touch moves the mouse like a touchpad. Tap to click, tap with two fingers to right-click, drag two fingers to scroll, tap and then hold to drag."
      : "Touches go to the computer where they are on the picture.";
  }

  setStatus(text) {
    this.status.textContent = text || "";
    this.status.hidden = !text;
  }

  hint(text) {
    const el = this.root.querySelector(".stream-hint");
    el.textContent = text;
    el.hidden = !text;
  }

  async toggleFullscreen() {
    if (document.fullscreenElement) { await document.exitFullscreen(); return; }
    await this.enterFullscreen(false);
  }

  /// Full screen, and on a phone or tablet also landscape for a wide stream. Must run in a user
  /// gesture. `quiet`: no hint when it fails (the automatic attempt when the stream opens).
  async enterFullscreen(quiet) {
    if (!this.root.requestFullscreen) {
      if (!quiet) this.hint("This browser cannot show the stream in full screen. On an iPhone, you can try to add the control panel to the home screen and open it from there (not tested).");
      return;
    }
    try {
      await this.root.requestFullscreen({ navigationUI: "hide" });
    } catch (e) {
      if (!quiet) this.hint(`Full screen failed: ${e.message}`);
      return;
    }
    // Chromium: capture system keys (Alt+Tab, Escape) while in full screen.
    await navigator.keyboard?.lock?.().catch(() => {});
    // Browsers lock the orientation only in full screen, and only on devices that rotate.
    const wide = (this.params?.width ?? this.options.width ?? 16) >= (this.params?.height ?? this.options.height ?? 9);
    if (!isTouchDevice() || !wide) return;
    let locked = false;
    try {
      await screen.orientation.lock("landscape");
      locked = true;
    } catch { /* Safari and desktop browsers cannot lock it. */ }
    if (!locked && window.matchMedia?.("(orientation: portrait)").matches) {
      this.hint("Turn the device sideways for a larger picture.");
      const clear = () => { if (!window.matchMedia("(orientation: portrait)").matches) this.hint(""); };
      this.on(window, "resize", clear);
    }
  }

  // -- Connection --

  async open() {
    this.buildUi();
    // An AudioContext and full screen must start in a user gesture: start them now, before the
    // first await.
    try {
      this.audioContext = new AudioContext({ latencyHint: "interactive", sampleRate: 48000 });
    } catch {
      this.audioContext = null;
    }
    if (this.options.fullscreen) this.enterFullscreen(true);

    const missing = missingFeatures();
    if (missing) return this.fail(missing);

    // A chosen codec limits the list that Moonshine selects from to that codec. PyroWave needs
    // the user's choice: it takes far more bitrate than the others.
    const chosen = list => this.options.codec ? list.filter(c => c === this.options.codec) : list.filter(c => c !== "pyrowave");
    const codecs = chosen(await decodableCodecs());
    const codecs10 = chosen(await decodableCodecs(true));
    if (!codecs.length) {
      return this.fail(this.options.codec
        ? `This browser cannot decode ${CODEC_NAMES[this.options.codec]}. Select another codec in the advanced options.`
        : "This browser can decode none of the video codecs. Check that hardware decoding is on.");
    }

    let token;
    try {
      const response = await fetch("/api/stream/token", { method: "POST", headers: { "X-Moonshine-UI": "1" } });
      token = await response.json();
      if (!response.ok) throw new Error(token.error || `The request failed (${response.status}).`);
    } catch (e) {
      return this.fail(`Moonshine refused the stream: ${e.message}`);
    }

    const options = {};
    if (token.certificate_hash) {
      options.serverCertificateHashes = [{ algorithm: "sha-256", value: new Uint8Array(token.certificate_hash) }];
    }
    options.congestionControl = "low-latency";
    // Behind a reverse proxy, the stream does not go through the proxy: Moonshine names its own address.
    let host = token.host || location.hostname;
    if (host.includes(":") && !host.startsWith("[")) host = `[${host}]`;
    try {
      this.transport = new WebTransport(`https://${host}:${token.port}/stream?token=${token.token}`, options);
      await this.transport.ready;
    } catch (e) {
      const message = e.message || String(e);
      if (e.name === "SecurityError" || /Content Security Policy/i.test(message)) {
        return this.fail(`The page cannot connect to ${host}:${token.port} (${message}). Set stream_host in the [ui] table of config.toml.`);
      }
      return this.fail(`The stream connection to ${host}:${token.port} failed (${message}). Make sure that this device can reach that address, and that no firewall blocks UDP port ${token.port}. To use another address, set stream_host in the [ui] table of config.toml.`);
    }
    this.transport.closed.then(() => this.close("The connection closed.")).catch(() => this.close("The connection was lost."));

    const control = await this.transport.createBidirectionalStream();
    this.writer = control.writable.getWriter();
    this.readControl(control.readable.getReader());

    // Modern WebTransport uses incomingMaxBufferedDatagrams (Firefox 160+ removed the deprecated
    // incomingHighWaterMark, where assigning it silently becomes a no-op expando property).
    const datagrams = this.transport.datagrams;
    if ("incomingMaxBufferedDatagrams" in datagrams) {
      try { datagrams.incomingMaxBufferedDatagrams = INCOMING_DATAGRAM_BUFFER; } catch { /* Not in every browser. */ }
    } else if ("incomingHighWaterMark" in datagrams) {
      try { datagrams.incomingHighWaterMark = INCOMING_DATAGRAM_BUFFER; } catch { /* Not in every browser. */ }
    }
    this.readDatagrams(datagrams.readable.getReader());

    // Firefox before neqo 0.30 (including Firefox 153 ESR) has a hardcoded 10-datagram inbound
    // QUIC queue (fixed in neqo PR #3761) that drops bursts regardless of incomingHighWaterMark.
    const firefox = navigator.userAgent.match(/Firefox\/(\d+)/);
    const maxDatagramBurst = firefox && Number(firefox[1]) < 158 && !("incomingMaxBufferedDatagrams" in datagrams) ? 6 : null;

    this.setStatus("Starting the application…");
    this.send(CLIENT.start, new TextEncoder().encode(JSON.stringify({
      application_id: this.options.applicationId ?? 0,
      width: this.options.width,
      height: this.options.height,
      fps: this.options.fps,
      bitrate_kbps: this.options.bitrateKbps,
      audio_channels: this.options.audioChannels ?? 2,
      hdr: Boolean(this.options.hdr),
      yuv444: Boolean(this.options.yuv444),
      codecs,
      codecs_10bit: codecs10,
      ...(maxDatagramBurst ? { max_datagram_burst: maxDatagramBurst } : {}),
    })));
  }

  async onReady(params) {
    this.params = params;
    this.streamWidth = params.width;
    this.streamHeight = params.height;
    this.preferHardware = hardwareCodecs.has(`${params.codec}:${params.hdr ? 10 : 8}`);
    if (params.codec === "pyrowave") {
      if (this.useVideo) return this.fail("The session streams PyroWave. Select PyroWave in the advanced options to stream it here.");
      try {
        this.renderer = await PyroWaveRenderer.create(this.view, message => this.fail(`The GPU stopped: ${message}`));
      } catch (e) {
        return this.fail(`PyroWave cannot run here: ${e.message}`);
      }
      // Every PyroWave frame stands alone: a lost frame needs no recovery frame, the next frame
      // replaces it. A key frame request makes the server send its last frame again.
      this.invalidation = false;
    } else {
      this.renderer = this.useVideo ? new VideoRenderer(this.view) : new CanvasRenderer(this.view, params.width, params.height);
    }
    this.root.querySelector(".stream-title").textContent =
      `${this.options.title || "Stream"} · ${params.width}×${params.height} @ ${params.fps} · ${CODEC_NAMES[params.codec] ?? params.codec.toUpperCase()}`;
    await this.setupAudio(params).catch(e => this.hint(`No audio: ${e.message}`));
    this.bindInput();
    this.control = new ExtensionControl(this, CLIENT.control);
    this.keepAwake();
    this.timers = [
      setInterval(() => this.ping(), 1000),
      setInterval(() => this.checkLoss(), 20),
      setInterval(() => this.renderStats(), 500),
    ];
    this.pollGamepads();
    if (this.options.controller) this.setScreenPad(true);
    this.setStatus("Waiting for the first frame…");
    this.send(CLIENT.start);
    this.view.focus();
  }

  send(kind, payload = new Uint8Array(0)) {
    if (!this.writer || this.closed) return;
    const bytes = payload instanceof ArrayBuffer ? new Uint8Array(payload) : payload;
    const message = new Uint8Array(5 + bytes.length);
    new DataView(message.buffer).setUint32(0, bytes.length + 1, true);
    message[4] = kind;
    message.set(bytes, 5);
    this.writer.write(message).catch(() => {});
  }

  sendInput(buffer) { this.send(CLIENT.input, buffer); }

  ping() {
    const payload = new Uint8Array(8);
    new DataView(payload.buffer).setFloat64(0, performance.now(), true);
    this.send(CLIENT.ping, payload);
  }

  async readControl(reader) {
    let pending = new Uint8Array(0);
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        const joined = new Uint8Array(pending.length + value.length);
        joined.set(pending); joined.set(value, pending.length);
        pending = joined;
        while (pending.length >= 4) {
          const length = new DataView(pending.buffer, pending.byteOffset).getUint32(0, true);
          if (pending.length < 4 + length) break;
          this.onControl(pending[4], pending.subarray(5, 4 + length));
          pending = pending.slice(4 + length);
        }
      }
    } catch { /* The connection closed. */ }
  }

  onControl(kind, payload) {
    const text = () => new TextDecoder().decode(payload);
    if (kind === SERVER.ready) this.onReady(JSON.parse(text()));
    else if (kind === SERVER.error) this.fail(text());
    else if (kind === SERVER.ended) this.close(text());
    else if (kind === SERVER.pong) {
      const sent = new DataView(payload.buffer, payload.byteOffset).getFloat64(0, true);
      this.stats.rtt = performance.now() - sent;
    } else if (kind === SERVER.feedback) this.onFeedback(payload);
    else if (kind === SERVER.microphone) {
      if (payload[0] === 1) this.startMicrophone(new TextDecoder().decode(payload.subarray(1)));
      else this.stopMicrophone();
    }
  }

  async readDatagrams(reader) {
    try {
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        // For tests: drop a share of the video datagrams, as a bad network would.
        if (value[0] === DATAGRAM.video && this.options.testLoss && Math.random() < this.options.testLoss) continue;
        if (value[0] === DATAGRAM.video) this.onVideoChunk(value);
        else if (value[0] === DATAGRAM.audio) this.onAudio(value);
      }
    } catch { /* The connection closed. */ }
  }

  // -- Video --

  onVideoChunk(d) {
    if (!this.params) return;
    const h = parseVideoDatagram(d);
    const number = h.number;
    this.stats.bytes += d.byteLength;

    // The server reset the stream (another client attached before): frame numbers restart at 1.
    if (this.next !== null && number + 64 < this.next && (h.flags & 1)) {
      this.frames.clear();
      this.next = null;
      this.recovering = null;
    }
    if (this.next !== null && number < this.next) return;

    let frame = this.frames.get(number);
    if (!frame) {
      frame = { number, shards: new FrameShards(h), key: (h.flags & 1) !== 0, recovery: (h.flags & 2) !== 0, timestamp: h.timestamp, first: performance.now() };
      this.frames.set(number, frame);
    }
    if (frame.complete) return;
    frame.last = performance.now();
    if (frame.shards.add(h)) {
      frame.complete = true;
      this.stats.receiveMs.push(frame.last - frame.first);
      this.pump();
    }
  }

  /// Decode the complete frames in order.
  pump() {
    for (;;) {
      if (this.waitingKey) {
        // Start again at the newest complete key frame.
        let key = null;
        for (const f of this.frames.values()) if (f.complete && f.key && (!key || f.number > key.number)) key = f;
        if (!key) return;
        for (const n of [...this.frames.keys()]) if (n < key.number) this.frames.delete(n);
        this.next = key.number;
        this.waitingKey = false;
        this.keyRetryMs = KEY_FRAME_RETRY_MS;
        this.recovering = null;
      }
      if (this.recovering) {
        // The frames after the lost one refer to it: go on at the first recovery or key frame.
        // A recovery frame refers only to frames before the loss, which were decoded.
        let start = null;
        for (const f of this.frames.values()) {
          if (f.complete && f.number > this.recovering.lost && (f.key || f.recovery) && (!start || f.number < start.number)) start = f;
        }
        if (!start) return;
        for (const n of [...this.frames.keys()]) if (n < start.number) this.frames.delete(n);
        this.next = start.number;
        this.recovering = null;
        if (start.recovery && !start.key) {
          this.stats.recoveries++;
          this.lastRecovery = performance.now();
        }
      }
      const frame = this.frames.get(this.next);
      if (!frame || !frame.complete) return;
      this.frames.delete(this.next);
      this.next++;
      this.decode(frame);
    }
  }

  /// Declare lost the frames that block decoding for too long.
  checkLoss() {
    const now = performance.now();
    if (this.waitingKey) {
      // Prune stale frames while waiting for a key frame so `this.frames` cannot grow without
      // bound, and log incomplete key frames to diagnose datagram drops.
      let newest = null;
      for (const f of this.frames.values()) if (!newest || f.number > newest.number) newest = f;
      if (newest) {
        const staleMs = Math.max(LOSS_TIMEOUT_MS * 4, 200);
        for (const [n, f] of [...this.frames]) {
          if (now - f.first <= staleMs) continue;
          if (f.key && !f.complete && !f.logged) {
            f.logged = true;
            this.logIncompleteFrame(f);
          }
          if (n < newest.number) this.frames.delete(n);
        }
      }
      if (now - this.lastKeyRequest > this.keyRetryMs) this.requestKeyFrame(true);
      return;
    }
    if (this.recovering) {
      // The recovery frame did not come (or was lost too): ask for a key frame.
      if (now - this.recovering.since > RECOVERY_TIMEOUT_MS + (this.stats.rtt ?? 0)) {
        this.recovering = null;
        this.waitingKey = true;
        this.requestKeyFrame();
      }
      return;
    }
    if (this.next === null) return;
    const blocking = this.frames.get(this.next);
    let newer = null;
    for (const f of this.frames.values()) if (f.number > this.next && (!newer || f.first < newer.first)) newer = f;
    if (!newer) return;
    // A newer frame arrived, and the next one is still not complete.
    if (now - newer.first > LOSS_TIMEOUT_MS && !(blocking && blocking.complete)) {
      if (blocking && !blocking.complete && !blocking.logged) {
        blocking.logged = true;
        this.logIncompleteFrame(blocking);
      }
      this.stats.lost++;
      if (this.invalidation && this.decoder && this.decoder.state === "configured") {
        let last = this.next;
        for (const n of this.frames.keys()) last = Math.max(last, n);
        this.recovering = { lost: this.next, since: now };
        const payload = new DataView(new ArrayBuffer(8));
        payload.setUint32(0, this.next, true);
        payload.setUint32(4, last, true);
        this.send(CLIENT.invalidate, payload.buffer);
      } else {
        this.waitingKey = true;
        this.requestKeyFrame();
      }
      this.pump();
    }
  }

  logIncompleteFrame(frame) {
    const now = performance.now();
    if (now - this.lastLossLog < LOSS_LOG_INTERVAL_MS) return;
    this.lastLossLog = now;
    const summary = frame.shards.summary();
    const kind = frame.key ? "key frame" : frame.recovery ? "recovery frame" : "frame";
    const report = dropped => {
      const extra = dropped !== null ? `, browser droppedIncoming=${dropped}` : "";
      console.warn(`Incomplete ${kind} #${frame.number}: ${summary}${extra}`);
    };
    if (typeof this.transport?.getStats === "function") {
      this.transport.getStats().then(
        s => {
          const dropped = s?.datagrams?.droppedIncoming ?? null;
          this.droppedIncoming = dropped;
          report(dropped);
        },
        () => report(this.droppedIncoming),
      );
    } else {
      report(this.droppedIncoming);
    }
  }

  requestKeyFrame(retry = false) {
    this.lastKeyRequest = performance.now();
    this.keyRetryMs = retry ? Math.min(this.keyRetryMs * 2, KEY_FRAME_RETRY_MAX_MS) : KEY_FRAME_RETRY_MS;
    this.stats.keyRequests++;
    this.send(CLIENT.keyFrame);
  }

  decode(frame) {
    let data;
    try {
      data = frame.shards.assemble();
    } catch (e) {
      console.warn("A frame could not be put together:", e);
      this.waitingKey = true;
      this.requestKeyFrame();
      return;
    }
    this.stats.recovered += frame.shards.recovered;

    if (this.params.codec === "pyrowave") return this.drawPyroWave(data);

    if (!this.decoder || this.decoder.state === "closed") {
      if (!frame.key) { this.waitingKey = true; return; }
      this.createDecoder(codecString(this.params.codec, data, this.params.hdr));
    }
    this.decodeStart.set(frame.timestamp, performance.now());
    try {
      this.decoder.decode(new EncodedVideoChunk({ type: frame.key ? "key" : "delta", timestamp: frame.timestamp, data }));
    } catch (e) {
      console.warn("Decoding failed:", e);
      this.resetDecoder();
    }
  }

  createDecoder(codec) {
    const decoder = new VideoDecoder({
      output: videoFrame => this.render(videoFrame),
      error: e => {
        console.warn("The video decoder failed:", e);
        if (this.preferHardware && !this.totals.frames) {
          console.warn("Hardware video decoding failed; falling back to browser default.");
          this.preferHardware = false;
        } else if (this.invalidation && performance.now() - this.lastRecovery < RECOVERY_ERROR_MS) {
          console.warn("The decoder cannot use recovery frames: lost frames need a key frame from now on.");
          this.invalidation = false;
        }
        this.resetDecoder();
      },
    });
    const acceleration = this.preferHardware ? "prefer-hardware" : "no-preference";
    try {
      decoder.configure({ codec, optimizeForLatency: true, hardwareAcceleration: acceleration });
    } catch (e) {
      if (!this.preferHardware) throw e;
      console.warn("Hardware video decoder config failed; falling back to browser default:", e);
      this.preferHardware = false;
      decoder.configure({ codec, optimizeForLatency: true, hardwareAcceleration: "no-preference" });
    }
    this.decoder = decoder;
    this.codec = codec;
  }

  resetDecoder() {
    try { this.decoder?.close(); } catch { /* Closed already. */ }
    this.decoder = null;
    this.recovering = null;
    this.waitingKey = true;
    this.requestKeyFrame();
  }

  /// Decode and draw a PyroWave frame.
  drawPyroWave(data) {
    if (this.closed) return;
    try {
      this.renderer.draw(data, this.params.hdr, (ms, header) => {
        // Null: a newer frame replaced this one while it waited for the GPU.
        if (!header || this.closed) return;
        this.stats.decodeMs.push(ms);
        const c = header.color;
        this.color = `${c.bt2020Primaries ? "bt2020" : "bt709"} ${c.pq ? "pq" : "srgb"}${c.limitedRange ? "" : " full"} ${header.yuv444 ? "4:4:4" : "4:2:0"}`;
        this.stats.frames++;
        if (++this.totals.frames === 1) this.setStatus("");
      });
    } catch (e) {
      console.warn("A PyroWave frame could not be decoded:", e);
    }
  }

  render(videoFrame) {
    const started = this.decodeStart.get(videoFrame.timestamp);
    if (started !== undefined) {
      this.decodeStart.delete(videoFrame.timestamp);
      this.stats.decodeMs.push(performance.now() - started);
    }
    if (this.decodeStart.size > 64) this.decodeStart.clear();
    if (!this.closed) {
      const c = videoFrame.colorSpace;
      this.color = c ? `${c.primaries ?? "?"} ${c.transfer ?? "?"}${c.fullRange ? " full" : ""}` : null;
      this.renderer.draw(videoFrame);
      this.stats.frames++;
      if (++this.totals.frames === 1) this.setStatus("");
    } else {
      videoFrame.close();
    }
  }

  // -- Audio --

  async setupAudio(params) {
    if (!this.audioContext) throw new Error("this browser cannot play audio here");
    if (typeof AudioDecoder === "undefined") throw new Error("this browser has no WebCodecs audio decoder");
    await this.audioContext.audioWorklet.addModule("/stream-audio.js");
    const destination = this.audioContext.destination;
    // WebAudio down-mixes 5.1 (and stereo) to fewer channels, but drops what it cannot place of
    // 7.1 (tested in Chromium and Firefox). So 7.1 on a smaller device is folded into 5.1 here:
    // the side channels go into the rear channels.
    const fold71 = params.audio_channels === 8 && (destination.maxChannelCount || 2) < 8;
    const channels = fold71 ? 6 : params.audio_channels;
    this.audioNode = new AudioWorkletNode(this.audioContext, "stream-audio", {
      numberOfInputs: 0,
      outputChannelCount: [channels],
      processorOptions: { channels, target: AUDIO_TARGET_S },
    });
    // More channels than the device has: the WebAudio down-mix ("speakers") folds them in.
    destination.channelCount = Math.min(channels, destination.maxChannelCount || 2);
    destination.channelInterpretation = "speakers";
    this.audioNode.connect(destination);
    this.audioDecoder = new AudioDecoder({
      output: data => {
        const planes = [];
        for (let c = 0; c < data.numberOfChannels; c++) {
          const plane = new Float32Array(data.numberOfFrames);
          data.copyTo(plane, { planeIndex: c, format: "f32-planar" });
          planes.push(plane);
        }
        data.close();
        if (fold71 && planes.length === 8) {
          const [rl, rr, sl, sr] = [planes[4], planes[5], planes[6], planes[7]];
          for (let i = 0; i < rl.length; i++) { rl[i] += Math.SQRT1_2 * sl[i]; rr[i] += Math.SQRT1_2 * sr[i]; }
          planes.length = 6;
        }
        this.audioNode.port.postMessage(planes, planes.map(p => p.buffer));
      },
      error: e => this.hint(`The audio decoder failed: ${e.message}`),
    });
    const config = { codec: "opus", sampleRate: params.audio_sample_rate, numberOfChannels: params.audio_channels };
    if (params.audio_channels > 2) config.description = opusHead(params);
    if (!(await AudioDecoder.isConfigSupported(config)).supported) {
      throw new Error(`this browser cannot decode ${params.audio_channels}-channel audio`);
    }
    this.audioDecoder.configure(config);
    if (this.audioContext.state === "suspended") {
      // Some browsers (Safari) start audio only in a gesture: resume on the next one.
      const resume = () => this.audioContext.resume();
      this.audioContext.resume().catch(() => {});
      this.on(this.root, "pointerdown", resume);
      this.on(document, "keydown", resume);
    }
  }

  onAudio(d) {
    if (!this.audioDecoder || this.audioDecoder.state !== "configured") return;
    const view = new DataView(d.buffer, d.byteOffset, d.byteLength);
    const timestamp = Number(view.getBigUint64(5, true));
    this.totals.audioPackets++;
    try {
      this.audioDecoder.decode(new EncodedAudioChunk({ type: "key", timestamp, data: d.subarray(13) }));
    } catch { /* A bad packet: skip it. */ }
  }

  // -- Microphone --

  /// An application in the session records: open the microphone. The browser asks for
  /// permission the first time.
  async startMicrophone(application) {
    if (this.closed || (this.mic && !this.mic.stopped)) return;
    if (typeof AudioEncoder === "undefined" || !navigator.mediaDevices?.getUserMedia) {
      this.hint(`${application} wants to use the microphone, but this browser cannot send it.`);
      return;
    }
    const mic = this.mic = { stopped: false, sequence: 0, timestamp: 0 };
    try {
      mic.stream = await navigator.mediaDevices.getUserMedia({
        audio: { channelCount: 1, echoCancellation: true, noiseSuppression: true, autoGainControl: true },
      });
      if (mic.stopped || this.closed) return this.releaseMicrophone(mic);

      // The stream's AudioContext runs at 48 kHz. A browser that cannot connect a microphone at
      // another rate to it (Firefox) gets an AudioContext of its own.
      let context = this.audioContext, source;
      try {
        source = context.createMediaStreamSource(mic.stream);
      } catch {
        context = mic.context = new AudioContext({ latencyHint: "interactive" });
        source = context.createMediaStreamSource(mic.stream);
      }
      if (context.state === "suspended") context.resume().catch(() => {});
      // Adds the module again only on a new AudioContext; the stream's has it already.
      if (context !== this.audioContext || !this.audioNode) await context.audioWorklet.addModule("/stream-audio.js");

      const config = {
        codec: "opus", sampleRate: context.sampleRate, numberOfChannels: 1, bitrate: MICROPHONE_BITRATE,
        opus: { frameDuration: MICROPHONE_PACKET_S * 1e6, useinbandfec: true, packetlossperc: 10 },
      };
      if (!(await AudioEncoder.isConfigSupported(config)).supported) {
        throw new Error(`this browser cannot encode the microphone (${context.sampleRate} Hz) as Opus`);
      }
      if (mic.stopped || this.closed) return this.releaseMicrophone(mic);
      mic.encoder = new AudioEncoder({
        output: chunk => this.sendMicrophone(mic, chunk),
        error: e => { this.hint(`The microphone encoder failed: ${e.message}`); this.stopMicrophone(); },
      });
      mic.encoder.configure(config);

      mic.source = source;
      mic.node = new AudioWorkletNode(context, "stream-mic", {
        numberOfInputs: 1, numberOfOutputs: 1, channelCount: 1, channelCountMode: "explicit",
        processorOptions: { frames: Math.round(context.sampleRate * MICROPHONE_PACKET_S) },
      });
      mic.node.port.onmessage = e => this.encodeMicrophone(mic, context.sampleRate, e.data);
      // A node runs only when it leads to the speakers: a silent gain node takes its output.
      mic.sink = new GainNode(context, { gain: 0 });
      source.connect(mic.node).connect(mic.sink).connect(context.destination);
    } catch (e) {
      this.releaseMicrophone(mic);
      if (this.mic === mic) this.mic = null;
      this.hint(`${application} wants to use the microphone, but it did not open: ${e.message}`);
    }
  }

  encodeMicrophone(mic, sampleRate, samples) {
    if (mic.stopped || mic.encoder?.state !== "configured") return;
    const data = new AudioData({
      format: "f32", sampleRate, numberOfFrames: samples.length, numberOfChannels: 1, timestamp: mic.timestamp, data: samples,
    });
    mic.timestamp += samples.length * 1e6 / sampleRate;
    try { mic.encoder.encode(data); } catch { /* Closed meanwhile. */ }
    data.close();
  }

  sendMicrophone(mic, chunk) {
    if (mic.stopped || this.closed || !this.transport) return;
    const datagram = new Uint8Array(5 + chunk.byteLength);
    datagram[0] = DATAGRAM.microphone;
    new DataView(datagram.buffer).setUint32(1, mic.sequence, true);
    mic.sequence = (mic.sequence + 1) >>> 0;
    chunk.copyTo(datagram.subarray(5));
    this.datagramWriter ??= this.transport.datagrams.writable.getWriter();
    this.datagramWriter.write(datagram).catch(() => {});
  }

  /// No application records any more: close the microphone, so the browser shows that it is off.
  stopMicrophone() {
    if (!this.mic) return;
    this.releaseMicrophone(this.mic);
    this.mic = null;
  }

  releaseMicrophone(mic) {
    mic.stopped = true;
    for (const track of mic.stream?.getTracks() || []) track.stop();
    try { mic.source?.disconnect(); mic.node?.disconnect(); mic.sink?.disconnect(); } catch { /* Disconnected already. */ }
    if (mic.node) mic.node.port.onmessage = null;
    try { if (mic.encoder?.state !== "closed") mic.encoder?.close(); } catch { /* Closed already. */ }
    mic.context?.close().catch(() => {});
  }

  // -- Input --

  on(target, type, handler, options) {
    target.addEventListener(type, handler, options);
    this.listeners.push([target, type, handler, options]);
  }

  /// Keep the screen on: gamepad input does not count as activity, so a phone or tablet would turn
  /// it off. The browser releases the lock when the page is hidden; visibilitychange asks again.
  async keepAwake() {
    if (this.closed || document.hidden || !navigator.wakeLock || (this.wakeLock && !this.wakeLock.released)) return;
    try {
      this.wakeLock = await navigator.wakeLock.request("screen");
      if (this.closed) this.wakeLock.release().catch(() => {});
    } catch { /* Not allowed here (battery saver, a policy): the screen can turn off. */ }
  }

  bindInput() {
    const element = this.view;
    this.on(document, "keydown", e => this.onKey(e, true), true);
    this.on(document, "keyup", e => this.onKey(e, false), true);
    this.on(window, "blur", () => this.releaseAll());
    this.on(document, "visibilitychange", () => {
      if (document.hidden) this.releaseAll();
      else { this.keepAwake(); this.renderer?.play(); }
    });

    this.on(element, "pointerdown", e => this.onPointer(e, "down"));
    this.on(element, "pointerup", e => this.onPointer(e, "up"));
    this.on(element, "pointercancel", e => this.onPointer(e, "cancel"));
    this.on(element, "pointermove", e => this.onPointer(e, "move"));
    this.on(element, "contextmenu", e => e.preventDefault());
    this.on(element, "wheel", e => this.onWheel(e), { passive: false });
    this.on(document, "pointerlockchange", () => {
      if (document.pointerLockElement !== element) this.releaseButtons();
    });
  }

  onKey(e, down) {
    // Stream shortcuts, as in Moonlight.
    if (down && e.ctrlKey && e.altKey && e.shiftKey) {
      if (e.code === "KeyQ") { e.preventDefault(); this.close("You disconnected."); return; }
      if (e.code === "KeyZ") { e.preventDefault(); document.exitPointerLock?.(); return; }
      if (e.code === "KeyS") { e.preventDefault(); this.statsBox.hidden = !this.statsBox.hidden; return; }
      if (e.code === "KeyX") { e.preventDefault(); this.toggleFullscreen(); return; }
    }
    const vk = VK[e.code];
    if (vk === undefined) return;
    e.preventDefault();
    e.stopPropagation();
    if (down) {
      if (e.repeat && this.held.has(vk)) return;
      this.held.add(vk);
    } else {
      if (!this.held.delete(vk)) return;
    }
    this.sendInput(keyPacket(down, vk, modifiersOf(e)));
  }

  releaseAll() {
    for (const vk of this.held) this.sendInput(keyPacket(false, vk, 0));
    this.held.clear();
    this.releaseButtons();
    this.screenPad?.release();
    this.stopVibration();
  }

  releaseButtons() {
    for (const button of this.buttons) {
      const { buffer, view } = packet(INPUT.buttonUp, 1);
      view.setUint8(4, button);
      this.sendInput(buffer);
    }
    this.buttons.clear();
  }

  /// The pointer position in stream pixels, or null outside the picture.
  streamPosition(e) {
    const rect = this.view.getBoundingClientRect();
    const scale = Math.min(rect.width / this.streamWidth, rect.height / this.streamHeight);
    const width = this.streamWidth * scale, height = this.streamHeight * scale;
    const x = (e.clientX - rect.left - (rect.width - width) / 2) / scale;
    // The picture is centered, or at the bottom of its element in portrait with the on-screen
    // controller (CSS object-position).
    const [, alignY = "50%"] = getComputedStyle(this.view).objectPosition.split(" ");
    const y = (e.clientY - rect.top - (rect.height - height) * (parseFloat(alignY) / 100 || 0)) / scale;
    return { x: Math.max(0, Math.min(this.streamWidth - 1, x)), y: Math.max(0, Math.min(this.streamHeight - 1, y)) };
  }

  onPointer(e, phase) {
    if (!this.params) return;
    if (e.pointerType === "touch" && this.touchMode === "trackpad") return this.onTrackpad(e, phase);
    if (e.pointerType === "touch" || e.pointerType === "pen") return this.onTouch(e, phase);
    const locked = document.pointerLockElement === this.view;

    if (phase === "move") {
      if (locked) {
        // The browser gives the motion in CSS pixels: scale it to stream pixels, as for the
        // absolute position, so that the mouse moves as fast as without capture. The fractions
        // carry over, so that slow motion is not lost.
        const scale = this.streamScale();
        if (!Number.isFinite(scale)) return;
        const rest = this.motionRest ??= { x: 0, y: 0 };
        rest.x += e.movementX * scale;
        rest.y += e.movementY * scale;
        const dx = Math.trunc(rest.x), dy = Math.trunc(rest.y);
        rest.x -= dx;
        rest.y -= dy;
        if (!dx && !dy) return;
        const { buffer, view } = packet(INPUT.mouseRelative, 4);
        view.setInt16(4, clamp16(dx), false);
        view.setInt16(6, clamp16(dy), false);
        this.sendInput(buffer);
      } else {
        this.sendAbsolute(e);
      }
      return;
    }

    if (phase === "down" && !locked && e.button === 0 && this.view.requestPointerLock) {
      // The first click captures the mouse; games need relative motion. Raw motion (the default)
      // has no acceleration of this device, for exact aim in games.
      this.sendAbsolute(e);
      const lock = this.options.rawMouse === false
        ? this.view.requestPointerLock()
        : this.view.requestPointerLock({ unadjustedMovement: true })?.catch?.(() => this.view.requestPointerLock());
      lock?.catch?.(() => {});
    }
    const button = [1, 2, 3, 4, 5][e.button];
    if (button === undefined || phase === "cancel") return;
    if (phase === "down") this.buttons.add(button); else if (!this.buttons.delete(button)) return;
    const { buffer, view } = packet(phase === "down" ? INPUT.buttonDown : INPUT.buttonUp, 1);
    view.setUint8(4, button);
    this.sendInput(buffer);
    e.preventDefault();
  }

  sendAbsolute(e) {
    const { x, y } = this.streamPosition(e);
    const { buffer, view } = packet(INPUT.mouseAbsolute, 10);
    view.setInt16(4, Math.round(x), false);
    view.setInt16(6, Math.round(y), false);
    view.setInt16(10, this.streamWidth, false);
    view.setInt16(12, this.streamHeight, false);
    this.sendInput(buffer);
  }

  onWheel(e) {
    e.preventDefault();
    const unit = e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 800 : 1.2;
    if (e.deltaY) {
      const { buffer, view } = packet(INPUT.scroll, 2);
      view.setInt16(4, clamp16(-e.deltaY * unit), false);
      this.sendInput(buffer);
    }
    if (e.deltaX) {
      const { buffer, view } = packet(INPUT.hscroll, 2);
      view.setInt16(4, clamp16(e.deltaX * unit), false);
      this.sendInput(buffer);
    }
  }

  // -- Trackpad mode --

  mouseButton(down, button) {
    if (down) this.buttons.add(button); else if (!this.buttons.delete(button)) return;
    const { buffer, view } = packet(down ? INPUT.buttonDown : INPUT.buttonUp, 1);
    view.setUint8(4, button);
    this.sendInput(buffer);
  }

  click(button) {
    this.mouseButton(true, button);
    this.mouseButton(false, button);
  }

  /// Stream pixels per CSS pixel of the picture on screen: a swipe across the picture moves the
  /// mouse across the stream.
  streamScale() {
    const rect = this.view.getBoundingClientRect();
    return 1 / Math.min(rect.width / this.streamWidth, rect.height / this.streamHeight);
  }

  onTrackpad(e, phase) {
    e.preventDefault();
    const now = performance.now();
    if (phase === "down") {
      this.view.setPointerCapture?.(e.pointerId);
      this.touches.set(e.pointerId, { x: e.clientX, y: e.clientY });
      if (!this.gesture) {
        // A touch soon after a tap, near it, drags (the left button stays down).
        const tap = this.lastTap;
        const drag = tap && now - tap.at < DRAG_GAP_MS && Math.hypot(e.clientX - tap.x, e.clientY - tap.y) < 4 * TAP_SLOP_PX;
        this.gesture = { start: now, x: e.clientX, y: e.clientY, fingers: 1, moved: false, drag };
        this.lastTap = null;
        if (drag) this.mouseButton(true, 1);
      } else {
        this.gesture.fingers = Math.max(this.gesture.fingers, this.touches.size);
      }
      return;
    }

    const touch = this.touches.get(e.pointerId);
    if (!touch || !this.gesture) return;
    if (phase === "move") {
      const dx = e.clientX - touch.x, dy = e.clientY - touch.y;
      touch.x = e.clientX;
      touch.y = e.clientY;
      if (Math.hypot(e.clientX - this.gesture.x, e.clientY - this.gesture.y) > TAP_SLOP_PX) this.gesture.moved = true;
      if (this.touches.size === 1) {
        const scale = this.streamScale();
        this.rest.x += dx * scale;
        this.rest.y += dy * scale;
        const mx = Math.trunc(this.rest.x), my = Math.trunc(this.rest.y);
        if (mx || my) {
          this.rest.x -= mx;
          this.rest.y -= my;
          const { buffer, view } = packet(INPUT.mouseRelative, 4);
          view.setInt16(4, clamp16(mx), false);
          view.setInt16(6, clamp16(my), false);
          this.sendInput(buffer);
        }
      } else if (this.touches.size === 2) {
        // Two fingers scroll, as on a touchpad: the content follows the fingers.
        this.rest.scroll += (dy / 2) * SCROLL_SCALE;
        const amount = Math.trunc(this.rest.scroll);
        if (amount) {
          this.rest.scroll -= amount;
          const { buffer, view } = packet(INPUT.scroll, 2);
          view.setInt16(4, clamp16(amount), false);
          this.sendInput(buffer);
        }
      }
      return;
    }

    // Up or cancel.
    this.touches.delete(e.pointerId);
    if (this.touches.size) return;
    this.endGesture(phase === "up");
  }

  /// The last finger lifted: a short touch that did not move is a click.
  endGesture(clicks) {
    const gesture = this.gesture;
    this.gesture = null;
    this.touches.clear();
    this.rest = { x: 0, y: 0, scroll: 0 };
    if (!gesture) return;
    if (gesture.drag) { this.mouseButton(false, 1); return; }
    if (!clicks || gesture.moved || performance.now() - gesture.start > TAP_MS) return;
    if (gesture.fingers === 1) {
      this.click(1);
      this.lastTap = { at: performance.now(), x: gesture.x, y: gesture.y };
    } else if (gesture.fingers === 2) {
      this.click(3);
    }
  }

  onTouch(e, phase) {
    e.preventDefault();
    const kind = { down: 0x01, up: 0x02, move: 0x03, cancel: 0x04 }[phase];
    const { x, y } = this.streamPosition(e);
    const { buffer, view } = packet(INPUT.touch, 28);
    view.setUint8(4, kind);
    view.setUint32(8, e.pointerId >>> 0, true);
    view.setFloat32(12, x / this.streamWidth, true);
    view.setFloat32(16, y / this.streamHeight, true);
    view.setFloat32(20, e.pressure || 0.5, true);
    this.sendInput(buffer);
  }

  // -- Gamepads --

  pollGamepads() {
    if (this.closed) return;
    const pads = navigator.getGamepads ? [...navigator.getGamepads()] : [];
    const seen = new Set();
    for (const pad of pads) {
      if (!pad || !pad.connected) continue;
      seen.add(pad.index);
      let entry = this.pads.get(pad.index);
      if (!entry) {
        const slot = this.freeSlot();
        if (slot === null) continue;
        entry = { slot, state: "" };
        this.pads.set(pad.index, entry);
        this.sendArrival(pad, slot);
      }
      this.sendPadState(pad, entry);
    }
    for (const [index, entry] of this.pads) {
      if (index !== "screen" && !seen.has(index)) {
        this.pads.delete(index);
        this.sendPadUpdate(entry.slot, 0, 0, 0, [0, 0, 0, 0]);
      }
    }
    requestAnimationFrame(() => this.pollGamepads());
  }

  activeMask() {
    let mask = 0;
    for (const entry of this.pads.values()) mask |= 1 << entry.slot;
    return mask;
  }

  sendArrival(pad, slot) {
    const id = pad.id.toLowerCase();
    const kind = /054c|playstation|dualsense|dualshock/.test(id) ? 2 : /057e|nintendo|pro controller/.test(id) ? 3 : 1;
    const { buffer, view } = packet(INPUT.gamepadArrival, 8);
    view.setUint8(4, slot);
    view.setUint8(5, kind);
    view.setUint16(6, 0x01 | (pad.vibrationActuator ? 0x02 : 0), true); // analog triggers, rumble
    view.setUint32(8, 0x0017ffff, true);
    this.sendInput(buffer);
  }

  sendPadState(pad, entry) {
    if (pad.mapping !== "standard") return;
    let flags = 0;
    pad.buttons.forEach((b, i) => { if (b.pressed && PAD_BUTTONS[i]) flags |= PAD_BUTTONS[i]; });
    const lt = Math.round((pad.buttons[6]?.value || 0) * 255), rt = Math.round((pad.buttons[7]?.value || 0) * 255);
    const axes = [pad.axes[0] || 0, -(pad.axes[1] || 0), pad.axes[2] || 0, -(pad.axes[3] || 0)].map(v => clamp16(v * 32767));
    const state = `${flags},${lt},${rt},${axes}`;
    if (state === entry.state) return;
    entry.state = state;
    this.sendPadUpdate(entry.slot, flags, lt, rt, axes);
  }

  sendPadUpdate(slot, flags, lt, rt, axes) {
    const { buffer, view } = packet(INPUT.gamepadUpdate, 26);
    view.setUint16(4, 0x001a, true);
    view.setUint16(6, slot, true);
    view.setUint16(8, this.activeMask(), true);
    view.setUint16(10, 0x0014, true);
    view.setUint16(12, flags & 0xffff, true);
    view.setUint8(14, lt);
    view.setUint8(15, rt);
    axes.forEach((v, i) => view.setInt16(16 + i * 2, v, true));
    view.setUint16(24, 0x009c, true);
    view.setUint16(26, (flags >>> 16) & 0xffff, true);
    view.setUint16(28, 0x0055, true);
    this.sendInput(buffer);
  }

  onFeedback(payload) {
    if (this.control?.onFeedback(payload)) return;
    const view = new DataView(payload.buffer, payload.byteOffset, payload.byteLength);
    if (payload.byteLength < 14 || view.getUint16(0, true) !== RUMBLE_DATA) return;
    const slot = view.getUint16(8, true), low = view.getUint16(10, true), high = view.getUint16(12, true);
    for (const [index, entry] of this.pads) {
      if (entry.slot !== slot) continue;
      if (index === "screen") { this.vibrate(low, high); return; }
      const actuator = navigator.getGamepads()[index]?.vibrationActuator;
      if (!actuator) return;
      if (!low && !high) actuator.reset?.();
      else actuator.playEffect?.("dual-rumble", { duration: 5000, strongMagnitude: low / 65535, weakMagnitude: high / 65535 }).catch(() => {});
    }
  }

  /// Rumble for the on-screen controller. navigator.vibrate has no strength, so a stronger rumble
  /// is on for a larger part of each 50 ms. Android only; iOS has no vibration API.
  vibrate(low, high) {
    if (!navigator.vibrate) return;
    const strength = Math.max(low, high) / 65535;
    const on = Math.round(strength * 50);
    if (on < 5) { this.stopVibration(); return; }
    // The server repeats the rumble while it lasts, as for the physical pads (5 s at most).
    const pattern = on >= 45 ? [5000] : Array.from({ length: 100 }, (_, i) => (i % 2 ? 50 - on : on));
    navigator.vibrate(pattern);
    this.vibrating = true;
  }

  stopVibration() {
    if (!this.vibrating) return;
    this.vibrating = false;
    navigator.vibrate?.(0);
  }

  // -- Statistics and end --

  renderStats() {
    if (this.statsBox.hidden) { this.resetStats(); return; }
    if (typeof this.transport?.getStats === "function") {
      this.transport.getStats().then(
        s => { this.droppedIncoming = s?.datagrams?.droppedIncoming ?? null; },
        () => {},
      );
    }
    const seconds = (performance.now() - this.stats.since) / 1000;
    const average = values => values.length ? values.reduce((a, b) => a + b, 0) / values.length : NaN;
    const decode = average(this.stats.decodeMs);
    const receive = average(this.stats.receiveMs);
    const receiveMax = this.stats.receiveMs.length ? Math.max(...this.stats.receiveMs) : NaN;
    const dropped = this.droppedIncoming > 0 ? `, ${this.droppedIncoming} dropped by browser` : "";
    this.statsBox.textContent = [
      `Video     ${this.params.width}×${this.params.height} ${this.codec || this.params.codec}${this.params.hdr ? " 10-bit" : ""}, ${this.useVideo ? "video element" : "canvas"}`,
      `Color     ${this.color || "–"}`,
      `Frames    ${(this.stats.frames / seconds).toFixed(1)} fps of ${this.params.fps}`,
      `Bitrate   ${(this.stats.bytes * 8 / seconds / 1e6).toFixed(1)} Mb/s`,
      `Receive   ${Number.isFinite(receive) ? `${receive.toFixed(1)} ms (max ${receiveMax.toFixed(1)} ms)` : "–"}`,
      `Decode    ${Number.isFinite(decode) ? decode.toFixed(1) + " ms" : "–"}`,
      `Round trip ${this.stats.rtt !== null ? this.stats.rtt.toFixed(1) + " ms" : "–"}`,
      `Lost      ${this.stats.lost} frames, ${this.stats.recoveries} recovered without a key frame, ${this.stats.keyRequests} key frame requests`,
      `FEC       ${this.stats.recovered} lost packets rebuilt${dropped}`,
    ].join("\n");
    this.resetStats();
  }

  resetStats() {
    Object.assign(this.stats, { frames: 0, bytes: 0, decodeMs: [], receiveMs: [], since: performance.now() });
  }

  fail(message) {
    this.close(message, true);
  }

  close(message, failed = false) {
    if (this.closed) return;
    this.closed = true;
    try { this.releaseAll(); } catch { /* The connection is gone. */ }
    this.stopVibration();
    this.control?.close();
    for (const [target, type, handler, options] of this.listeners) target.removeEventListener(type, handler, options);
    for (const timer of this.timers || []) clearInterval(timer);
    this.writer?.close().catch(() => {});
    try { this.transport?.close(); } catch { /* Closed already. */ }
    try { this.decoder?.close(); } catch { /* Closed already. */ }
    try { this.renderer?.close(); } catch { /* Closed already. */ }
    try { this.audioDecoder?.close(); } catch { /* Closed already. */ }
    this.stopMicrophone();
    this.audioContext?.close().catch(() => {});
    if (document.pointerLockElement) document.exitPointerLock();
    navigator.keyboard?.unlock?.();
    this.wakeLock?.release().catch(() => {});
    if (document.fullscreenElement) document.exitFullscreen().catch(() => {});
    try { screen.orientation?.unlock?.(); } catch { /* Not locked. */ }
    this.root?.remove();
    document.documentElement.classList.remove("streaming");
    this.options.onClose?.(message, failed);
  }
}

let current = null;
let speakers = null;

/// How many audio channels the output device takes (2 when it is not known).
function speakerChannels() {
  if (speakers === null) {
    try {
      const context = new AudioContext();
      speakers = context.destination.maxChannelCount || 2;
      context.close();
    } catch {
      speakers = 2;
    }
  }
  return speakers;
}

/// Why this browser cannot show an HDR stream (of `codec`, if given) in HDR, or null when it can.
async function hdrProblem(codec) {
  if (!window.matchMedia?.("(dynamic-range: high)").matches) return "this display is not in HDR mode";
  // PyroWave draws HDR on a WebGPU canvas in extended range.
  if (codec === "pyrowave") return (await canDecodePyroWave()) ? null : "this browser has no WebGPU";
  if (!canPlayFrames()) return "this browser shows HDR video only as SDR (Chrome and Edge show it in HDR)";
  if (!(await videoDecoderCodecs(true)).length) return "this browser cannot decode 10-bit video";
  return null;
}

window.MoonshineStream = {
  missingFeatures,
  hdrProblem,
  decodableCodecs,
  CODEC_NAMES,
  speakerChannels,
  /// Open a stream. Options: applicationId, title, width, height, fps, bitrateKbps, audioChannels,
  /// hdr, codec ("hevc", "h264", "av1" or "pyrowave"; omit it to let Moonshine select, which never
  /// selects PyroWave), yuv444 (full chroma, for PyroWave), rawMouse (false: the
  /// captured mouse keeps this device's acceleration), fullscreen (try full
  /// screen at once: call `open` in a user gesture), stats (show the statistics at once),
  /// controller (show the on-screen controller at once), onClose(message, failed).
  open(options) {
    current?.close("Another stream started.");
    current = new Player(options);
    current.open().catch(e => current.fail(String(e.message || e)));
    return current;
  },
};

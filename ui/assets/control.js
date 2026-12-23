// The stream's extension control messages in the browser: the host's
// cursor shape as the page's own cursor, and clipboard sync.
//
// They travel as Nightjar's messages on a native control stream: the page sends type 7 (control)
// with the message type (u16) and its payload; the server's come as feedback packets (type u16,
// length u16, payload).

const CURSOR_REQUEST = 0x5540;
const CURSOR_SHAPE = 0x5541;
const CLIPBOARD = 0x5508;

// The largest cursor image the page asks for. Browsers take CSS cursors up to 128 pixels.
const CURSOR_MAX_EDGE = 96;
const SHAPE = { hide: 0, default: 1, show: 2, image: 3 };
const CLIPBOARD_TEXT = 1;
// A clipboard frame: version, kind, token u32, length u32, payload.
const CLIPBOARD_HEADER = 10;

export class ExtensionControl {
  // `player` gives `send(kind, payload)`, `view` (the element under the pointer) and `on(...)`.
  constructor(player, controlType) {
    this.player = player;
    this.controlType = controlType;
    this.cursors = new Map(); // Cursor id -> CSS cursor value.
    this.cursorOn = false;
    this.sentTokens = new Set();
    this.lastText = null;

    // The host's cursor shape, while the pointer is free: a locked pointer has no cursor of its
    // own, so then the host draws the cursor in the video. Touch has no cursor at all.
    if (!(navigator.maxTouchPoints > 0 && window.matchMedia?.("(pointer: coarse)").matches)) {
      player.on(document, "pointerlockchange", () => this.updateCursor());
      this.updateCursor();
    }

    // Clipboard: say hello, then send the browser's text whenever the page gets the focus, and
    // take the host's copies.
    this.sendClipboard(new Uint8Array(0));
    player.on(window, "focus", () => this.readClipboard());
    if (document.hasFocus()) this.readClipboard();
  }

  sendMessage(type, body) {
    const payload = new Uint8Array(2 + body.length);
    new DataView(payload.buffer).setUint16(0, type, true);
    payload.set(body, 2);
    this.player.send(this.controlType, payload);
  }

  // Handles a feedback packet; returns whether it was one of these messages.
  onFeedback(packet) {
    if (packet.byteLength < 4) return false;
    const view = new DataView(packet.buffer, packet.byteOffset, packet.byteLength);
    const type = view.getUint16(0, true);
    const body = packet.subarray(4, 4 + view.getUint16(2, true));
    if (type === CURSOR_SHAPE) this.onCursorShape(body);
    else if (type === CLIPBOARD) this.onClipboard(body);
    else return false;
    return true;
  }

  // -- Cursor --

  updateCursor() {
    const wanted = document.pointerLockElement !== this.player.view;
    if (wanted === this.cursorOn) return;
    this.cursorOn = wanted;
    // Version 1: enabled u8, max edge u16. Each request starts over, so the cache does too.
    this.cursors.clear();
    const body = new Uint8Array(4);
    const view = new DataView(body.buffer);
    body[0] = 1;
    body[1] = wanted ? 1 : 0;
    view.setUint16(2, CURSOR_MAX_EDGE, true);
    this.sendMessage(CURSOR_REQUEST, body);
    if (!wanted) this.player.view.style.cursor = "";
  }

  onCursorShape(body) {
    if (!this.cursorOn || body.length < 8) return;
    const view = new DataView(body.buffer, body.byteOffset, body.byteLength);
    const kind = body[1], id = view.getUint32(4, true);
    let cursor;
    if (kind === SHAPE.hide) cursor = "none";
    else if (kind === SHAPE.default) cursor = "default";
    else if (kind === SHAPE.show) cursor = this.cursors.get(id) ?? "default";
    else if (kind === SHAPE.image && body[0] === 1 && body.length >= 20) {
      const width = view.getUint16(8, true), height = view.getUint16(10, true);
      const x = view.getUint16(12, true), y = view.getUint16(14, true);
      if (body[16] !== 1 || body.length < 20 + width * height * 4) return;
      const canvas = document.createElement("canvas");
      canvas.width = width;
      canvas.height = height;
      const pixels = new ImageData(new Uint8ClampedArray(body.slice(20, 20 + width * height * 4).buffer), width, height);
      canvas.getContext("2d").putImageData(pixels, 0, 0);
      cursor = `url(${canvas.toDataURL()}) ${x} ${y}, default`;
      this.cursors.set(id, cursor);
    } else return;
    this.player.view.style.cursor = cursor;
  }

  // -- Clipboard --

  sendClipboard(text) {
    let token;
    do token = crypto.getRandomValues(new Uint32Array(1))[0]; while (this.sentTokens.has(token));
    this.sentTokens.add(token);
    if (this.sentTokens.size > 32) this.sentTokens.delete(this.sentTokens.values().next().value);
    const frame = new Uint8Array(CLIPBOARD_HEADER + text.length);
    const view = new DataView(frame.buffer);
    frame[0] = 1;
    frame[1] = CLIPBOARD_TEXT;
    view.setUint32(2, token, true);
    view.setUint32(6, text.length, true);
    frame.set(text, CLIPBOARD_HEADER);
    this.sendMessage(CLIPBOARD, frame);
  }

  async readClipboard() {
    let text;
    try {
      text = await navigator.clipboard.readText();
    } catch {
      return; // The user did not allow it, or the page has no focus.
    }
    if (!text || text === this.lastText) return;
    this.lastText = text;
    const bytes = new TextEncoder().encode(text);
    if (bytes.length + CLIPBOARD_HEADER <= 65500) this.sendClipboard(bytes);
  }

  onClipboard(body) {
    if (body.length < CLIPBOARD_HEADER || body[0] !== 1 || body[1] !== CLIPBOARD_TEXT) return;
    const view = new DataView(body.buffer, body.byteOffset, body.byteLength);
    if (this.sentTokens.has(view.getUint32(2, true))) return;
    const text = new TextDecoder().decode(body.subarray(CLIPBOARD_HEADER, CLIPBOARD_HEADER + view.getUint32(6, true)));
    this.lastText = text;
    navigator.clipboard?.writeText(text).catch(() => { /* Only while the page has the focus. */ });
  }

  close() {
    if (this.cursorOn) this.player.view.style.cursor = "";
  }
}

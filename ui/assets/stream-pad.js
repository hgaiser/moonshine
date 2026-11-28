// The on-screen controller: a full gamepad drawn over the stream (two sticks, D-pad, A B X Y,
// bumpers, triggers, Back, Start and Guide). stream.js sends its state as a Moonlight gamepad, the
// same as a physical pad. Touches (or mouse presses) that miss the controls go to the stream.

// Moonlight button flags (bit 16 and up go in the second field).
const BUTTON = {
  up: 0x0001, down: 0x0002, left: 0x0004, right: 0x0008,
  start: 0x0010, back: 0x0020, ls: 0x0040, rs: 0x0080,
  lb: 0x0100, rb: 0x0200, guide: 0x0400,
  a: 0x1000, b: 0x2000, x: 0x4000, y: 0x8000,
};

// A stick touch this soon after the last one on the same stick also clicks the stick (L3 / R3).
const STICK_CLICK_MS = 300;
// The part of the stick radius where the stick stays at rest.
const DEAD_ZONE = 0.08;
// The D-pad takes a direction when the finger is this far from its center (part of its radius).
const DPAD_DEAD_ZONE = 0.25;

const HTML = `
  <div class="pad-group pad-shoulder pad-left">
    <button type="button" class="pad-btn pad-trigger" data-pad="lt">LT</button>
    <button type="button" class="pad-btn pad-bumper" data-pad="lb">LB</button>
  </div>
  <div class="pad-group pad-shoulder pad-right">
    <button type="button" class="pad-btn pad-bumper" data-pad="rb">RB</button>
    <button type="button" class="pad-btn pad-trigger" data-pad="rt">RT</button>
  </div>
  <div class="pad-stick pad-stick-left" data-pad="stick" data-stick="0"><div class="pad-knob"></div></div>
  <div class="pad-dpad" data-pad="dpad">
    <svg viewBox="0 0 90 90" aria-hidden="true">
      <path class="pad-cross" d="M30 1H60V30H89V60H60V89H30V60H1V30H30Z"/>
      <path class="pad-arrow" data-dir="up" d="M30 1H60V30H30Z"/>
      <path class="pad-arrow" data-dir="right" d="M60 30H89V60H60Z"/>
      <path class="pad-arrow" data-dir="down" d="M30 60H60V89H30Z"/>
      <path class="pad-arrow" data-dir="left" d="M1 30H30V60H1Z"/>
      <path class="pad-outline" d="M30 1H60V30H89V60H60V89H30V60H1V30H30Z"/>
      <circle class="pad-hub" cx="45" cy="45" r="7"/>
      <path class="pad-arrow pad-tri" data-dir="up" d="M45 9L53 20H37Z"/>
      <path class="pad-arrow pad-tri" data-dir="right" d="M81 45L70 53V37Z"/>
      <path class="pad-arrow pad-tri" data-dir="down" d="M45 81L37 70H53Z"/>
      <path class="pad-arrow pad-tri" data-dir="left" d="M9 45L20 37V53Z"/>
    </svg>
  </div>
  <div class="pad-face">
    <button type="button" class="pad-btn pad-round" data-pad="y">Y</button>
    <button type="button" class="pad-btn pad-round" data-pad="x">X</button>
    <button type="button" class="pad-btn pad-round" data-pad="b">B</button>
    <button type="button" class="pad-btn pad-round" data-pad="a">A</button>
  </div>
  <div class="pad-stick pad-stick-right" data-pad="stick" data-stick="1"><div class="pad-knob"></div></div>
  <div class="pad-group pad-center">
    <button type="button" class="pad-btn pad-small" data-pad="back" aria-label="Back">⧉</button>
    <button type="button" class="pad-btn pad-small" data-pad="guide" aria-label="Guide">⌂</button>
    <button type="button" class="pad-btn pad-small" data-pad="start" aria-label="Start">≡</button>
  </div>`;

export class OnScreenPad {
  /// `onChange(flags, lt, rt, axes)` gets each new state; axes are left x, left y, right x,
  /// right y in -32768..32767, up positive.
  constructor(parent, onChange) {
    this.onChange = onChange;
    this.root = document.createElement("div");
    this.root.className = "stream-pad";
    this.root.hidden = true;
    this.root.setAttribute("aria-hidden", "true");
    this.root.innerHTML = HTML;
    parent.appendChild(this.root);
    // pointerId -> { kind: "button" | "stick" | "dpad", element, ... }
    this.pointers = new Map();
    this.sticks = [{ x: 0, y: 0, click: false, lastDown: -Infinity }, { x: 0, y: 0, click: false, lastDown: -Infinity }];
    this.dpad = 0;
    this.state = "";
    const on = (type, handler) => this.root.addEventListener(type, handler);
    on("pointerdown", e => this.onDown(e));
    on("pointermove", e => this.onMove(e));
    on("pointerup", e => this.onUp(e));
    on("pointercancel", e => this.onUp(e));
    on("lostpointercapture", e => this.onUp(e));
    on("contextmenu", e => e.preventDefault());
  }

  get visible() { return !this.root.hidden; }

  show() { this.root.hidden = false; }

  hide() {
    this.release();
    this.root.hidden = true;
  }

  remove() { this.root.remove(); }

  /// Let go of every control (the page lost focus, or the controller hides).
  release() {
    for (const id of [...this.pointers.keys()]) this.end(id);
    this.emit();
  }

  onDown(e) {
    const element = e.target.closest("[data-pad]");
    if (!element) return;
    e.preventDefault();
    e.stopPropagation();
    this.root.setPointerCapture?.(e.pointerId);
    const kind = element.dataset.pad;
    if (kind === "stick") {
      const index = Number(element.dataset.stick);
      const stick = this.sticks[index];
      const now = performance.now();
      stick.click = now - stick.lastDown < STICK_CLICK_MS;
      stick.lastDown = now;
      element.classList.toggle("on", stick.click);
      this.pointers.set(e.pointerId, { kind, element, index });
    } else if (kind === "dpad") {
      this.pointers.set(e.pointerId, { kind, element, dir: 0 });
    } else {
      this.pointers.set(e.pointerId, { kind: "button", element });
    }
    this.track(e);
  }

  onMove(e) {
    if (!this.pointers.has(e.pointerId)) return;
    e.preventDefault();
    this.track(e);
  }

  onUp(e) {
    if (!this.pointers.has(e.pointerId)) return;
    this.end(e.pointerId);
    this.emit();
  }

  end(id) {
    const pointer = this.pointers.get(id);
    this.pointers.delete(id);
    if (!pointer) return;
    if (pointer.kind === "stick") {
      const stick = this.sticks[pointer.index];
      Object.assign(stick, { x: 0, y: 0, click: false });
      pointer.element.classList.remove("on");
      pointer.element.firstElementChild.style.transform = "";
    }
  }

  /// Update the control under one pointer.
  track(e) {
    const pointer = this.pointers.get(e.pointerId);
    if (pointer.kind === "button") {
      // A finger can slide from one button to the next (for example from A to B).
      const under = document.elementFromPoint(e.clientX, e.clientY)?.closest(".pad-btn");
      if (under && this.root.contains(under)) pointer.element = under;
    } else {
      const rect = pointer.element.getBoundingClientRect();
      const radius = rect.width / 2;
      let x = (e.clientX - rect.left - radius) / radius, y = (e.clientY - rect.top - rect.height / 2) / radius;
      const length = Math.hypot(x, y);
      if (pointer.kind === "stick") {
        if (length > 1) { x /= length; y /= length; }
        const stick = this.sticks[pointer.index];
        const live = Math.min(1, length) > DEAD_ZONE;
        stick.x = live ? x : 0;
        stick.y = live ? -y : 0;
        pointer.element.firstElementChild.style.transform = `translate(${x * 50}%, ${y * 50}%)`;
      } else {
        // Eight directions: a direction is on when the finger is within 67.5° of it.
        let dir = 0;
        if (length > DPAD_DEAD_ZONE) {
          const angle = Math.atan2(-y, x) * 180 / Math.PI; // 0 = right, 90 = up
          const near = a => Math.abs(((angle - a + 540) % 360) - 180) < 67.5;
          if (near(90)) dir |= BUTTON.up;
          if (near(-90)) dir |= BUTTON.down;
          if (near(180)) dir |= BUTTON.left;
          if (near(0)) dir |= BUTTON.right;
        }
        pointer.dir = dir;
      }
    }
    this.emit();
  }

  emit() {
    let flags = 0, lt = 0, rt = 0;
    const pressed = new Set();
    for (const pointer of this.pointers.values()) {
      if (pointer.kind === "button") {
        const name = pointer.element.dataset.pad;
        pressed.add(pointer.element);
        if (name === "lt") lt = 255;
        else if (name === "rt") rt = 255;
        else flags |= BUTTON[name];
      } else if (pointer.kind === "dpad") {
        flags |= pointer.dir;
      }
    }
    if (this.sticks[0].click) flags |= BUTTON.ls;
    if (this.sticks[1].click) flags |= BUTTON.rs;
    for (const button of this.root.querySelectorAll(".pad-btn")) button.classList.toggle("on", pressed.has(button));
    for (const arrow of this.root.querySelectorAll(".pad-arrow")) arrow.classList.toggle("on", Boolean(flags & BUTTON[arrow.dataset.dir]));
    const axes = [this.sticks[0].x, this.sticks[0].y, this.sticks[1].x, this.sticks[1].y]
      .map(v => Math.max(-32768, Math.min(32767, Math.round(v * 32767))));
    const state = `${flags},${lt},${rt},${axes}`;
    if (state === this.state) return;
    this.state = state;
    this.onChange(flags, lt, rt, axes);
  }
}

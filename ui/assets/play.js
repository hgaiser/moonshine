// The stream page (/play): a shelf of applications, most recently played first. A click on an
// application starts its stream at once; the player (stream.js) runs on this page. Stream settings
// live in a drawer: the defaults, or a full copy of them for one application.
import { $, $$, esc, toast, colorOf, initials } from "/app/util.js";

const RESOLUTIONS = [[1280, 720], [1920, 1080], [2560, 1440], [3840, 2160]];
const FRAME_RATES = [60, 120, 30];
const AUDIO = [[2, "Stereo"], [6, "5.1 surround"], [8, "7.1 surround"]];

/// Moonlight's default bitrate (20 Mb/s at 1080p60), scaled with the pixel rate. PyroWave needs far
/// more: 1 bit per pixel (about 125 Mb/s at 1080p60), 1.5 with full chroma.
function autoBitrate(w, h, fps, pyrowave = false, yuv444 = false) {
  if (pyrowave) return Math.max(20000, Math.min(500000, Math.round(w * h * fps * (yuv444 ? 1.5 : 1) / 1e6) * 1000));
  return Math.max(5000, Math.min(150000, Math.round(20000 * (w * h * fps) / (1920 * 1080 * 60) / 1000) * 1000));
}

// The color theme that the control panel chose.
try {
  const theme = localStorage.getItem("moonshine-theme") || "auto";
  if (theme !== "auto") document.documentElement.setAttribute("data-theme", theme);
} catch { /* Storage blocked. */ }

/* ---------- What this browser keeps ---------- */

// The choices, in this browser. The stream options of the defaults sit at the top level: size
// ("native" or [w, h]), fps, bitrate ({ kbps, width, height, fps, pyrowave } only when the user
// typed one), hdrMode ("auto" or "off"), codec ("auto", "hevc", "h264", "av1" or "pyrowave"),
// yuv444 (full chroma, for PyroWave), audioMode ("auto", 2, 6 or 8), stats, mouse ("raw" or
// "accelerated") and controller. Also: fullscreen (for all applications), app (the last
// application) and apps ({ [app id]: a full copy of the options, for that application only }).
const CHOICES = "moonshine-stream-choices";
const OPTIONS = ["size", "fps", "bitrate", "hdrMode", "codec", "yuv444", "audioMode", "stats", "mouse", "controller"];
function loadChoices() {
  try { return JSON.parse(localStorage.getItem(CHOICES)) || {}; } catch { return {}; }
}
function saveChoices(choices) {
  delete choices.hdr; // The old HDR switch.
  delete choices.audio; // The old fixed audio choice.
  try { localStorage.setItem(CHOICES, JSON.stringify(choices)); } catch { /* Storage blocked or full. */ }
}
const pick = (from, keys) => Object.fromEntries(keys.filter(k => from[k] !== undefined).map(k => [k, from[k]]));
const defaultsOf = choices => pick(choices, OPTIONS);
const ownOf = (choices, id) => choices.apps?.[id] ?? null;
const optionsFor = (choices, id) => ownOf(choices, id) ?? defaultsOf(choices);

// The applications that this browser streamed, most recent first (application IDs).
const RECENT = "moonshine-recent";
function loadRecent() {
  try {
    const list = JSON.parse(localStorage.getItem(RECENT));
    if (Array.isArray(list)) return list.map(String);
  } catch { /* Storage blocked or bad data. */ }
  // Before this list, the page kept only the last application.
  const last = loadChoices().app;
  return last != null ? [String(last)] : [];
}
function markPlayed(id) {
  const list = [String(id), ...loadRecent().filter(r => r !== String(id))].slice(0, 100);
  try { localStorage.setItem(RECENT, JSON.stringify(list)); } catch { /* Storage blocked or full. */ }
}

/* ---------- What this device can do ---------- */

const player = () => window.MoonshineStream;

/// The size of this screen in landscape, also for a phone held upright: the player turns the
/// device to landscape where it can.
function nativeSize() {
  const dpr = window.devicePixelRatio || 1;
  const long = Math.max(screen.width, screen.height), short = Math.min(screen.width, screen.height);
  return [Math.round(long * dpr) & ~1, Math.round(short * dpr) & ~1];
}
function sizeList() {
  const native = nativeSize();
  return [native, ...RESOLUTIONS.filter(r => r[0] !== native[0] || r[1] !== native[1])];
}
function autoChannels() {
  const speakers = player().speakerChannels();
  return speakers >= 8 ? 8 : speakers >= 6 ? 6 : 2;
}

// The codecs that both this browser and this computer support, and why HDR cannot work with each
// (null when it can). Found again when the server's codecs or HDR change.
let device = null;
let deviceKey = null;
function prepare(snap) {
  const key = JSON.stringify([snap.server?.codecs, snap.server?.hdr]);
  if (device && key === deviceKey) return device;
  deviceKey = key;
  device = (async () => {
    const names = player().CODEC_NAMES;
    const server = (snap.server?.codecs || []).map(n => Object.keys(names).find(c => names[c] === n));
    const [all, tenBit] = await Promise.all([player().decodableCodecs(), player().decodableCodecs(true)]);
    const codecs = ["hevc", "h264", "av1", "pyrowave"].filter(c => all.includes(c) && server.includes(c));
    const hdrProblem = {};
    for (const c of [null, ...codecs]) {
      hdrProblem[c ?? "auto"] = !snap.server?.hdr ? "HDR is off on this computer (hdr in the [compositor] table of config.toml)"
        : c === "h264" ? "H.264 has no HDR"
        : c && !tenBit.includes(c) ? `this browser cannot decode 10-bit ${names[c]}`
        : await player().hdrProblem(c);
    }
    return { codecs, hdrProblem, noWebGpu: server.includes("pyrowave") && !all.includes("pyrowave") };
  })();
  return device;
}

/// The stream that `options` asks for, on this device. `dev` is what `prepare` found.
function resolve(options, dev) {
  const sizes = sizeList();
  const size = Array.isArray(options.size) && sizes.find(r => r[0] === options.size[0] && r[1] === options.size[1]) || sizes[0];
  const fps = FRAME_RATES.includes(options.fps) ? options.fps : 60;
  // A codec that this browser cannot decode (an option saved in another browser): Moonshine selects.
  const codec = dev.codecs.includes(options.codec) ? options.codec : null;
  const pyrowave = codec === "pyrowave";
  const yuv444 = pyrowave && Boolean(options.yuv444);
  // A typed bitrate counts only with the same size, frame rate and codec family.
  const b = options.bitrate;
  const typed = b && b.width === size[0] && b.height === size[1] && b.fps === fps && Boolean(b.pyrowave) === pyrowave;
  const problem = dev.hdrProblem[codec ?? "auto"];
  return {
    width: size[0], height: size[1], fps, codec, yuv444,
    bitrateKbps: typed ? b.kbps : autoBitrate(size[0], size[1], fps, pyrowave, yuv444),
    audioChannels: [2, 6, 8].includes(options.audioMode) ? options.audioMode : autoChannels(),
    hdr: options.hdrMode !== "off" && !problem,
    hdrProblem: problem,
    rawMouse: options.mouse !== "accelerated",
    stats: Boolean(options.stats),
    controller: Boolean(options.controller),
  };
}

/// A short text for each option where `options` differs from `base`, for the shelf.
function differences(options, base) {
  const names = player().CODEC_NAMES;
  const out = [];
  const norm = o => ({
    size: Array.isArray(o.size) ? o.size.join("×") : "native",
    fps: FRAME_RATES.includes(o.fps) ? o.fps : 60,
    bitrate: o.bitrate ? o.bitrate.kbps : null,
    hdrMode: o.hdrMode === "off" ? "off" : "auto",
    codec: o.codec && o.codec !== "auto" ? o.codec : "auto",
    yuv444: o.codec === "pyrowave" && Boolean(o.yuv444),
    audioMode: [2, 6, 8].includes(o.audioMode) ? o.audioMode : "auto",
    mouse: o.mouse === "accelerated" ? "accelerated" : "raw",
    controller: Boolean(o.controller),
    stats: Boolean(o.stats),
  });
  const a = norm(options), d = norm(base);
  if (a.size !== d.size) out.push(a.size === "native" ? "This screen" : a.size);
  if (a.fps !== d.fps) out.push(`${a.fps} fps`);
  if (a.bitrate !== d.bitrate) out.push(a.bitrate ? `${a.bitrate / 1000} Mb/s` : "Default bitrate");
  if (a.codec !== d.codec) out.push(a.codec === "auto" ? "Any codec" : names[a.codec]);
  if (a.yuv444 !== d.yuv444) out.push(a.yuv444 ? "4:4:4" : "4:2:0");
  if (a.hdrMode !== d.hdrMode) out.push(a.hdrMode === "off" ? "HDR off" : "HDR auto");
  if (a.audioMode !== d.audioMode) out.push(a.audioMode === "auto" ? "Audio auto" : AUDIO.find(x => x[0] === a.audioMode)[1]);
  if (a.mouse !== d.mouse) out.push(a.mouse === "raw" ? "Raw mouse" : "Accelerated mouse");
  if (a.controller !== d.controller) out.push(a.controller ? "Touch controller" : "No touch controller");
  if (a.stats !== d.stats) out.push(a.stats ? "Statistics" : "No statistics");
  return out;
}

/* ---------- The page ---------- */

let snap = null;
let message = null; // Why the last stream ended, until the next stream.
let playing = false;
let shown = null; // What the page shows: drawn again only when this changes, to keep scroll and focus.
let focusOnce = new URLSearchParams(location.search).get("app"); // A link from the control panel.
let current = null; // The ID of the selected application: the spotlight and the backdrop show it.

const OFFLINE = "offline";

async function load() {
  if (playing) return;
  try {
    const res = await fetch("/api/snapshot");
    // A reverse proxy in front of a stopped Moonshine answers with its own HTML error page.
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    snap = await res.json();
  } catch (e) {
    console.warn("Moonshine did not answer:", e);
    if (shown === OFFLINE) return;
    shown = OFFLINE;
    snap = null;
    notes(`<div class="play-offline" role="status">
      <span class="play-wait"><i></i>Waiting for Moonshine…</span>
      <p class="muted">Moonshine does not answer. Check that it runs. This page connects again when it starts.</p>
    </div>`);
    $("#library-loading").hidden = true;
    $("#shelf").innerHTML = "";
    select(null);
    return;
  }
  const s = snap.session;
  const state = JSON.stringify([snap.server?.browser_streaming, snap.server?.codecs, snap.server?.hdr,
    s && [s.application, s.device, s.phase, s.browser_rejoin, s.width, s.height, s.fps],
    (snap.library || []).map(a => [a.id, a.title, a.boxart]), message]);
  if (state === shown) return;
  shown = state;
  render();
}

// A session can start or stop elsewhere (Moonlight, the control panel): follow it.
setInterval(load, 3000);

function notes(html) { $("#notes").innerHTML = html; }

/// The session that blocks a new stream here, if any: { rejoin, session }.
function blocker() {
  const session = snap?.session;
  if (!session) return null;
  return { rejoin: Boolean(session.browser_rejoin), session };
}

/// The applications in shelf order: the running one, then the recently played ones, then the rest
/// by name.
function ordered() {
  const apps = [...(snap.library || [])];
  const recent = loadRecent();
  const rank = a => { const i = recent.indexOf(String(a.id)); return i < 0 ? Infinity : i; };
  const running = snap.session?.application;
  apps.sort((a, b) => (b.title === running) - (a.title === running) || rank(a) - rank(b)
    || a.title.localeCompare(b.title, undefined, { sensitivity: "base" }));
  return apps;
}

const TUNE = `<svg viewBox="0 0 16 16" aria-hidden="true"><path fill="currentColor" d="M2 3h7v2H2zM12 3h2v2h-2zM9 2h3v4H9zM2 11h2v2H2zM7 11h7v2H7zM4 10h3v4H4z"/></svg>`;

function render() {
  $("#library-loading").hidden = true;
  if (!player()) {
    notes(`<p class="play-note bad">The stream player did not load. Reload the page.</p>`);
    return;
  }
  if (snap.server?.browser_streaming === false) {
    notes(`<p class="play-note">Streaming in the browser is off. To turn it on, set <code>streaming = true</code> in the [ui] table of config.toml, then restart Moonshine.</p>`);
    $("#shelf").innerHTML = "";
    select(null);
    return;
  }
  prepare(snap);
  const missing = player().missingFeatures();
  const block = blocker();
  const parts = [];
  if (message) parts.push(`<p class="play-note" id="message"><span class="grow">${esc(message)}</span><button type="button" class="btn sm ghost note-close" id="message-close" aria-label="Close">✕</button></p>`);
  if (missing) parts.push(`<p class="play-note bad">${esc(missing)}</p>`);
  if (block?.rejoin) {
    const s = block.session;
    parts.push(`<div class="play-note running" id="block">
      <span class="live-dot"></span>
      <span class="grow">${esc(s.application || "A session")} runs at ${s.width} × ${s.height} @ ${s.fps}. A browser streamed it and lost the connection.</span>
      <button type="button" class="btn sm primary" id="s-rejoin" ${missing ? "disabled" : ""}>Reconnect</button>
      <button type="button" class="btn sm danger" id="s-stop" data-confirm="Stop the stream? ${esc(s.application || "The application")} closes, and you cannot reconnect to it.">Stop</button>
    </div>`);
  } else if (block) {
    const s = block.session;
    parts.push(`<div class="play-note running" id="block">
      <span class="live-dot"></span>
      <span class="grow">${esc(s.device || "Another device")} ${s.phase === "streaming" ? "streams" : "starts"} ${esc(s.application || "an application")} now. To start a stream here, stop that stream first. The application closes.</span>
      <button type="button" class="btn sm danger" id="s-stop" data-confirm="Stop the stream? ${esc(s.application || "The application")} closes and ${esc(s.device || "the other device")} disconnects.">Stop the stream</button>
    </div>`);
  }
  notes(parts.join(""));
  $("#s-stop")?.addEventListener("click", stopStream);
  $("#s-rejoin")?.addEventListener("click", () => rejoin());
  $("#message-close")?.addEventListener("click", () => { message = null; $("#message")?.remove(); });

  const apps = ordered();
  const shelf = $("#shelf");
  const keep = document.activeElement?.closest?.(".game")?.dataset.id;
  const scroll = [shelf.scrollLeft, shelf.scrollTop];
  if (!apps.length) {
    shelf.innerHTML = `<li class="shelf-empty muted">No applications. Add them in the control panel, under Applications.</li>`;
    select(null);
    return;
  }
  const running = block?.session.application;
  shelf.innerHTML = apps.map(a => {
    const live = a.title === running;
    const locked = Boolean(missing) || (block && !(block.rejoin && live));
    return `<li class="game${live ? " is-live" : ""}${locked ? " locked" : ""}" data-id="${a.id}">
      <button type="button" class="cover" ${locked ? 'aria-disabled="true"' : ""} aria-label="${live && block.rejoin ? "Reconnect to" : "Play"} ${esc(a.title)}" title="${esc(a.title)}">
        <span class="art" style="--tint:${colorOf(a.title)}">
          <span class="art-fallback"><b>${esc(initials(a.title))}</b><span>${esc(a.title)}</span></span>
          ${a.boxart ? `<img src="/api/boxart?id=${a.id}" alt="" loading="lazy" decoding="async" draggable="false">` : ""}
        </span>
        ${live ? `<span class="live-tag"><span class="live-dot"></span>${block.rejoin ? "reconnect" : "running"}</span>` : ""}
        <span class="play-glyph" aria-hidden="true"><svg viewBox="0 0 8 8"><path fill="currentColor" d="M2 1h1v1h1v1h1v1H4v1H3v1H2z"/></svg></span>
      </button>
      <div class="game-text">
        <span class="game-title">${esc(a.title)}</span>
        <span class="game-sub"></span>
      </div>
      <button type="button" class="tune" aria-label="Stream settings for ${esc(a.title)}" title="Stream settings for ${esc(a.title)}">${TUNE}</button>
    </li>`;
  }).join("");
  // An image that fails to load leaves the drawn tile.
  $$("img", shelf).forEach(img => {
    img.addEventListener("error", () => img.remove(), { once: true });
    // A square icon (from a desktop entry) is shown whole, not cut to the cover.
    const fit = () => { if (img.naturalWidth >= img.naturalHeight * .85) img.classList.add("icon"); };
    if (img.complete && img.naturalWidth) fit(); else img.addEventListener("load", fit, { once: true });
  });
  shelf.scrollLeft = scroll[0]; shelf.scrollTop = scroll[1];
  const find = id => id != null && $(`.game[data-id="${CSS.escape(String(id))}"]`, shelf);
  const again = find(keep);
  if (again) again.querySelector(".cover").focus({ preventScroll: true });
  // The selection stays on its application; at first, it is the first application.
  const chosen = again || find(current) || $(".game", shelf);
  select(chosen);
  decorate();
  // The order can change (a stream moves its application to the front): keep the selection seen.
  if (!again && chosen && matchMedia("(min-width: 641px)").matches) chosen.scrollIntoView({ block: "nearest", inline: "nearest" });
  if (focusOnce) {
    const li = find(focusOnce);
    focusOnce = null;
    if (li) { li.querySelector(".cover").focus({ preventScroll: true }); li.scrollIntoView({ block: "nearest", inline: "center" }); }
  }
}

/// Select an application (its `li`, or null for none): it grows on the shelf, the spotlight shows
/// its name and settings, and its art fills the backdrop.
function select(li) {
  const id = li ? li.dataset.id : null;
  const changed = id !== current || (li && !li.classList.contains("current"));
  current = id;
  $$("#shelf .game.current").forEach(g => { if (g !== li) g.classList.toggle("current", false); });
  li?.classList.add("current");
  spotlight();
  if (changed) backdrop(li ? appOf(li) : null);
}

/// The spotlight under the shelf: the selected application's name, state and actions.
function spotlight() {
  const li = current != null && $(`#shelf .game[data-id="${CSS.escape(current)}"]`);
  const spot = $("#spotlight");
  spot.hidden = !li;
  if (!li) return;
  const live = li.classList.contains("is-live"), locked = li.classList.contains("locked");
  const rejoining = live && !locked;
  $("#spot-title").textContent = li.querySelector(".game-title").textContent;
  const sub = li.querySelector(".game-sub").textContent;
  $("#spot-sub").innerHTML = live ? `<span class="live-dot"></span>${rejoining ? "Runs now · reconnect to continue" : "Runs now on another device"}`
    : li.classList.contains("has-own") ? `<span class="spot-own">${TUNE}Own settings</span> ${esc(sub)}`
    : "Default settings";
  $("#spot-play span").textContent = rejoining ? "Reconnect" : "Play";
  $("#spot-play").disabled = locked;
}

/// The backdrop: the art of the selected application, blurred, cross-faded from the last one.
const backdropLayers = $$("#backdrop i");
let backdropFront = 0;
function backdrop(app) {
  const next = backdropLayers[1 - backdropFront], last = backdropLayers[backdropFront];
  if (app) {
    next.style.setProperty("--tint", colorOf(app.title));
    next.style.backgroundImage = app.boxart ? `url("/api/boxart?id=${app.id}")` : "";
    next.classList.add("on");
    backdropFront = 1 - backdropFront;
  }
  last.classList.toggle("on", false);
}

/// Mark the applications with their own settings, and say how those differ from the defaults.
function decorate() {
  const choices = loadChoices();
  const base = defaultsOf(choices);
  for (const li of $$("#shelf .game")) {
    const own = ownOf(choices, li.dataset.id);
    const diff = own ? differences(own, base) : [];
    const text = own ? (diff.length ? diff.join(" · ") : "Own settings, same as the defaults") : "";
    li.classList.toggle("has-own", Boolean(own));
    const tune = li.querySelector(".tune");
    const title = li.querySelector(".game-title").textContent;
    tune.title = own ? `Own stream settings: ${text}` : `Stream settings for ${title}`;
    tune.setAttribute("aria-label", own ? `Stream settings for ${title} (own settings: ${text})` : `Stream settings for ${title}`);
    li.querySelector(".game-sub").textContent = text;
  }
  spotlight();
}

/// Ask before the running session stops, as the control panel does: the application closes. The
/// question is the button's `data-confirm`.
function stopStream() {
  if ($("#s-stop-confirm")) return;
  const button = $("#s-stop");
  $("#block").insertAdjacentHTML("afterend", `
    <div class="confirm" id="s-stop-confirm"><span>${esc(button.dataset.confirm)}</span>
      <button type="button" class="btn sm" id="s-stop-no">Keep streaming</button><button type="button" class="btn sm danger solid" id="s-stop-yes">Stop stream</button></div>`);
  $("#s-stop-no").onclick = () => { $("#s-stop-confirm").remove(); button.focus(); };
  $("#s-stop-yes").onclick = () => sendStop($("#s-stop-yes"));
  $("#s-stop-no").focus();
}

async function sendStop(button) {
  button.disabled = true;
  try {
    const res = await fetch("/api/action", {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Moonshine-UI": "1" },
      body: JSON.stringify({ action: "stop_session" }),
    });
    const data = await res.json().catch(() => ({}));
    if (!res.ok || data.error) throw new Error(data.error || `The request failed (${res.status}).`);
  } catch (e) {
    toast(e.message, 6000);
    button.disabled = false;
  }
  shown = null;
  load();
}

/* ---------- Streaming ---------- */

function opened(title) {
  return {
    title,
    onClose: (text, failed) => {
      message = text || null;
      playing = false;
      shown = null;
      if (text && failed) toast(text, 9000);
      load();
    },
  };
}

/// Start a stream of `app` with its settings. Called in the click: full screen and audio need the
/// user gesture, which lasts long enough for the short wait on `prepare`.
async function play(app) {
  if (playing || !snap) return;
  const dev = await prepare(snap);
  const choices = loadChoices();
  const s = resolve(optionsFor(choices, app.id), dev);
  markPlayed(app.id);
  current = String(app.id); // Back on the page, the selection is on this application.
  saveChoices({ ...choices, app: app.id });
  message = null;
  playing = true;
  if ($("#drawer").open) $("#drawer").close();
  player().open({
    applicationId: app.id,
    ...s,
    fullscreen: choices.fullscreen !== false,
    ...opened(app.title),
  });
}

/// Attach again to the session that a browser lost. Its size, frame rate and codec stay; the
/// bitrate, mouse, statistics and controller come from the application's settings.
async function rejoin() {
  if (playing || !snap?.session) return;
  const session = snap.session;
  const dev = await prepare(snap);
  const choices = loadChoices();
  const app = (snap.library || []).find(a => a.title === session.application);
  const options = optionsFor(choices, app?.id);
  const pyrowave = session.stream?.codec === "PyroWave";
  const b = options.bitrate;
  const typed = b && b.width === session.width && b.height === session.height && b.fps === session.fps && Boolean(b.pyrowave) === pyrowave;
  message = null;
  playing = true;
  player().open({
    applicationId: app ? app.id : 0,
    width: session.width, height: session.height, fps: session.fps,
    bitrateKbps: typed ? b.kbps : autoBitrate(session.width, session.height, session.fps, pyrowave),
    audioChannels: autoChannels(),
    hdr: !dev.hdrProblem[pyrowave ? "pyrowave" : "auto"],
    // A reconnecting browser takes the session's codec; PyroWave has to be asked for.
    codec: pyrowave ? "pyrowave" : null,
    yuv444: false,
    rawMouse: options.mouse !== "accelerated",
    stats: Boolean(options.stats),
    controller: Boolean(options.controller),
    fullscreen: choices.fullscreen !== false,
    ...opened(session.application),
  });
}

const appOf = li => (snap?.library || []).find(a => String(a.id) === li.dataset.id);

/* ---------- The shelf: click, keys, wheel and long press ---------- */

const shelf = $("#shelf");
let pressed = null; // A long press opened the drawer: the click that follows does not play.

shelf.addEventListener("click", e => {
  const li = e.target.closest(".game");
  if (!li) return;
  if (e.target.closest(".tune")) { openDrawer(li.dataset.id); return; }
  if (!e.target.closest(".cover, .game-text")) return;
  if (pressed === li) { pressed = null; return; }
  activate(li);
});

/// Start the application's stream, or reconnect to it.
function activate(li) {
  const app = appOf(li);
  if (!app || li.classList.contains("locked")) {
    if (li.classList.contains("locked")) $("#block")?.animate([{ transform: "translateX(-4px)" }, { transform: "translateX(4px)" }, { transform: "none" }], { duration: 180 });
    return;
  }
  if (li.classList.contains("is-live")) rejoin(); else play(app);
}

// The pointer and the keyboard select: the spotlight follows them.
shelf.addEventListener("pointerover", e => {
  if (e.pointerType !== "mouse") return;
  const li = e.target.closest(".game");
  if (li && li.dataset.id !== current) select(li);
});
shelf.addEventListener("focusin", e => {
  const li = e.target.closest(".game");
  if (li && li.dataset.id !== current) select(li);
});
const currentLi = () => current != null && $(`#shelf .game[data-id="${CSS.escape(current)}"]`);
$("#spot-play").addEventListener("click", () => { const li = currentLi(); if (li) activate(li); });
$("#spot-tune").addEventListener("click", () => { if (current != null) openDrawer(current); });

// Right click, a long press and the context menu key open the application's settings.
shelf.addEventListener("contextmenu", e => {
  const li = e.target.closest(".game");
  if (!li) return;
  e.preventDefault();
  if (!$("#drawer").open) openDrawer(li.dataset.id);
});
let pressTimer = null;
shelf.addEventListener("pointerdown", e => {
  pressed = null;
  if (e.pointerType !== "touch") return;
  const li = e.target.closest(".game");
  if (!li || e.target.closest(".tune")) return;
  const [x, y] = [e.clientX, e.clientY];
  clearTimeout(pressTimer);
  pressTimer = setTimeout(() => { pressed = li; navigator.vibrate?.(10); openDrawer(li.dataset.id); }, 550);
  const cancel = ev => {
    if (ev.type === "pointermove" && Math.hypot(ev.clientX - x, ev.clientY - y) < 10) return;
    clearTimeout(pressTimer);
    shelf.removeEventListener("pointermove", cancel);
  };
  shelf.addEventListener("pointermove", cancel);
  shelf.addEventListener("pointerup", cancel, { once: true });
  shelf.addEventListener("pointercancel", cancel, { once: true });
});

// The keyboard drives the shelf from anywhere on the page: the arrow keys move the selection, Home
// and End go to the ends, and Enter streams the selected application. Not while a stream runs or
// the drawer is open, and not when another control (a button, a field) has focus.
document.addEventListener("keydown", e => {
  if (playing || drawer.open || e.defaultPrevented || e.altKey || e.ctrlKey || e.metaKey || e.shiftKey) return;
  const el = document.activeElement;
  const onCover = Boolean(el?.classList?.contains("cover"));
  if (!onCover && el && el !== document.body && el.matches("input, select, textarea, button, a, [contenteditable]")) return;
  const covers = $$("#shelf .cover");
  if (!covers.length) return;
  const li = currentLi();
  const i = li ? covers.indexOf(li.querySelector(".cover")) : -1;
  if (e.key === "Enter") {
    // Also on a focused cover: the default action would click it a second time.
    e.preventDefault();
    if (li) activate(li);
    return;
  }
  // In the phone grid, up and down move by a whole row.
  // The card's layout position: the growth of the selected cover (a transform) does not count.
  const top = c => c.closest(".game").offsetTop;
  const row = covers.filter(c => Math.abs(top(c) - top(covers[0])) < 4).length;
  const step = { ArrowRight: 1, ArrowLeft: -1, ArrowDown: row > 1 && row < covers.length ? row : 1, ArrowUp: row > 1 && row < covers.length ? -row : -1 }[e.key];
  const next = e.key === "Home" ? 0 : e.key === "End" ? covers.length - 1 : step === undefined ? undefined : i < 0 ? 0 : i + step;
  if (next === undefined) return;
  e.preventDefault();
  const target = covers[Math.max(0, Math.min(covers.length - 1, next))];
  target.focus({ preventScroll: true });
  select(target.closest(".game"));
  target.closest(".game").scrollIntoView({ block: "nearest", inline: "nearest", behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth" });
});

// A mouse wheel scrolls the horizontal shelf.
shelf.addEventListener("wheel", e => {
  if (e.ctrlKey || Math.abs(e.deltaX) > Math.abs(e.deltaY)) return;
  if (shelf.scrollWidth <= shelf.clientWidth) return;
  const max = shelf.scrollWidth - shelf.clientWidth;
  if ((e.deltaY < 0 && shelf.scrollLeft <= 0) || (e.deltaY > 0 && shelf.scrollLeft >= max - 1)) return;
  e.preventDefault();
  shelf.scrollLeft += e.deltaMode === 1 ? e.deltaY * 40 : e.deltaY;
}, { passive: false });

/* ---------- The settings drawer ---------- */

const drawer = $("#drawer");
let editing = null; // null: the defaults; else the ID of the application.

$("#defaults-btn").addEventListener("click", () => openDrawer(null));
drawer.addEventListener("close", () => {
  const id = editing;
  editing = undefined;
  // Back to the application's tile, also when the shelf was drawn again meanwhile.
  const tune = id != null && $(`#shelf .game[data-id="${CSS.escape(id)}"] .tune`);
  (tune || (id == null ? $("#defaults-btn") : null))?.focus({ preventScroll: true });
});
// A click on the backdrop closes the drawer.
drawer.addEventListener("click", e => { if (e.target === drawer) drawer.close(); });

async function openDrawer(id) {
  if (!snap || !player()) return;
  editing = id == null ? null : String(id);
  await drawDrawer();
  if (!drawer.open) drawer.showModal();
}

async function drawDrawer() {
  const dev = await prepare(snap);
  const names = player().CODEC_NAMES;
  const choices = loadChoices();
  const app = editing == null ? null : (snap.library || []).find(a => String(a.id) === editing);
  if (editing != null && !app) { drawer.close(); return; }
  const own = app ? ownOf(choices, app.id) : null;
  const options = app ? own ?? defaultsOf(choices) : defaultsOf(choices);
  const off = app && !own ? "disabled" : "";
  const sizes = sizeList();
  const sizeIndex = Array.isArray(options.size) ? Math.max(0, sizes.findIndex(r => r[0] === options.size[0] && r[1] === options.size[1])) : 0;
  const fps = FRAME_RATES.includes(options.fps) ? options.fps : 60;
  const codec = dev.codecs.includes(options.codec) ? options.codec : "auto";
  const audio = [2, 6, 8].includes(options.audioMode) ? options.audioMode : "auto";
  const speakers = player().speakerChannels();
  const channelsName = n => AUDIO.find(a => a[0] === n)[1];
  const others = Object.keys(choices.apps || {}).map(k => (snap.library || []).find(a => String(a.id) === k)).filter(Boolean);

  $("#drawer-form").innerHTML = `
    <header class="drawer-head">
      ${app ? `<span class="drawer-art" style="--tint:${colorOf(app.title)}"><b>${esc(initials(app.title))}</b>${app.boxart ? `<img src="/api/boxart?id=${app.id}" alt="">` : ""}</span>` : ""}
      <div class="grow">
        <h2 id="drawer-title">${app ? esc(app.title) : "stream defaults"}</h2>
        <p class="muted">${app ? "Stream settings for this application, in this browser." : "For every application without its own settings. Saved in this browser."}</p>
      </div>
      <button type="submit" class="btn sm ghost" value="close" aria-label="Close">✕</button>
    </header>
    <div class="drawer-scroll">
      ${app ? `<div class="own-switch${own ? " on" : ""}">
        <label class="switch"><input type="checkbox" id="d-own" ${own ? "checked" : ""}><span>Use own settings</span></label>
        <span class="help">${own ? "This application keeps its own copy of the settings. Changes to the defaults do not change it. Turn this off to go back to the defaults." : "This application uses the defaults. Turn this on to copy them and change them for this application only."}</span>
      </div>` : `<fieldset class="group">
        <legend>this browser</legend>
        <div class="field"><label class="switch"><input type="checkbox" id="d-full" ${choices.fullscreen !== false ? "checked" : ""}><span>Start in full screen</span></label><span class="help">For all applications. On a phone or tablet, also turns the screen to landscape.</span></div>
      </fieldset>`}
      <fieldset class="group" ${off}>
        <legend>video</legend>
        <div class="field"><label for="d-size">Resolution</label><select id="d-size">${sizes.map((r, i) => `<option value="${i}" ${i === sizeIndex ? "selected" : ""}>${r[0]} × ${r[1]}${i === 0 ? " (this screen)" : ""}</option>`).join("")}</select></div>
        <div class="field"><label for="d-fps">Frame rate</label><select id="d-fps">${FRAME_RATES.map(f => `<option value="${f}" ${f === fps ? "selected" : ""}>${f}</option>`).join("")}</select></div>
        <div class="field"><label for="d-rate">Bitrate (Mb/s)</label><input type="number" id="d-rate" min="1" max="500" step="1"><span class="help" id="d-rate-help"></span></div>
        <div class="field"><label for="d-codec">Video codec</label><select id="d-codec"><option value="auto">Automatic</option>${dev.codecs.map(c => `<option value="${c}" ${c === codec ? "selected" : ""}>${names[c]}</option>`).join("")}${dev.noWebGpu ? `<option disabled>${names.pyrowave} (needs WebGPU)</option>` : ""}</select><span class="help" id="d-codec-help"></span></div>
        <div class="field" id="d-444-field" hidden><label class="switch"><input type="checkbox" id="d-444" ${options.yuv444 ? "checked" : ""}><span>Full chroma (4:4:4)</span></label><span class="help">Colour at the full resolution, for sharp coloured text. It takes about half more bitrate.</span></div>
        <div class="field"><label for="d-hdr">HDR</label><select id="d-hdr"><option value="auto">Automatic</option><option value="off" ${options.hdrMode === "off" ? "selected" : ""}>Off</option></select><span class="help" id="d-hdr-help"></span></div>
      </fieldset>
      <fieldset class="group" ${off}>
        <legend>audio</legend>
        <div class="field"><label for="d-audio">Channels</label><select id="d-audio"><option value="auto">Automatic (${channelsName(autoChannels())})</option>${AUDIO.map(([n, l]) => `<option value="${n}" ${n === audio ? "selected" : ""}>${l}</option>`).join("")}</select><span class="help">This device has ${speakers} audio channel${speakers === 1 ? "" : "s"}. The browser mixes more channels down to fit.</span></div>
      </fieldset>
      <fieldset class="group" ${off}>
        <legend>input</legend>
        <div class="field"><label for="d-mouse">Captured mouse</label><select id="d-mouse"><option value="raw">Raw (for games)</option><option value="accelerated" ${options.mouse === "accelerated" ? "selected" : ""}>Accelerated (as on this device)</option></select><span class="help">The first click in the stream captures the mouse. Raw motion has no acceleration, for exact aim.</span></div>
        <div class="field"><label class="switch"><input type="checkbox" id="d-pad" ${options.controller ? "checked" : ""}><span>Show the on-screen controller</span></label><span class="help">A gamepad on top of the stream, for a touch screen. The Controller button in the stream bar shows or hides it.</span></div>
      </fieldset>
      <fieldset class="group" ${off}>
        <legend>overlay</legend>
        <div class="field"><label class="switch"><input type="checkbox" id="d-stats" ${options.stats ? "checked" : ""}><span>Show statistics</span></label><span class="help">Frame rate, bitrate, decode time, round trip and loss. Ctrl+Alt+Shift+S shows or hides them during the stream.</span></div>
      </fieldset>
      ${!app && others.length ? `<div class="group own-list"><span class="legend">own settings</span>
        <p class="help">These applications do not use the defaults:</p>
        <div class="chips">${others.map(a => `<button type="button" class="chip" data-app="${a.id}">${TUNE}${esc(a.title)}</button>`).join("")}</div></div>` : ""}
    </div>
    <footer class="drawer-foot">
      ${app ? `<button type="button" class="btn primary" id="d-play" ${playable(app) ? "" : "disabled"}>Play ${esc(app.title)}</button>` : ""}
      <button type="submit" class="btn" value="close">Done</button>
    </footer>`;

  $$("img", drawer).forEach(img => img.addEventListener("error", () => img.remove(), { once: true }));
  $$(".chip", drawer).forEach(chip => chip.addEventListener("click", () => { editing = chip.dataset.app; drawDrawer(); }));
  $("#d-play")?.addEventListener("click", () => play(app));
  $("#d-own")?.addEventListener("change", e => {
    const next = loadChoices();
    next.apps = { ...next.apps };
    if (e.target.checked) next.apps[app.id] = structuredClone(defaultsOf(next));
    else delete next.apps[app.id];
    if (!Object.keys(next.apps).length) delete next.apps;
    saveChoices(next);
    decorate();
    drawDrawer().then(() => $("#d-own")?.focus());
  });
  $("#d-full")?.addEventListener("change", e => saveChoices({ ...loadChoices(), fullscreen: e.target.checked }));

  // What the form shows, as options. A bitrate from the field counts only when the user typed it:
  // after a change of size, frame rate or codec, the field shows that stream's bitrate.
  const read = typed => {
    const stored = app ? ownOf(loadChoices(), app.id) ?? {} : defaultsOf(loadChoices());
    const index = Number($("#d-size").value);
    const size = sizes[index];
    const fps = Number($("#d-fps").value);
    const codec = $("#d-codec").value;
    const pyrowave = codec === "pyrowave";
    const yuv444 = pyrowave && $("#d-444").checked;
    let bitrate = stored.bitrate ?? null;
    if (typed) {
      const kbps = Math.round(Number($("#d-rate").value || 0) * 1000);
      const auto = autoBitrate(size[0], size[1], fps, pyrowave, yuv444);
      const same = bitrate && bitrate.width === size[0] && bitrate.height === size[1] && bitrate.fps === fps && Boolean(bitrate.pyrowave) === pyrowave;
      // A default bitrate removes only a typed bitrate for this size, frame rate and codec.
      bitrate = kbps > 0 && kbps !== auto ? { kbps, width: size[0], height: size[1], fps, pyrowave } : same ? null : bitrate;
    }
    return {
      size: index === 0 ? "native" : size,
      fps,
      bitrate,
      hdrMode: $("#d-hdr").value === "off" ? "off" : "auto",
      codec,
      yuv444,
      audioMode: $("#d-audio").value === "auto" ? "auto" : Number($("#d-audio").value),
      stats: $("#d-stats").checked,
      mouse: $("#d-mouse").value === "accelerated" ? "accelerated" : "raw",
      controller: $("#d-pad").checked,
    };
  };
  const store = options => {
    const next = loadChoices();
    if (app) next.apps = { ...next.apps, [app.id]: options };
    else Object.assign(next, options);
    saveChoices(next);
    decorate();
  };
  // The help texts and the bitrate follow the choices.
  const follow = options => {
    const s = resolve(options, dev);
    if (document.activeElement !== $("#d-rate")) $("#d-rate").value = s.bitrateKbps / 1000;
    const pyrowave = s.codec === "pyrowave";
    $("#d-444-field").hidden = !pyrowave;
    $("#d-rate-help").textContent = pyrowave
      ? "The whole stream, with FEC and audio. The default for PyroWave is 1 bit per pixel (1.5 with full chroma), about 125 Mb/s at 1080p60."
      : "The whole stream, with FEC and audio. The default follows Moonlight: 20 Mb/s at 1080p60.";
    $("#d-codec-help").textContent = (s.codec ? `The stream uses ${names[s.codec]}.`
      : dev.codecs.length ? "Moonshine selects HEVC, then H.264, then AV1. PyroWave, if listed, takes 5 to 10 times the bitrate, for less delay."
      : "This browser and this computer have no codec in common.")
      + (dev.noWebGpu ? " PyroWave needs WebGPU. In Chrome or Edge on Linux, turn on chrome://flags/#enable-unsafe-webgpu and chrome://flags/#enable-vulkan." : "");
    $("#d-hdr-help").textContent = options.hdrMode === "off" ? "The stream is SDR."
      : s.hdrProblem ? `The stream is SDR: ${s.hdrProblem}.`
      : `The stream is HDR (10-bit ${s.codec ? names[s.codec] : "HEVC or AV1"}).`;
  };
  follow(read(false));
  const form = $("#drawer-form");
  // Enter in the bitrate field closes the drawer: keep the number first.
  form.onsubmit = () => { if (document.activeElement?.id === "d-rate") form.onchange({ target: $("#d-rate"), type: "change" }); };
  form.oninput = form.onchange = e => {
    const id = e.target.id;
    if (!id || id === "d-own" || id === "d-full") return;
    // Only "change" for the bitrate stores it: a half-typed number is not a choice yet.
    if (id === "d-rate" && e.type === "input") return;
    if (e.type === "input" && e.target.tagName !== "INPUT") return;
    const options = read(id === "d-rate");
    if (app && !ownOf(loadChoices(), app.id)) return;
    store(options);
    follow(options);
  };
}

/// Whether a click on the application's tile starts a stream now.
function playable(app) {
  const li = $(`#shelf .game[data-id="${CSS.escape(String(app.id))}"]`);
  return li && !li.classList.contains("locked") && !li.classList.contains("is-live");
}

// Escape goes back to the control panel. During a stream, Escape belongs to the stream (and to
// the browser, to leave full screen or release the mouse); with the drawer open, it closes it.
document.addEventListener("keydown", e => {
  if (e.key !== "Escape" || playing || e.defaultPrevented || drawer.open) return;
  location.href = "/";
});

load();

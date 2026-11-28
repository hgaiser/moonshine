// The Stream panel on Home: the session that runs now, and the live graphs of its stats.
import { $, $$, esc, css, now, fmtDur, channels } from "./util.js";
import { snap } from "./state.js";
import { act } from "./api.js";

const STAGES = [["wait", "Capture wait"], ["import", "Import"], ["convert", "Convert"], ["encode", "Encode"], ["packetize", "Packetize"], ["send", "Send"]];
const MAX = 240;
const stats = { stream: null, buckets: [] };
let statsFollow = true, frozen = null;
const view = () => statsFollow ? stats.buckets : frozen;
const hover = { lat: null, br: null, fps: null };

/** Handles a stats message from the WebSocket. */
export function onStats(m) {
  if (m.type === "stats_history") { stats.stream = m.stream; stats.buckets = m.buckets || []; renderSession(); }
  else if (m.type === "stats_start") { stats.stream = m.stream; stats.buckets = []; statsFollow = true; frozen = null; renderSession(); }
  else if (m.type === "bucket") { stats.buckets.push(m.data); if (stats.buckets.length > MAX) stats.buckets.shift(); drawAll(); }
  else if (m.type === "stats_stop") { stats.stream = null; renderSession(); }
}

export function renderSession() {
  const el = $("#session");
  if (!snap) return;
  const s = snap.session;
  if (!s) {
    el.innerHTML = `
      <div class="panel-head"><h2>Stream</h2><span class="pill plain">Idle</span></div>
      <div class="empty">
        <h3 style="font-size:18px;font-weight:600;margin:0">No one is streaming</h3>
        <p class="muted" style="margin:0;max-width:56ch">Open Moonlight on a paired device and select an application${snap.server?.browser_streaming === false ? "" : ", or select Play to stream to this browser"}. The live graphs for the stream show here.</p>
      </div>
      ${stats.buckets.length ? chartsHTML(true) : ""}`;
  } else {
    const st = s.stream || stats.stream;
    const who = esc(s.device || "A device");
    const title = s.phase === "streaming" ? `${who} is streaming ${esc(s.application)}` : `${who} is starting ${esc(s.application)}`;
    const pill = s.phase === "streaming" ? '<span class="pill ok">● Live</span>' : '<span class="pill info">Starting</span>';
    el.innerHTML = `
      <div class="session-top">
        <div class="session-title"><h3>${title}</h3>${pill}</div>
        <span style="display:flex;gap:8px">${s.browser_rejoin ? '<button class="btn sm" id="join-browser">Reconnect</button>' : ""}<button class="btn sm danger" id="stop">Stop stream</button></span>
      </div>
      <div id="stop-confirm"></div>
      <dl class="facts">
        <div><dt>Mode</dt><dd>${s.width} × ${s.height} @ ${s.fps}</dd></div>
        <div><dt>Video</dt><dd>${st ? esc(st.codec) + " · " + (st.hdr ? "HDR10" : "SDR") : s.hdr ? "HDR10" : "SDR"}</dd></div>
        <div><dt>Target bitrate</dt><dd>${st ? (st.bitrate_kbps / 1000).toFixed(0) + " Mb/s" : "—"}</dd></div>
        <div><dt>Audio</dt><dd>${channels(s.audio_channels)}</dd></div>
        <div><dt>Duration</dt><dd id="dur">${fmtDur(now() - s.started)}</dd></div>
      </dl>
      ${chartsHTML(false)}`;
    $("#stop").onclick = () => {
      $("#stop-confirm").innerHTML = `<div class="confirm"><span>Stop the stream? The application closes and Moonlight disconnects.</span>
        <button class="btn sm" id="stop-no">Keep streaming</button><button class="btn sm danger solid" id="stop-yes">Stop stream</button></div>`;
      $("#stop-no").onclick = () => { $("#stop-confirm").innerHTML = ""; };
      $("#stop-yes").onclick = async () => { $("#stop-yes").disabled = true; await act("stop_session"); };
    };
  }
  // Play in this browser: from the menu always, and next to Stop stream to reconnect to the
  // session of a browser that lost its stream.
  const off = snap.server?.browser_streaming === false;
  $("#play").hidden = off;
  const joinButton = $("#join-browser");
  if (joinButton && off) joinButton.remove();
  else if (joinButton) joinButton.onclick = () => { location.href = "/play"; };
  bindCharts();
  drawAll();
}

/* ---------- Graphs ---------- */
function chartsHTML(idle) {
  const leg = STAGES.map(([k, l]) => `<span><i style="background:var(--s-${k})"></i>${l}</span>`).join("") + `<span><i style="background:var(--fg);height:2px"></i>Slowest frame</span>`;
  return `<div class="charts-head">
      <span class="muted">${idle ? "Last stream" : "Last 60 seconds"}${!idle && !statsFollow ? ' · <span class="paused">Paused. New data still arrives.</span>' : ""}</span>
      ${idle ? "" : `<label class="switch"><input type="checkbox" id="stats-follow" ${statsFollow ? "checked" : ""}><span>Follow</span></label>`}
    </div>
    <div class="charts"${idle ? ' style="opacity:.55"' : ""}>
    <div class="chart" data-c="lat">
      <div class="chart-head"><h3>Frame latency</h3><span class="readout" id="ro-lat"></span></div>
      <canvas id="c-lat" aria-label="Time of each pipeline stage over the last 60 seconds"></canvas>
      <div class="legend">${leg}</div>
    </div>
    <div class="chart" data-c="br">
      <div class="chart-head"><h3>Bitrate</h3><span class="readout" id="ro-br"></span></div>
      <canvas id="c-br" aria-label="Bitrate over the last 60 seconds, with keyframes marked"></canvas>
      <div class="legend"><span><i style="background:var(--data)"></i>Mb/s</span><span><i style="background:var(--accent)"></i>Keyframe</span></div>
    </div>
    <div class="chart" data-c="fps">
      <div class="chart-head"><h3>Frame rate</h3><span class="readout" id="ro-fps"></span></div>
      <canvas id="c-fps" aria-label="Frames per second against the target"></canvas>
      <div class="legend"><span><i style="background:var(--data)"></i>Sent fps, over 1 s</span><span><i style="background:var(--muted);height:2px"></i>Target</span></div>
    </div>
  </div>`;
}

function bindCharts() {
  const f = $("#stats-follow");
  if (f) f.onchange = () => {
    statsFollow = f.checked; frozen = statsFollow ? null : stats.buckets.slice();
    const head = f.closest(".charts-head").querySelector(".muted");
    head.innerHTML = "Last 60 seconds" + (statsFollow ? "" : ' · <span class="paused">Paused. New data still arrives.</span>');
    drawAll();
  };
  $$(".chart").forEach(ch => {
    const c = ch.dataset.c, cv = ch.querySelector("canvas");
    // Pointer events cover mouse, touch and pen. With touch, a horizontal swipe slides over the
    // graph and a vertical swipe still scrolls the page (touch-action: pan-y in the CSS).
    const pick = e => {
      const r = cv.getBoundingClientRect(), g = geom(r.width, +cv.dataset.x0 || 38), n = view().length;
      if (!n) return;
      const i = n - 1 - Math.round((g.x1 - (e.clientX - r.left)) / g.step);
      hover[c] = Math.max(0, Math.min(n - 1, i));
      draw(c);
    };
    const clear = () => { hover[c] = null; draw(c); const tip = ch.querySelector(".tip"); if (tip) tip.remove(); };
    cv.onpointerdown = e => { if (e.pointerType !== "mouse") cv.setPointerCapture(e.pointerId); pick(e); };
    cv.onpointermove = e => { if (e.pointerType === "mouse" || cv.hasPointerCapture(e.pointerId)) pick(e); };
    cv.onpointerleave = e => { if (e.pointerType === "mouse") clear(); };
    // The browser took the gesture over to scroll the page.
    cv.onpointercancel = clear;
    clearChart[c] = clear;
  });
}

// A touch selection stays after the finger lifts, so the value can be read. A tap elsewhere ends it.
const clearChart = {};
document.addEventListener("pointerdown", e => {
  if (e.pointerType !== "mouse" && !e.target.closest(".chart canvas")) Object.values(clearChart).forEach(f => f());
});

function geom(w, x0 = 38) { const x1 = w - 6; return { x0, x1, step: (x1 - x0) / (MAX - 1) }; }
function niceMax(v, steps) { for (const s of steps) if (v <= s) return s; return Math.ceil(v / 10) * 10; }
function setupCanvas(cv) {
  const dpr = devicePixelRatio || 1, w = cv.clientWidth, h = cv.clientHeight;
  if (!w) return null;
  cv.width = Math.round(w * dpr); cv.height = Math.round(h * dpr);
  const ctx = cv.getContext("2d"); ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);
  return { ctx, w, h };
}
function axes(ctx, w, h, max, ticks, unit, g) {
  const y0 = h - 18, y1 = 6;
  ctx.font = "11px " + css("--font-mono"); ctx.fillStyle = css("--muted"); ctx.strokeStyle = css("--grid"); ctx.lineWidth = 1;
  // Make the left margin as wide as the widest label, so no label is cut off.
  g.x0 = Math.max(38, Math.ceil(Math.max(0, ...ticks.map(v => ctx.measureText(v + unit).width))) + 10);
  g.step = (g.x1 - g.x0) / (MAX - 1);
  ticks.forEach(v => {
    const y = Math.round(y0 - (v / max) * (y0 - y1)) + .5;
    ctx.beginPath(); ctx.moveTo(g.x0, y); ctx.lineTo(g.x1, y); ctx.stroke();
    ctx.textAlign = "right"; ctx.textBaseline = "middle"; ctx.fillText(v + unit, g.x0 - 6, y);
  });
  ctx.textAlign = "center"; ctx.textBaseline = "alphabetic";
  [[-60, 0], [-45, .25], [-30, .5], [-15, .75]].forEach(([s, f]) => ctx.fillText(s + " s", g.x0 + (g.x1 - g.x0) * f, h - 3));
  ctx.textAlign = "right"; ctx.fillText("now", g.x1, h - 3);
  ctx.canvas.dataset.x0 = g.x0;
  return { y0, y1, Y: v => y0 - (Math.min(v, max) / max) * (y0 - y1) };
}
const xOf = (i, g) => g.x1 - (view().length - 1 - i) * g.step;
function hoverLine(ctx, x, a) { ctx.strokeStyle = css("--muted"); ctx.setLineDash([3, 3]); ctx.beginPath(); ctx.moveTo(x + .5, a.y1); ctx.lineTo(x + .5, a.y0); ctx.stroke(); ctx.setLineDash([]); }
function path(ctx, B, g, f) { B.forEach((b, i) => { const x = xOf(i, g), y = f(b, i); i ? ctx.lineTo(x, y) : ctx.moveTo(x, y); }); }

function draw(c) {
  const cv = $("#c-" + c); if (!cv) return;
  const S = setupCanvas(cv); if (!S) return;
  const { ctx, w, h } = S, B = view() || [], g = geom(w), hi = hover[c];
  const ro = $("#ro-" + c);
  if (!B.length) { axes(ctx, w, h, 1, [], "", g); ro.textContent = "Waiting for frames…"; return; }
  const last = B[B.length - 1], sel = hi != null ? B[hi] : last;
  if (c === "lat") {
    const max = niceMax(Math.max(...B.map(b => b.slowest.total), 1), [2, 4, 6, 8, 12, 16, 20, 24, 32, 40, 60, 80, 100, 120, 160, 200]);
    const ticks = [0, max / 4, max / 2, max * 3 / 4, max].map(v => +v.toFixed(1));
    const a = axes(ctx, w, h, max, ticks, " ms", g);
    let base = B.map(() => 0);
    STAGES.forEach(([k]) => {
      const top = B.map((b, i) => base[i] + (b[k] || 0));
      ctx.beginPath();
      path(ctx, B, g, (b, i) => a.Y(top[i]));
      for (let i = B.length - 1; i >= 0; i--) ctx.lineTo(xOf(i, g), a.Y(base[i]));
      ctx.closePath(); ctx.fillStyle = css("--s-" + k); ctx.fill();
      base = top;
    });
    ctx.beginPath(); ctx.strokeStyle = css("--fg"); ctx.lineWidth = 1.25;
    path(ctx, B, g, b => a.Y(b.slowest.total)); ctx.stroke();
    if (hi != null) { hoverLine(ctx, xOf(hi, g), a); tipFor(cv, sel, xOf(hi, g)); }
    ro.innerHTML = `<b>${sel.total.toFixed(1)} ms</b> average · ${sel.slowest.total.toFixed(1)} ms slowest`;
  } else if (c === "br") {
    const max = niceMax(Math.max(...B.map(b => b.mbps), 1), [5, 10, 20, 40, 60, 80, 100, 120, 150, 200, 300, 500]);
    const a = axes(ctx, w, h, max, [0, max / 2, max].map(v => Math.round(v)), "", g);
    const line = new Path2D(); B.forEach((b, i) => { const x = xOf(i, g), y = a.Y(b.mbps); i ? line.lineTo(x, y) : line.moveTo(x, y); });
    ctx.beginPath(); path(ctx, B, g, b => a.Y(b.mbps));
    ctx.lineTo(xOf(B.length - 1, g), a.y0); ctx.lineTo(xOf(0, g), a.y0); ctx.closePath();
    ctx.globalAlpha = .18; ctx.fillStyle = css("--data"); ctx.fill(); ctx.globalAlpha = 1;
    ctx.strokeStyle = css("--data"); ctx.lineWidth = 1.5; ctx.stroke(line);
    ctx.fillStyle = css("--accent");
    B.forEach((b, i) => { if (b.key) { const x = Math.round(xOf(i, g)); ctx.fillRect(x - 1, a.y1, 2, 6); ctx.globalAlpha = .35; ctx.fillRect(x, a.y1 + 6, 1, a.y0 - a.y1 - 6); ctx.globalAlpha = 1; } });
    if (hi != null) hoverLine(ctx, xOf(hi, g), a);
    else { ctx.fillStyle = css("--data"); ctx.beginPath(); ctx.arc(xOf(B.length - 1, g), a.Y(last.mbps), 3, 0, 7); ctx.fill(); }
    ro.innerHTML = `<b>${sel.mbps.toFixed(1)} Mb/s</b>${sel.key ? " · keyframe" : ""}`;
  } else {
    const target = (stats.stream && stats.stream.fps) || (snap && snap.session && snap.session.fps) || 60;
    const max = niceMax(target * 1.15, [30, 70, 140, 280]);
    const a = axes(ctx, w, h, max, [0, Math.round(target / 2), target], "", g);
    ctx.strokeStyle = css("--muted"); ctx.setLineDash([4, 4]); ctx.lineWidth = 1;
    ctx.beginPath(); ctx.moveTo(g.x0, a.Y(target)); ctx.lineTo(g.x1, a.Y(target)); ctx.stroke(); ctx.setLineDash([]);
    ctx.beginPath(); ctx.strokeStyle = css("--data"); ctx.lineWidth = 1.5;
    path(ctx, B, g, b => a.Y(b.fps)); ctx.stroke();
    if (hi != null) hoverLine(ctx, xOf(hi, g), a);
    // The server measures each value over the last second.
    ro.innerHTML = `<b>${sel.fps.toFixed(0)} fps</b> of ${target}`;
  }
}

function tipFor(cv, b, x) {
  const ch = cv.closest(".chart"); let tip = ch.querySelector(".tip");
  if (!tip) { tip = document.createElement("div"); tip.className = "tip"; ch.appendChild(tip); }
  // Each point combines 250 ms of frames: the averages, and the slowest frame on its own.
  const f = b.slowest, ms = v => (v || 0).toFixed(2);
  tip.innerHTML = `<div class="tip-head"><span>ms</span><span>Average</span><span>Slowest</span></div>` +
    STAGES.slice().reverse().map(([k, l]) => `<div><span><i style="background:var(--s-${k})"></i>${l}</span><span>${ms(b[k])}</span><span>${ms(f[k])}</span></div>`).join("") +
    `<div class="tip-sum"><span>Total</span><span>${ms(b.total)}</span><span>${ms(f.total)}</span></div>` +
    `<div class="tip-note">Slowest frame: ${f.kb.toFixed(0)} kB${f.key ? ", keyframe" : ""}</div>`;
  const cw = ch.clientWidth, tw = tip.offsetWidth || 260;
  tip.style.left = Math.max(0, Math.min(cw - tw, x + (x > cw / 2 ? -tw - 12 : 12))) + "px";
  tip.style.top = (cv.offsetTop + 4) + "px";
}

export function drawAll() { if (!$("#page-home").hidden) ["lat", "br", "fps"].forEach(draw); }
addEventListener("resize", drawAll);
matchMedia("(prefers-color-scheme: dark)").addEventListener("change", drawAll);
new MutationObserver(drawAll).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
setInterval(() => { const d = $("#dur"); if (d && snap && snap.session) d.textContent = fmtDur(now() - snap.session.started); }, 1000);

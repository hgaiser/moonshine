// The Clients page: pairing requests and paired devices.
import { $, $$, esc, rel, colorOf, initials } from "./util.js";
import { snap, prev, confirming } from "./state.js";
import { act } from "./api.js";

const editing = new Set();
const showingPermissions = new Set();

// Apollo's permission bits, which Nightjar reads from /serverinfo, and Moonshine's own (1 << 29, 1 << 30).
const PERMISSIONS = [
  ["Watch and resume the stream", 1 << 25],
  ["Start and stop applications", 1 << 26],
  ["See the applications", 1 << 24],
  ["Keyboard", 1 << 12],
  ["Mouse", 1 << 11],
  ["Touch", 1 << 9],
  ["Pen", 1 << 10],
  ["Controllers", 1 << 8],
  ["Send its clipboard to this computer", 1 << 16],
  ["Read the clipboard of this computer", 1 << 17],
  ["Send files to this computer", 1 << 18],
  ["Take files from this computer", 1 << 19],
  ["Run the PC commands in the settings", 1 << 20],
  ["Approve other devices that ask to pair", 1 << 30],
  ["Control this computer: close any game, approve devices", 1 << 29],
];

function permissionsPanel(c) {
  return `<div class="confirm permissions" data-permissions>
    <form class="inline-edit" data-steam><label>Steam profile <input class="mono" value="${esc(c.steam_profile)}" placeholder="the application's own" list="steam-profiles"></label><button class="btn sm">Save</button></form>
    <datalist id="steam-profiles">${(snap.profiles || []).map(p => `<option value="${esc(p.name)}">`).join("")}</datalist>
    ${PERMISSIONS.map(([label, bit]) => `<label class="switch"><input type="checkbox" data-bit="${bit}" ${(c.permissions & bit) ? "checked" : ""}><span>${esc(label)}</span></label>`).join("")}
  </div>`;
}

// Nightjar's one-time PIN pairing: a PIN and a passphrase that work once, for 3 minutes, and a
// pairing link with a QR code for each address of this computer.
function oneTimePin(otp) {
  if (!otp) return `<div class="otp"><p class="empty-note">Pair Nightjar without typing a PIN here: make a one-time PIN, then type it in Nightjar or scan its code.</p>
    <div class="pair-actions"><button class="btn" data-otp-make>Make a one-time PIN</button></div></div>`;
  const left = Math.max(0, otp.expires - Math.floor(Date.now() / 1000));
  const codes = otp.links.map(l => `<figure class="otp-code">
      <div class="qr">${l.qr_svg}</div>
      <figcaption>${esc(l.address)} <button class="btn" data-otp-copy="${esc(l.link)}">Copy link</button></figcaption>
    </figure>`).join("");
  return `<div class="otp">
    <div class="pair-req"><span class="pill info">One-time PIN</span><span>PIN <strong>${esc(otp.pin)}</strong>, passphrase <strong>${esc(otp.passphrase)}</strong>. It works once, for ${Math.ceil(left / 60)} more minute${left > 60 ? "s" : ""}.</span></div>
    <p class="empty-note">In Nightjar, choose <strong>Pair with one-time PIN</strong> and type both, or scan a code. Anyone on your network with the link can pair until it is used.</p>
    <div class="otp-codes">${codes}</div>
    <div class="pair-actions"><button class="btn" data-otp-make>Make a new one</button> <button class="btn" data-otp-cancel>Stop it</button></div>
  </div>`;
}

export function renderPair() {
  const el = $("#pair-panel"), p = snap.pairing;
  const toggle = `<label class="switch"><input type="checkbox" id="allow-pair" ${p.enabled ? "checked" : ""}><span>Allow new devices</span></label>`;
  let body;
  if (!p.enabled) body = `<p class="empty-note">Pairing is off. Moonlight shows an error when a new device tries to pair. Paired devices still work.</p>`;
  else if (!p.requests.length) body = `<p class="empty-note">No device is asking to pair. In Moonlight, select <strong>${esc(snap.server.name)}</strong>. The PIN field shows here by itself.</p>`;
  else body = p.requests.map((r, n) => `
    <div class="req pair" data-req="${esc(r.id)}">
      <div style="display:grid;gap:12px">
        <div class="pair-req"><span class="pill info">Waiting</span><span>${r.name ? `<strong>${esc(r.name)}</strong>` : "A device"}${r.address ? ` at ${esc(r.address)}` : ""} asked to pair ${rel(r.since)}.</span></div>
        <form class="pin" autocomplete="off">
          ${[0, 1, 2, 3].map(i => `<input inputmode="numeric" maxlength="1" aria-label="PIN digit ${i + 1}" id="pin-${n}-${i}">`).join("")}
        </form>
      </div>
      <div class="pair-actions"><button class="btn primary" disabled data-pinok>Pair device</button><button class="btn" data-deny>Deny</button></div>
    </div>`).join("");
  el.innerHTML = `<div class="panel-head"><h2>Pair a new device</h2>${toggle}</div>${body}${p.enabled ? oneTimePin(p.one_time) : ""}`;
  $("#allow-pair").onchange = e => act("set_pairing", { enabled: e.target.checked });
  const make = $("[data-otp-make]", el); if (make) make.onclick = () => act("create_one_time_pin");
  const stop = $("[data-otp-cancel]", el); if (stop) stop.onclick = () => act("cancel_one_time_pin");
  $$("[data-otp-copy]", el).forEach(b => b.onclick = async () => {
    try { await navigator.clipboard.writeText(b.dataset.otpCopy); b.textContent = "Copied"; } catch { b.textContent = "Copy failed"; }
  });
  $$(".req", el).forEach(req => {
    const ins = $$(".pin input", req), ok = $("[data-pinok]", req);
    const val = () => ins.map(i => i.value).join("");
    $("[data-deny]", req).onclick = () => act("deny_pairing", { id: req.dataset.req });
    const submit = async () => { ok.disabled = true; const r = await act("submit_pin", { id: req.dataset.req, pin: val() }); if (!r.ok) ok.disabled = false; };
    ins.forEach((inp, i) => {
      inp.oninput = () => { inp.value = inp.value.replace(/\D/g, "").slice(-1); if (inp.value && ins[i + 1]) ins[i + 1].focus(); ok.disabled = val().length !== 4; };
      inp.onkeydown = e => { if (e.key === "Backspace" && !inp.value && ins[i - 1]) ins[i - 1].focus(); if (e.key === "Enter" && val().length === 4) { e.preventDefault(); submit(); } };
    });
    ins[0].addEventListener("paste", e => { const d = (e.clipboardData.getData("text") || "").replace(/\D/g, "").slice(0, 4); if (d) { e.preventDefault(); d.split("").forEach((c, i) => ins[i].value = c); ok.disabled = d.length !== 4; } });
    $(".pin", req).onsubmit = e => e.preventDefault();
    ok.onclick = submit;
  });
  const first = $(".pin input", el); if (first && document.activeElement === document.body) first.focus();
}

export function renderClients() {
  const list = snap.devices;
  $("#client-count").textContent = list.length + (list.length === 1 ? " device" : " devices");
  $("#client-list").innerHTML = list.length ? list.map(c => `
    <div class="row" data-fp="${esc(c.fingerprint)}">
      <div class="avatar" style="background:${colorOf(c.fingerprint)}">${esc(initials(c.name))}</div>
      <div class="row-main">
        ${editing.has(c.fingerprint) ? `<form class="inline-edit" data-rename><input value="${esc(c.name)}" placeholder="e.g. Living room TV" aria-label="Device name"><button class="btn sm primary">Save</button><button type="button" class="btn sm" data-cancel>Cancel</button></form>`
          : `<div class="row-title">${esc(c.name)}${c.streaming ? '<span class="pill ok">Streaming</span>' : ""}</div>`}
        <div class="row-sub">Paired ${rel(c.paired_at)} · Last seen ${rel(c.last_seen)} · <span class="mono">${esc(c.fingerprint.slice(0, 8))}</span></div>
      </div>
      <div class="row-actions">${editing.has(c.fingerprint) ? "" : `<button class="btn sm" data-edit>Rename</button><button class="btn sm" data-perms aria-expanded="${showingPermissions.has(c.fingerprint)}">Settings</button><button class="btn sm danger" data-unpair>Unpair</button>`}</div>
      ${showingPermissions.has(c.fingerprint) ? permissionsPanel(c) : ""}
      ${confirming.has(c.fingerprint) ? `<div class="confirm"><span>Unpair ${esc(c.name)}? It must pair again with a new PIN to stream.${c.streaming ? " Its stream stops." : ""}</span><button class="btn sm" data-keep>Keep</button><button class="btn sm danger solid" data-yes>Unpair</button></div>` : ""}
    </div>`).join("") : `<p class="empty-note">No devices are paired yet.</p>`;
  $$("#client-list .row").forEach(row => {
    const fp = row.dataset.fp, b = s => $(s, row);
    if (b("[data-edit]")) b("[data-edit]").onclick = () => { editing.add(fp); renderClients(); const i = $(`[data-fp="${fp}"] input`); i.focus(); i.select(); };
    if (b("[data-cancel]")) b("[data-cancel]").onclick = () => { editing.delete(fp); renderClients(); };
    if (b("[data-rename]")) b("[data-rename]").onsubmit = async e => { e.preventDefault(); const r = await act("rename_device", { fingerprint: fp, name: b("input").value }); if (r.ok) { editing.delete(fp); prev.devices = null; } };
    if (b("[data-perms]")) b("[data-perms]").onclick = () => { if (!showingPermissions.delete(fp)) showingPermissions.add(fp); renderClients(); };
    $$("[data-bit]", row).forEach(box => box.onchange = async () => {
      const mask = $$("[data-bit]", row).reduce((m, b) => b.checked ? m | Number(b.dataset.bit) : m, 0);
      const r = await act("set_permissions", { fingerprint: fp, permissions: mask });
      if (r.ok) prev.devices = null; else box.checked = !box.checked;
    });
    if (b("[data-steam]")) b("[data-steam]").onsubmit = async e => {
      e.preventDefault();
      const r = await act("set_steam_profile", { fingerprint: fp, profile: $("input", e.target).value });
      if (r.ok) prev.devices = null;
    };
    if (b("[data-unpair]")) b("[data-unpair]").onclick = () => { confirming.add(fp); renderClients(); };
    if (b("[data-keep]")) b("[data-keep]").onclick = () => { confirming.delete(fp); renderClients(); };
    if (b("[data-yes]")) b("[data-yes]").onclick = async () => { confirming.delete(fp); await act("unpair_device", { fingerprint: fp }); };
  });
}

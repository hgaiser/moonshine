// The Clients page: pairing requests and paired devices.
import { $, $$, esc, rel, colorOf, initials } from "./util.js";
import { snap, prev, confirming } from "./state.js";
import { act } from "./api.js";

const editing = new Set();

export function renderPair() {
  const el = $("#pair-panel"), p = snap.pairing;
  const toggle = `<label class="switch"><input type="checkbox" id="allow-pair" ${p.enabled ? "checked" : ""}><span>Allow new devices</span></label>`;
  let body;
  if (!p.enabled) body = `<p class="empty-note">Pairing is off. Moonlight shows an error when a new device tries to pair. Paired devices still work.</p>`;
  else if (!p.requests.length) body = `<p class="empty-note">No device is asking to pair. In Moonlight, select <strong>${esc(snap.server.name)}</strong>. The PIN field shows here by itself.</p>`;
  else body = p.requests.map((r, n) => `
    <div class="req pair" data-req="${esc(r.id)}">
      <div style="display:grid;gap:12px">
        <div class="pair-req"><span class="pill info">Waiting</span><span>A device asked to pair ${rel(r.since)}.</span></div>
        <form class="pin" autocomplete="off">
          ${[0, 1, 2, 3].map(i => `<input inputmode="numeric" maxlength="1" aria-label="PIN digit ${i + 1}" id="pin-${n}-${i}">`).join("")}
        </form>
      </div>
      <div class="pair-actions"><button class="btn primary" disabled data-pinok>Pair device</button></div>
    </div>`).join("");
  el.innerHTML = `<div class="panel-head"><h2>Pair a new device</h2>${toggle}</div>${body}`;
  $("#allow-pair").onchange = e => act("set_pairing", { enabled: e.target.checked });
  $$(".req", el).forEach(req => {
    const ins = $$(".pin input", req), ok = $("[data-pinok]", req);
    const val = () => ins.map(i => i.value).join("");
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
      <div class="row-actions">${editing.has(c.fingerprint) ? "" : `<label class="switch" title="Smooth video packet bursts for links with small buffers (such as USB Ethernet adapters or 100 Mb/s ports)."><input type="checkbox" data-pacing ${c.packet_pacing ? "checked" : ""} aria-label="Packet pacing for ${esc(c.name)}"><span>Packet pacing</span></label><button class="btn sm" data-edit>Rename</button><button class="btn sm danger" data-unpair>Unpair</button>`}</div>
      ${confirming.has(c.fingerprint) ? `<div class="confirm"><span>Unpair ${esc(c.name)}? It must pair again with a new PIN to stream.${c.streaming ? " Its stream stops." : ""}</span><button class="btn sm" data-keep>Keep</button><button class="btn sm danger solid" data-yes>Unpair</button></div>` : ""}
    </div>`).join("") : `<p class="empty-note">No devices are paired yet.</p>`;
  $$("#client-list .row").forEach(row => {
    const fp = row.dataset.fp, b = s => $(s, row);
    if (b("[data-pacing]")) b("[data-pacing]").onchange = async e => { const inp = e.target; inp.disabled = true; const r = await act("set_device_packet_pacing", { fingerprint: fp, enabled: inp.checked }); inp.disabled = false; if (!r.ok) inp.checked = !inp.checked; };
    if (b("[data-edit]")) b("[data-edit]").onclick = () => { editing.add(fp); renderClients(); const i = $(`[data-fp="${fp}"] input`); i.focus(); i.select(); };
    if (b("[data-cancel]")) b("[data-cancel]").onclick = () => { editing.delete(fp); renderClients(); };
    if (b("[data-rename]")) b("[data-rename]").onsubmit = async e => { e.preventDefault(); const r = await act("rename_device", { fingerprint: fp, name: b("input").value }); if (r.ok) { editing.delete(fp); prev.devices = null; } };
    if (b("[data-unpair]")) b("[data-unpair]").onclick = () => { confirming.add(fp); renderClients(); };
    if (b("[data-keep]")) b("[data-keep]").onclick = () => { confirming.delete(fp); renderClients(); };
    if (b("[data-yes]")) b("[data-yes]").onclick = async () => { confirming.delete(fp); await act("unpair_device", { fingerprint: fp }); };
  });
}

// The Settings page: a draft of the settings that the user edits, the save bar and the restart banner.
import { $, $$, esc, same, toast } from "./util.js";
import { snap } from "./state.js";
import { act, setLive } from "./api.js";
import { setNavCounts } from "./notifications.js";

const EFFECT = { now: "Applies now", next: "Next stream", restart: "Needs restart" };
let saved = {}, draft = {};
/** The keys of the settings with unsaved changes. */
export const changed = () => Object.keys(draft).filter(k => !same(draft[k], saved[k]));
const isLoopback = c => /^127\.|^::1(\/|$)/.test(c);

export function syncSettings() {
  const fresh = Object.fromEntries(snap.settings.map(s => [s.key, s.value]));
  const dirty = changed();
  saved = fresh;
  // Keep what the user is editing; take the saved values for everything else.
  const next = structuredClone(fresh);
  dirty.forEach(k => { if (k in draft) next[k] = draft[k]; });
  draft = next;
  keepOpen(renderSettings);
}

function control(s) {
  const v = draft[s.key], id = "s-" + s.key;
  if (s.kind === "bool") return `<label class="switch"><input type="checkbox" id="${id}" ${v ? "checked" : ""} ${s.read_only ? "disabled" : ""} aria-label="${esc(s.label)}"><span>${v ? "On" : "Off"}</span></label>`;
  if (s.kind === "range") return `<div style="display:grid;gap:2px;width:100%"><div class="range"><input type="range" id="${id}" min="${s.min ?? 0}" max="${s.max ?? 100}" step="5" value="${v}" aria-label="${esc(s.label)}" aria-valuetext="${v} percent"><output for="${id}" id="o-${s.key}">${v}${esc(s.unit || "")}</output></div>
    <div class="range-scale" aria-hidden="true"><span>${s.min ?? 0}${esc(s.unit || "")}</span><span>${Math.round(((s.min ?? 0) + (s.max ?? 100)) / 2)}${esc(s.unit || "")}</span><span>${s.max ?? 100}${esc(s.unit || "")}</span></div></div>`;
  if (s.kind === "choice") return `<select id="${id}" aria-label="${esc(s.label)}">${(s.options || []).map(o => `<option value="${esc(o.value)}" ${o.value === v ? "selected" : ""}>${esc(o.label)}</option>`).join("")}</select>`;
  if (s.kind === "list") return `<div class="chips">${(v || []).map((c, n) => `<span class="chip">${esc(c)}<button type="button" data-rm="${s.key}" data-n="${n}" aria-label="Remove ${esc(c)}">×</button></span>`).join("")}
    <form class="chip-add" data-add="${s.key}"><input placeholder="192.168.1.0/24" aria-label="Add address range"><button class="btn sm">Add</button></form></div>`;
  if (s.kind === "secret") return `<input type="password" id="${id}" value="${esc(v)}" autocomplete="off" spellcheck="false" placeholder="${esc(s.placeholder || "")}" aria-label="${esc(s.label)}">`;
  return `<div style="display:flex;gap:8px;align-items:center;width:100%"><input type="${s.kind === "number" ? "number" : "text"}" id="${id}" value="${esc(v)}" ${s.min != null ? `min="${s.min}"` : ""} ${s.max != null ? `max="${s.max}"` : ""} placeholder="${esc(s.placeholder || "")}" aria-label="${esc(s.label)}">${s.unit ? `<span class="muted">${esc(s.unit)}</span>` : ""}</div>`;
}

/** What the embedded Tailscale node does now, shown above its settings. */
function tailscaleStatus() {
  const t = snap.server.tailscale || { state: "off" };
  const where = [t.hostname, t.address].filter(Boolean).map(esc).join(" · ");
  switch (t.state) {
    case "running": return `<div class="note info" style="margin-bottom:8px">On the tailnet${t.tailnet ? ` ${esc(t.tailnet)}` : ""}: ${where}. Add this computer in Moonlight by that address.</div>`;
    case "login": {
      const url = /^https?:\/\//.test(t.login_url || "") ? t.login_url : "";
      const link = url ? `<a href="${esc(url)}" target="_blank" rel="noopener noreferrer">Add Moonshine to your tailnet</a>` : "Open the login link in the log";
      return `<div class="note warn" style="margin-bottom:8px">Waiting for a login. ${link}; it connects without a restart.</div>`;
    }
    case "starting": return `<div class="note info" style="margin-bottom:8px">Connecting to the control server…</div>`;
    case "failed": return `<div class="note warn" style="margin-bottom:8px">Tailscale failed, so Moonshine listens on the LAN only: ${esc(t.error || "")}</div>`;
    case "unsupported": return `<div class="note warn" style="margin-bottom:8px">This build of Moonshine has no Tailscale support (build it with <code>--features tailscale</code>).</div>`;
    default: return "";
  }
}

function renderSettings() {
  if (!snap) return;
  const groups = [];
  snap.settings.forEach(s => { let g = groups.find(x => x.name === s.group); if (!g) groups.push(g = { name: s.group, adv: s.advanced, items: [] }); g.items.push(s); });
  $("#settings").innerHTML = groups.map(g => {
    const body = g.items.map(s => `
      <div class="setting${same(draft[s.key], saved[s.key]) ? "" : " changed"}">
        <div class="lbl"><strong>${esc(s.label)} <span class="effect ${s.effect}">${EFFECT[s.effect]}</span></strong><span>${esc(s.help)}</span>
          ${s.key === "ui_allowed_networks" && (draft.ui_allowed_networks || []).some(c => !isLoopback(c)) ? `<div class="note warn" style="margin-top:6px">Anyone in these ranges can change settings and add applications. Applications run commands as you.</div>` : ""}
        </div>
        <div class="ctl">${control(s)}</div>
      </div>`).join("");
    const id = "adv-" + g.name.replace(/\W/g, "");
    const intro = g.name === "Tailscale" ? tailscaleStatus() : "";
    return g.adv ? `<details class="panel adv" id="${id}"><summary><h2>${esc(g.name)}</h2></summary>${body}</details>` : `<div class="panel"><h2>${esc(g.name)}</h2>${intro}${body}</div>`;
  }).join("");
  snap.settings.forEach(s => {
    const el = $("#s-" + s.key); if (!el) return;
    el.oninput = el.onchange = () => {
      draft[s.key] = s.kind === "bool" ? el.checked : (s.kind === "number" || s.kind === "range") ? (el.value === "" ? "" : Number(el.value)) : el.value;
      if (s.kind === "bool") el.nextElementSibling.textContent = el.checked ? "On" : "Off";
      if (s.kind === "range") { $("#o-" + s.key).textContent = el.value + (s.unit || ""); el.setAttribute("aria-valuetext", el.value + " percent"); }
      el.closest(".setting").classList.toggle("changed", !same(draft[s.key], saved[s.key]));
      updateSavebar();
    };
  });
  $$("[data-rm]").forEach(b => b.onclick = () => { draft[b.dataset.rm] = draft[b.dataset.rm].filter((_, i) => i !== +b.dataset.n); keepOpen(renderSettings); });
  $$("[data-add]").forEach(f => f.onsubmit = e => {
    e.preventDefault(); const v = $("input", f).value.trim();
    if (!/^[0-9a-fA-F:.]+(\/\d{1,3})?$/.test(v)) { toast("Type a range such as 192.168.1.0/24."); return; }
    draft[f.dataset.add] = [...(draft[f.dataset.add] || []), v]; keepOpen(renderSettings);
  });
  updateSavebar();
}
function keepOpen(fn) { const open = $$("details.adv[open]").map(d => d.id); fn(); open.forEach(id => { const d = $("#" + id); if (d) d.open = true; }); }
function updateSavebar() {
  const c = changed();
  $("#savebar").hidden = !c.length;
  $("#savebar-text").textContent = `${c.length} unsaved change${c.length === 1 ? "" : "s"}`;
  setNavCounts();
}
$("#discard").onclick = () => { draft = structuredClone(saved); keepOpen(renderSettings); };
$("#save").onclick = async () => {
  const values = Object.fromEntries(changed().map(k => [k, draft[k]]));
  $("#save").disabled = true;
  const r = await act("save_settings", { values });
  $("#save").disabled = false;
  if (r.ok) { Object.assign(saved, structuredClone(values)); keepOpen(renderSettings); }
};

export function renderRestart() {
  const r = snap.restart_needed;
  $("#restart-slot").innerHTML = r.length ? `<div class="note warn restart-banner"><span>Restart Moonshine to apply: ${r.map(esc).join(", ")}.${snap.session ? " The stream that runs now stops." : ""}</span><button class="btn sm primary" id="restart">Restart now</button></div>` : "";
  const b = $("#restart");
  if (b) b.onclick = async () => { b.disabled = true; b.textContent = "Restarting…"; if ((await act("restart")).ok) setLive(false, "Restarting…"); else { b.disabled = false; b.textContent = "Restart now"; } };
}

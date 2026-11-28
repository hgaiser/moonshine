// The bell and the counts in the page menu.
// Conditions stay until they are resolved; events happened once and live while the page is open.
import { $, $$, esc, now, rel } from "./util.js";
import { snap } from "./state.js";
import { changed } from "./settings.js";

const events = [];
const seen = new Set();

function notify(sev, text) { events.unshift({ id: Math.random(), sev, text, ts: now(), read: false }); if (events.length > 50) events.pop(); renderBell(); }

/** Adds an event for each change between two snapshots that the user wants to know about. */
export function diffEvents(a, b) {
  if (!a.session && b.session) notify("ok", `${b.session.device || "A device"} started ${b.session.application}.`);
  if (a.session && !b.session) notify("plain", `The stream of ${a.session.application} ended.`);
  const known = new Set(a.devices.map(d => d.fingerprint));
  b.devices.filter(d => !known.has(d.fingerprint)).forEach(d => notify("ok", `${d.name} is paired. Give it a name on the Clients page.`));
  const before = new Map(a.scanners.map(s => [s.index + s.form.kind, s.applications.length]));
  b.scanners.forEach(s => { const n = before.get(s.index + s.form.kind); if (n != null && s.applications.length > n) { const k = b.scanner_kinds.find(k => k.kind === s.form.kind); notify("ok", `${k ? k.name : s.form.kind} scanner found ${s.applications.length - n} new app${s.applications.length - n === 1 ? "" : "s"}.`); } });
}
function conditions() {
  if (!snap) return [];
  const out = [];
  if (snap.pairing.enabled) snap.pairing.requests.forEach(r => out.push({ key: "pair:" + r.id + r.since, sev: "info", title: "A device asks to pair", text: "Type the PIN that Moonlight shows.", link: ["Type the PIN", "#clients"] }));
  (snap.health.checks || []).filter(c => c.status !== "ok").forEach(c => out.push({ key: "health:" + c.name + c.message, sev: "warn", title: c.name, text: c.message, link: ["View on Home", "#home"] }));
  if (snap.restart_needed.length) out.push({ key: "restart:" + snap.restart_needed.join(), sev: "warn", title: "Restart needed", text: "Saved settings take effect after a restart.", link: ["Open Settings", "#config"] });
  return out;
}
function renderBell() {
  const cs = conditions();
  const unread = cs.filter(c => !seen.has(c.key)).length + events.filter(e => !e.read).length;
  const bc = $("#bell-count"); bc.textContent = unread; bc.hidden = !unread;
  $("#bell").setAttribute("aria-label", unread ? `Notifications, ${unread} unread` : "Notifications");
  const panel = $("#notif"); if (panel.hidden) return;
  panel.innerHTML = `<div class="notif-head"><h2>Notifications</h2><button class="btn sm ghost" id="mark-read" ${unread ? "" : "disabled"}>Mark all as read</button></div>
    ${cs.map(c => `<div class="nitem${seen.has(c.key) ? "" : " unread"}"><span class="dot ${c.sev}"></span><div><strong>${esc(c.title)}</strong><p>${esc(c.text)}</p>
      <div class="meta"><a href="${c.link[1]}" data-go>${esc(c.link[0])}</a><span>Until resolved</span></div></div></div>`).join("")}
    ${events.map(e => `<div class="nitem${e.read ? "" : " unread"}"><span class="dot ${e.sev}"></span><div><p style="color:var(--fg)">${esc(e.text)}</p><div class="meta"><span>${rel(e.ts)}</span></div></div></div>`).join("")}
    ${!cs.length && !events.length ? `<p class="muted" style="padding:14px;margin:0">Nothing new.</p>` : ""}`;
  $("#mark-read").onclick = () => { cs.forEach(c => seen.add(c.key)); events.forEach(e => e.read = true); renderBell(); };
  $$("[data-go]", panel).forEach(a => a.onclick = () => toggleBell(false));
}
export function toggleBell(open) { const p = $("#notif"); p.hidden = !open; $("#bell").setAttribute("aria-expanded", open); if (open) renderBell(); }
$("#bell").onclick = e => { e.stopPropagation(); toggleBell($("#notif").hidden); };
document.addEventListener("click", e => { if (!$("#notif").hidden && !e.target.closest("#notif")) toggleBell(false); });
document.addEventListener("keydown", e => { if (e.key === "Escape" && !$("#notif").hidden) { toggleBell(false); $("#bell").focus(); } });

export function setNavCounts() {
  if (!snap) return;
  const w = (snap.health.checks || []).filter(c => c.status !== "ok").length, nh = $("#nav-health"); nh.textContent = w; nh.hidden = !w;
  const p = snap.pairing.enabled ? snap.pairing.requests.length : 0, np = $("#nav-pair"); np.textContent = p; np.hidden = !p;
  const u = changed().length, nu = $("#nav-unsaved"); nu.textContent = u; nu.hidden = !u;
  renderBell();
}

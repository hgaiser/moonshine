// The Health and Server panels on Home.
import { $, esc, rel } from "./util.js";
import { snap } from "./state.js";
import { act } from "./api.js";

export function renderHealth() {
  const h = snap.health, checks = h.checks || [];
  const count = s => checks.filter(c => c.status === s).length;
  const ok = count("ok"), warn = count("warn"), fail = count("fail");
  $("#health-sum").innerHTML = checks.length
    ? `<span class="pill ok">${ok} passed</span>` + (warn ? `<span class="pill warn">${warn} warning${warn > 1 ? "s" : ""}</span>` : "") + (fail ? `<span class="pill bad">${fail} failed</span>` : "") +
      `<span class="pill plain">${h.running ? "Checking…" : "Checked " + rel(h.checked_at)}</span>`
    : `<span class="pill plain">${h.running ? "Checking…" : "Not checked yet"}</span>`;
  const order = { fail: 0, warn: 1, ok: 2 };
  $("#health").innerHTML = checks.length ? checks.slice().sort((a, b) => order[a.status] - order[b.status]).map(c => `
    <div class="check">
      <span class="mark ${c.status === "fail" ? "warn" : c.status}" style="${c.status === "fail" ? "color:var(--bad)" : ""}">${c.status === "ok" ? "✓" : "!"}</span>
      <div><strong>${esc(c.name)}</strong><p>${esc(c.message)}</p></div><span></span>
    </div>`).join("") : `<p class="empty-note">Moonshine started with --no-health-check. Select Check again to run the checks.</p>`;
  $("#recheck").disabled = h.running;
  $("#recheck").textContent = h.running ? "Checking…" : "Check again";
}
$("#recheck").onclick = () => act("run_health_check");

export function renderServer() {
  const s = snap.server;
  $("#server-facts").innerHTML = [
    ["GPU", s.gpu || "Unknown"],
    ["Encoders", s.codecs.join(" · ") || "None found"],
    ["HDR", s.hdr ? "Supported" : "Off"],
    ["Version", s.version],
    ["Config", s.config_path]
  ].map(([k, v]) => `<div><span class="muted">${k}</span><span>${esc(v)}</span></div>`).join("");
}

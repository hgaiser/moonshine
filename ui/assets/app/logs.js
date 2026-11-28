// The Logs page: the latest log lines from the server, with a level filter and a search.
import { $, $$, esc } from "./util.js";

const LEVELS = ["ERROR", "WARN", "INFO", "DEBUG", "TRACE"];
let minLevel = "INFO", logs = [], logsDirty = true, force = false;

export function addLogs(lines) {
  logs.push(...lines); if (logs.length > 2000) logs.splice(0, logs.length - 2000);
  logsDirty = true;
  if (!$("#page-logs").hidden) renderLogs();
}
const fmtTs = ms => new Date(ms).toLocaleTimeString([], { hour12: false });
export function renderLogs() {
  if (!logsDirty && !force) return;
  logsDirty = false; force = false;
  const q = $("#log-search").value.trim().toLowerCase(), max = LEVELS.indexOf(minLevel);
  const rows = logs.filter(x => LEVELS.indexOf(x.level) <= max && (!q || (x.target + " " + x.message).toLowerCase().includes(q))).slice(-1000);
  $("#log").innerHTML = rows.map(x => `<tr><td class="muted num">${fmtTs(x.time)}</td><td class="lv ${x.level}">${x.level}</td><td class="tgt">${esc(x.target)}</td><td class="msg">${esc(x.message)}</td></tr>`).join("") ||
    `<tr><td class="msg muted" style="padding:12px">No messages match this filter.</td></tr>`;
  if ($("#log-follow").checked) { const b = $("#log-box"); b.scrollTop = b.scrollHeight; }
}
$("#log-search").oninput = () => { force = true; renderLogs(); };
$$("#log-level button").forEach(b => b.onclick = () => { minLevel = b.dataset.l; $$("#log-level button").forEach(x => x.setAttribute("aria-pressed", x === b)); force = true; renderLogs(); });

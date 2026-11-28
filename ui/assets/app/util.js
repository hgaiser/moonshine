// Small helpers that the other modules share: DOM lookup, escaping, formatting and toasts.

export const $ = (s, r = document) => r.querySelector(s);
export const $$ = (s, r = document) => [...r.querySelectorAll(s)];
export const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
export const css = n => getComputedStyle(document.documentElement).getPropertyValue(n).trim();
export const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
export const now = () => Date.now() / 1000;

export function toast(msg, ms = 4200) {
  const t = document.createElement("div");
  t.className = "toast"; t.textContent = msg;
  $("#toasts").appendChild(t);
  setTimeout(() => t.remove(), ms);
}

/* ---------- Formatting ---------- */
export const fmtBytes = n => { if (n == null) return "size not measured yet"; const u = ["B", "KB", "MB", "GB", "TB"]; let i = 0; while (n >= 1000 && i < u.length - 1) { n /= 1000; i++; } return (i ? n.toFixed(n < 10 ? 1 : 0) : n) + " " + u[i]; };
export const fmtDur = s => { s = Math.max(0, Math.floor(s)); const h = Math.floor(s / 3600), m = Math.floor(s / 60) % 60, x = s % 60; return (h ? h + ":" : "") + String(m).padStart(2, "0") + ":" + String(x).padStart(2, "0"); };
export const rel = ts => { if (!ts) return "never"; const s = now() - ts; return s < 60 ? "just now" : s < 3600 ? Math.floor(s / 60) + " min ago" : s < 86400 ? Math.floor(s / 3600) + " h ago" : Math.floor(s / 86400) + " d ago"; };
export const uptime = ts => { const s = now() - ts; const d = Math.floor(s / 86400), h = Math.floor(s / 3600) % 24, m = Math.floor(s / 60) % 60; return d ? `${d} d ${h} h` : h ? `${h} h ${m} min` : `${m} min`; };
export const channels = n => ({ 2: "Stereo", 6: "5.1 surround", 8: "7.1 surround" }[n] || n + " channels");

/* ---------- Avatars ---------- */
const COLORS = ["#5b4cb4", "#1f9aa5", "#a26d1d", "#7465cc", "#2e5f8a", "#8f2a2a", "#3f7d3a", "#b8a21a"];
export const colorOf = s => { let h = 0; for (const c of String(s)) h = (h * 31 + c.charCodeAt(0)) >>> 0; return COLORS[h % COLORS.length]; };
export function initials(t) { return String(t).split(/\s+/).filter(w => w && /[A-Za-z0-9]/.test(w[0])).slice(0, 2).map(w => w[0]).join("").toUpperCase() || "?"; }

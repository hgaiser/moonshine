// The Applications page: own applications, scanners, profiles, and the sheets that edit them.
import { $, $$, esc, rel, fmtBytes, colorOf, initials } from "./util.js";
import { snap, confirming } from "./state.js";
import { act } from "./api.js";

const openScanners = new Set();
let scannersSeen = false;

/// A button that streams the application to this browser, when browser streaming is on and
/// Moonlight lists the application (a hidden one is not in the library).
function playButton(title) {
  if (snap.server?.browser_streaming === false) return "";
  const app = (snap.library || []).find(a => a.title === title);
  return app ? `<a class="btn sm" href="/play?app=${encodeURIComponent(app.id)}">Play</a>` : "";
}
function appRow(title, sub, hidden, actions) {
  return `<div class="row${hidden ? " dim" : ""}">
      <div class="avatar" style="background:${colorOf(title)}">${esc(initials(title))}</div>
      <div class="row-main">
        <div class="row-title">${esc(title)}${hidden ? '<span class="pill plain">Hidden</span>' : ""}</div>
        ${sub ? `<div class="row-sub mono">${esc(sub)}</div>` : ""}
      </div>
      <div class="row-actions">${actions}</div>
    </div>`;
}
export function renderApps() {
  if (!snap) return;
  if (!scannersSeen) { snap.scanners.forEach(s => openScanners.add(s.index)); scannersSeen = true; }
  const q = $("#app-search").value.trim().toLowerCase(), showHidden = $("#show-hidden").checked;
  const hiddenN = snap.scanners.reduce((n, s) => n + s.applications.filter(a => a.hidden).length, 0);
  $("#show-hidden-lbl").textContent = `Show hidden (${hiddenN})`;
  const match = t => !q || t.toLowerCase().includes(q);
  const kinds = Object.fromEntries(snap.scanner_kinds.map(k => [k.kind, k]));
  const own = snap.applications.filter(a => match(a.form.title)).sort((a, b) => a.form.title.localeCompare(b.form.title, undefined, { sensitivity: "base" }));
  let html = `<div class="panel">
      <div class="panel-head"><div><h2>Your applications</h2><p class="muted" style="margin:2px 0 0;font-size:13px">Saved in config.toml.</p></div><button class="btn primary sm" id="add-app">Add application</button></div>
      <div class="list">${own.length ? own.map(a => appRow(a.form.title, a.form.command, false, `${playButton(a.form.title)}<button class="btn sm" data-editapp="${a.index}">Edit</button>`)).join("") : `<p class="empty-note">${q ? "No applications match the search." : "No applications yet."}</p>`}</div>
    </div>
    <div class="section-head">
      <div><h2 class="sec">Scanners</h2><p class="muted" style="margin:2px 0 0">Scanners add apps by themselves and update the list when you install or remove something.${snap.scanned_at ? " Last scan " + rel(snap.scanned_at) + "." : ""}</p></div>
      <button class="btn sm" id="add-scanner">Add scanner</button>
    </div>`;
  html += snap.scanners.length ? snap.scanners.map(s => {
    const K = kinds[s.form.kind] || { name: s.form.kind };
    const list = s.applications.filter(a => (showHidden || !a.hidden) && match(a.title));
    const hid = s.applications.filter(a => a.hidden).length;
    return `<details class="panel scanner" data-scanner="${s.index}"${openScanners.has(s.index) ? " open" : ""}>
      <summary>
        <div class="scanner-id"><span class="src">${esc(K.name)}</span><span class="mono muted scanner-path">${esc(s.form.path.split("\n").join(" · "))}</span></div>
        <div class="scanner-meta"><span class="muted num">${s.applications.length} apps${hid ? ` · ${hid} hidden` : ""}</span>
          <button class="btn sm ghost" data-editscanner="${s.index}">Edit</button></div>
      </summary>
      <div class="list">${list.length ? list.map(a => appRow(a.title, "", a.hidden, `${playButton(a.title)}<button class="btn sm ghost" data-hide="${esc(a.title)}" data-hidden="${a.hidden}">${a.hidden ? "Show" : "Hide"}</button>`)).join("")
        : `<p class="empty-note">${q ? "No apps match the search." : "This scanner found no apps."}</p>`}</div>
    </details>`;
  }).join("") : `<p class="empty-note">No scanners. Add one to list your Steam games or desktop apps.</p>`;
  html += renderProfiles();
  $("#app-list").innerHTML = html;
  bindProfiles();
  $$("[data-hide]").forEach(b => b.onclick = () => act("set_hidden", { title: b.dataset.hide, hidden: b.dataset.hidden !== "true" }));
  $$("[data-editapp]").forEach(b => b.onclick = () => openAppSheet(snap.applications.find(a => a.index == b.dataset.editapp)));
  $$("[data-editscanner]").forEach(b => b.onclick = e => { e.preventDefault(); openScannerSheet(snap.scanners.find(s => s.index == b.dataset.editscanner)); });
  $$("details.scanner").forEach(d => d.ontoggle = () => { const id = +d.dataset.scanner; d.open ? openScanners.add(id) : openScanners.delete(id); });
  $("#add-app").onclick = () => openAppSheet(null);
  $("#add-scanner").onclick = () => openScannerSheet(null);
}
/* A profile is a home folder of its own for applications in the sandbox. */
function renderProfiles() {
  const list = snap.profiles || [];
  if (!list.length) return "";
  return `<div class="section-head"><div><h2 class="sec">Profiles</h2><p class="muted" style="margin:2px 0 0">A profile is a home folder of its own, so for example Steam in the stream can use another account than Steam on the desktop.</p></div></div>
    <div class="panel"><div class="list">${list.map(p => {
      const key = "profile:" + p.name;
      const used = p.used_by.length ? "Used by " + p.used_by.join(", ") : "Not used by any application";
      const size = p.exists ? fmtBytes(p.size) : "Created at its first launch";
      return `<div class="row" data-profile="${esc(p.name)}">
        <div class="avatar" style="background:${colorOf(p.name)}">${esc(initials(p.name))}</div>
        <div class="row-main">
          <div class="row-title">${esc(p.name)}${p.in_use ? '<span class="pill ok">Streaming</span>' : ""}</div>
          <div class="row-sub">${esc(size)} · ${esc(used)} · <span class="mono">${esc(p.path)}</span></div>
        </div>
        <div class="row-actions">${p.exists ? `<button class="btn sm danger" data-delprofile ${p.in_use ? 'disabled title="Stop the stream first"' : ""}>Delete</button>` : ""}</div>
        ${confirming.has(key) ? `<div class="confirm"><span>Delete the profile ${esc(p.name)} and all its files (${esc(fmtBytes(p.size))})? This removes its logins, its settings, its installed games, and saved games that are not in the cloud.</span><button class="btn sm" data-keep>Keep</button><button class="btn sm danger solid" data-yes>Delete</button></div>` : ""}
      </div>`;
    }).join("")}</div></div>`;
}
function bindProfiles() {
  $$("[data-profile]").forEach(row => {
    const name = row.dataset.profile, key = "profile:" + name, b = s => $(s, row);
    if (b("[data-delprofile]")) b("[data-delprofile]").onclick = () => { confirming.add(key); renderApps(); };
    if (b("[data-keep]")) b("[data-keep]").onclick = () => { confirming.delete(key); renderApps(); };
    if (b("[data-yes]")) b("[data-yes]").onclick = async () => { confirming.delete(key); await act("delete_profile", { name }); };
  });
}
$("#app-search").oninput = renderApps;
$("#show-hidden").onchange = renderApps;

/* ---------- Sheets ---------- */
function sheet(html, onReady) {
  const root = $("#modal-root");
  root.innerHTML = `<div class="overlay" id="ov">${html}</div>`;
  const close = () => { root.innerHTML = ""; };
  $("#ov").onclick = e => { if (e.target.id === "ov") close(); };
  root.onkeydown = e => { if (e.key === "Escape") close(); };
  onReady(close);
}
const moreOptions = (f, extra = "") => `<details class="adv"${f.pre_command || f.post_command || f.env || f.steam_integration || f.host_gamepads || f.profile ? " open" : ""}><summary><strong>More options</strong></summary>
      <div style="display:grid;gap:12px">
        ${extra}
        <div class="field"><label for="f-pre">Before launch</label><textarea id="f-pre" placeholder="e.g. systemctl --user start obs-replay">${esc(f.pre_command)}</textarea><span class="help">One command for each line.</span></div>
        <div class="field"><label for="f-post">After exit</label><textarea id="f-post">${esc(f.post_command)}</textarea></div>
        <div class="field"><label for="f-env">Environment</label><textarea id="f-env" placeholder="MANGOHUD=1&#10;PROTON_ENABLE_HDR=1">${esc(f.env)}</textarea><span class="help">One NAME=value for each line.</span></div>
      </div>
    </details>`;
const common = () => ({ pre_command: $("#f-pre").value, post_command: $("#f-post").value, env: $("#f-env").value });
const profileField = (f, help) => `<div class="field"><label for="f-profile">Profile</label><input type="text" id="f-profile" class="mono" value="${esc(f.profile || "")}" placeholder="None" list="f-profiles"><datalist id="f-profiles">${(snap.profiles || []).map(p => `<option value="${esc(p.name)}">`).join("")}</datalist><span class="help">${help}</span></div>`;
const profileValue = () => ($("#f-profile") ? $("#f-profile").value : "");

function openAppSheet(a) {
  const f = a ? a.form : { title: "", command: "", boxart: "", working_directory: "", steam_integration: false, host_gamepads: false, pre_command: "", post_command: "", env: "", profile: "" };
  sheet(`<form class="sheet" id="app-form" role="dialog" aria-modal="true" aria-labelledby="sheet-title">
    <h2 id="sheet-title">${a ? "Edit application" : "Add application"}</h2>
    <div class="field"><label for="f-title">Name</label><input type="text" id="f-title" value="${esc(f.title)}" placeholder="e.g. Heroic"></div>
    <div class="field"><label for="f-cmd">Command</label><input type="text" id="f-cmd" class="mono" value="${esc(f.command)}" placeholder="/usr/bin/heroic"><span class="help">Runs as you, inside the stream's own display. Use quotes around arguments with spaces.</span></div>
    <div class="field"><label for="f-art">Box art</label><input type="text" id="f-art" class="mono" value="${esc(f.boxart)}" placeholder="~/Pictures/heroic.png"><span class="help">Path to a PNG or JPEG on this computer. Without box art, clients show an icon or the name.</span></div>
    <div class="field"><label for="f-wd">Working folder</label><input type="text" id="f-wd" class="mono" value="${esc(f.working_directory)}" placeholder="Your home folder"><span class="help">The folder the application starts in, for a game that loads its files from there. Leave empty for your home folder.</span></div>
    ${moreOptions(f, `<label class="switch"><input type="checkbox" id="f-steam" ${f.steam_integration ? "checked" : ""}><span>Steam integration</span></label><span class="help">For Steam itself (Big Picture): Steam chooses which window is shown, so its overlay and focus work. Leave it off for anything else.</span>
      <label class="switch"><input type="checkbox" id="f-hostpads" ${f.host_gamepads ? "checked" : ""}><span>The computer's own controllers</span></label><span class="help">The application also gets the controllers that are connected to this computer, not only the stream's gamepads.</span>
      ${profileField(f, "A home folder of its own, so for example Steam in the stream can use another account. Leave empty to use your own home folder.")}`)}
    <span class="err" id="f-err"></span>
    <div class="sheet-actions">
      ${a ? `<button type="button" class="btn danger" id="f-del" style="margin-right:auto">Remove</button>` : ""}
      <button type="button" class="btn" id="f-cancel">Cancel</button>
      <button class="btn primary">${a ? "Save" : "Add application"}</button>
    </div>
  </form>`, close => {
    $("#f-title").focus();
    $("#f-cancel").onclick = close;
    if (a) $("#f-del").onclick = async () => { if ((await act("remove_application", { index: a.index })).ok) close(); };
    $("#app-form").onsubmit = async e => {
      e.preventDefault();
      const form = { title: $("#f-title").value, command: $("#f-cmd").value, boxart: $("#f-art").value, working_directory: $("#f-wd").value, steam_integration: $("#f-steam").checked, host_gamepads: $("#f-hostpads").checked, profile: profileValue(), ...common() };
      if (!form.title.trim()) { $("#f-err").textContent = "Type a name for the application."; return; }
      if (!form.command.trim()) { $("#f-err").textContent = "Type the command that starts the application."; return; }
      const r = await act("save_application", { index: a ? a.index : null, form });
      if (r.ok) close(); else $("#f-err").textContent = r.error || "";
    };
  });
}

function openScannerSheet(s) {
  let kind = s ? s.form.kind : (snap.scanner_kinds.find(k => k.found && !snap.scanners.some(x => x.form.kind === k.kind)) || snap.scanner_kinds[0]).kind;
  const draw = () => {
    const K = snap.scanner_kinds.find(k => k.kind === kind);
    const f = s ? s.form : { path: K.default_path, include_terminal: false, include_hidden: false, include_shortcuts: true, pre_command: "", post_command: "", env: "", profile: "" };
    sheet(`<form class="sheet" id="sc-form" role="dialog" aria-modal="true" aria-labelledby="sheet-title">
      <h2 id="sheet-title">${s ? "Edit scanner" : "Add scanner"}</h2>
      ${s ? `<p class="muted" style="margin:0">${esc(K.name)}: ${esc(K.description)}</p>` : `<div class="field"><label>What to scan</label><div class="types">${snap.scanner_kinds.map(t => `
        <label class="type${t.kind === kind ? " on" : ""}"><input type="radio" name="sc-type" value="${t.kind}" ${t.kind === kind ? "checked" : ""}>
          <strong>${esc(t.name)}</strong><span>${esc(t.description)}</span>
          <em class="${t.found ? "found" : "nf"}">${t.found ? "Found on this computer" : "Not found"}</em></label>`).join("")}</div></div>`}
      <div class="field"><label for="f-path">${esc(K.path_label)}</label>
        ${K.multiline ? `<textarea id="f-path" class="mono">${esc(f.path)}</textarea><span class="help">One folder for each line. Subfolders are included.</span>` : `<input type="text" id="f-path" class="mono" value="${esc(f.path)}">`}
      </div>
      ${kind === "desktop" ? `<label class="switch"><input type="checkbox" id="f-term" ${f.include_terminal ? "checked" : ""}><span>Include terminal apps</span></label>` : ""}
      ${kind === "steam" ? `<label class="switch"><input type="checkbox" id="f-shortcuts" ${f.include_shortcuts ? "checked" : ""}><span>Include non-Steam games</span></label><span class="help">The games that you added to your Steam library yourself.</span>` : ""}
      ${kind === "faugus" ? `<label class="switch"><input type="checkbox" id="f-hidden" ${f.include_hidden ? "checked" : ""}><span>Include hidden games</span></label><span class="help">Games on Faugus' Steam runner are not listed: add a Steam scanner for those.</span>` : ""}
      ${moreOptions(f, profileField(f, "Read the launcher's data in this profile, and start the applications it finds with the profile. A path in your home folder then means the same path in the profile's home folder."))}
      <span class="err" id="f-err"></span>
      <div class="sheet-actions">
        ${s ? `<button type="button" class="btn danger" id="f-del" style="margin-right:auto">Remove scanner</button>` : ""}
        <button type="button" class="btn" id="f-cancel">Cancel</button>
        <button class="btn primary">${s ? "Save" : "Add scanner"}</button>
      </div>
    </form>`, close => {
      $("#f-cancel").onclick = close;
      $$('input[name="sc-type"]').forEach(r => r.onchange = () => { kind = r.value; draw(); });
      if (s) $("#f-del").onclick = async () => { if ((await act("remove_scanner", { index: s.index })).ok) close(); };
      $("#sc-form").onsubmit = async e => {
        e.preventDefault();
        const form = { kind, path: $("#f-path").value, include_terminal: !!($("#f-term") && $("#f-term").checked), include_hidden: !!($("#f-hidden") && $("#f-hidden").checked), include_shortcuts: !!($("#f-shortcuts") && $("#f-shortcuts").checked), profile: profileValue(), ...common() };
        if (!form.path.trim()) { $("#f-err").textContent = `Type the ${K.path_label.toLowerCase()}.`; return; }
        $("#f-err").textContent = "";
        const btn = $("#sc-form .btn.primary"); btn.disabled = true; btn.textContent = "Scanning…";
        const r = await act("save_scanner", { index: s ? s.index : null, form });
        if (r.ok) { if (!s) openScanners.add(snap.scanners.length); close(); }
        else { $("#f-err").textContent = r.error || ""; btn.disabled = false; btn.textContent = s ? "Save" : "Add scanner"; }
      };
    });
  };
  draw();
}

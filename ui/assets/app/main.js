// The Moonshine control panel. Data arrives over a WebSocket; changes go to POST /api/action.
// Each page has a module of its own. This module connects to the server and sends each part of
// the snapshot to the module that renders it.
import { $, esc, uptime } from "./util.js";
import { snap, setSnap, changedPart } from "./state.js";
import { setLive } from "./api.js";
import { route } from "./router.js";
import { renderSession, onStats } from "./session.js";
import { renderHealth, renderServer } from "./health.js";
import { renderPair, renderClients } from "./clients.js";
import { renderApps } from "./apps.js";
import { syncSettings, renderRestart } from "./settings.js";
import { addLogs } from "./logs.js";
import { diffEvents, setNavCounts } from "./notifications.js";
import { bannerFx } from "./banner.js";
import { guide } from "./guide.js";
import "./theme.js";

function onSnapshot(s) {
  const old = snap; setSnap(s);
  if (old) diffEvents(old, s);
  document.title = s.server.name + " · Moonshine";
  $("#host-name").textContent = s.server.name;
  $("#rail-foot").innerHTML = `<span>Moonshine ${esc(s.server.version)}</span><span>Up ${uptime(s.server.started)}</span>`;
  if (changedPart("session", s.session)) renderSession();
  bannerFx(!!s.session && s.session.phase === "streaming");
  if (changedPart("health", s.health)) renderHealth();
  if (changedPart("server", s.server)) renderServer();
  if (changedPart("pairing", s.pairing)) renderPair();
  if (changedPart("devices", s.devices)) renderClients();
  if (changedPart("apps", [s.applications, s.scanners, s.scanned_at])) renderApps();
  if (changedPart("settings", s.settings) | changedPart("tailscale", s.server.tailscale)) syncSettings();
  if (changedPart("restart", s.restart_needed)) renderRestart();
  setNavCounts();
  if (!old) guide.start();
}

function connect() {
  const ws = new WebSocket((location.protocol === "https:" ? "wss://" : "ws://") + location.host + "/ws");
  ws.onopen = () => setLive(true);
  ws.onmessage = e => {
    let m; try { m = JSON.parse(e.data); } catch (err) { return; }
    if (m.type === "snapshot") onSnapshot(m.data);
    else if (m.type === "logs") addLogs(m.lines || []);
    else onStats(m);
  };
  ws.onclose = () => { setLive(false); setTimeout(connect, 2000); };
}

route();
connect();

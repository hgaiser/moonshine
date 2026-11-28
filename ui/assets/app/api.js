// Changes go to POST /api/action. The live indicator shows the state of the WebSocket.
import { $, toast } from "./util.js";

export async function act(action, body = {}) {
  try {
    const res = await fetch("/api/action", {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-Moonshine-UI": "1" },
      body: JSON.stringify({ action, ...body })
    });
    let data = {};
    try { data = await res.json(); } catch (e) { data = { error: await res.text().catch(() => "") }; }
    if (!res.ok || data.error) { toast(data.error || `The request failed (${res.status}).`, 6000); return { ok: false, error: data.error }; }
    if (data.message) toast(data.message);
    return { ok: true, message: data.message };
  } catch (e) {
    toast("Moonshine does not answer. Check that it runs.", 6000);
    return { ok: false, error: String(e) };
  }
}

export function setLive(on, text) {
  $("#live").classList.toggle("off", !on);
  $("#live-text").textContent = text || (on ? "Live" : "Reconnecting…");
}

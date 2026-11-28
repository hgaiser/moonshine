// Hash routing: each page is a <section id="page-NAME"> that shows when the hash is #NAME.
import { $, $$ } from "./util.js";
import { drawAll } from "./session.js";
import { renderLogs } from "./logs.js";

const PAGES = ["home", "clients", "apps", "config", "logs"];

export function route() {
  let p = location.hash.slice(1);
  if (!PAGES.includes(p)) p = "home";
  PAGES.forEach(x => { $("#page-" + x).hidden = x !== p; });
  $$("nav.rail a").forEach(a => { if (a.dataset.page === p) a.setAttribute("aria-current", "page"); else a.removeAttribute("aria-current"); });
  if (p === "home") requestAnimationFrame(drawAll);
  if (p === "logs") renderLogs();
}
addEventListener("hashchange", route);

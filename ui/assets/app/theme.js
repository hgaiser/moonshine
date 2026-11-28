// The color theme: auto (follows the system), light or dark.
import { $ } from "./util.js";

const THEMES = ["auto", "light", "dark"];
let theme = "auto";
try { theme = localStorage.getItem("moonshine-theme") || "auto"; } catch (e) { /* storage blocked */ }
function applyTheme() {
  if (theme === "auto") document.documentElement.removeAttribute("data-theme"); else document.documentElement.setAttribute("data-theme", theme);
  $("#theme-btn").textContent = theme; $("#theme-btn").title = "Color theme: " + theme + ". Click to change.";
}
$("#theme-btn").onclick = () => { theme = THEMES[(THEMES.indexOf(theme) + 1) % 3]; try { localStorage.setItem("moonshine-theme", theme); } catch (e) { /* storage blocked */ } applyTheme(); };
applyTheme();

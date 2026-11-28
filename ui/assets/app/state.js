// State that more than one page uses. Importers see the live value of `snap`; only setSnap changes it.
import { same } from "./util.js";

/** The last snapshot from the server, or null before the first one. */
export let snap = null;
export function setSnap(s) { snap = s; }

/** The parts of the last snapshot that rendered, to render only the parts that changed. */
export const prev = {};
export function changedPart(key, value) { if (same(prev[key], value)) return false; prev[key] = value; return true; }

/** Rows that show a confirmation now: device fingerprints, and "profile:<name>" for profiles. */
export const confirming = new Set();

// The note that clippings go to by default: the last one a clipping was
// added to or that was edited. Persisted via `kv` (`settings.json`).
import { kv } from "./kv.svelte.js";

const KEY = "sl.clipTarget";

/** `{ lib, id, title }` or null. */
export function getLast() {
  const t = kv.getJson(KEY, null);
  return t && t.lib && t.id ? t : null;
}

export function setLast(t) {
  kv.set(KEY, { lib: t.lib, id: String(t.id), title: t.title, mind: !!t.mind });
}

// Lightweight reactive key-value store for UI preferences and state.
// Backed by `settings.ui` (persisted in `<config_dir>/settings.json`,
// synced across windows, and included in `.smartbak` backups), with one-time
// lazy migration from legacy WebView `localStorage` keys.
import { settings, setUi } from "./settings.svelte.js";

function readLegacy(key) {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function clearLegacy(key) {
  try {
    localStorage.removeItem(key);
  } catch {}
}

export const kv = {
  /** Read a value by key; lazily migrates once from legacy `localStorage` if present. */
  get(key, fallback = null) {
    const ui = settings.ui;
    if (ui && Object.prototype.hasOwnProperty.call(ui, key)) {
      return ui[key];
    }
    const legacy = readLegacy(key);
    if (legacy !== null) {
      queueMicrotask(() => {
        if (!Object.prototype.hasOwnProperty.call(settings.ui || {}, key)) {
          setUi(key, legacy, { migrate: true });
        }
        clearLegacy(key);
      });
      return legacy;
    }
    return fallback;
  },

  /** Read a JSON object/array (transparently handles both native objects and legacy JSON strings). */
  getJson(key, fallback = null) {
    const v = kv.get(key, null);
    if (v === null || v === undefined) return fallback;
    if (typeof v !== "string") return v;
    try {
      return JSON.parse(v);
    } catch {
      return fallback;
    }
  },

  /** Write a primitive or JSON-serializable value. */
  set(key, value) {
    setUi(key, value);
    clearLegacy(key);
  },

  /** Remove a key. */
  remove(key) {
    setUi(key, undefined);
    clearLegacy(key);
  },
};

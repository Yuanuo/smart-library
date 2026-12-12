/**
 * Unified document identity and key helpers (single source of truth).
 *
 * Accepts objects from either Rust DTOs (`node_id` / `book_id`) or frontend
 * state (`nodeId` / `bookId`) and decides the canonical key (`lib|nodeId` when
 * a nodeId exists, falling back to `lib|path`), legacy key lookup, and
 * equivalence checks in one place.
 */

/** Extract normalized identity fields from a document/node/panel-params object. */
export function docRef(src) {
  if (!src || !src.lib) return null;
  const nodeId = src.nodeId || src.node_id || null;
  const path = src.path ?? null;
  const bookId = src.bookId ?? src.book_id ?? null;
  return { lib: src.lib, nodeId, path, bookId };
}

/** Canonical document key: `lib|nodeId` when available, else `lib|path` (or `lib|book:<bookId>`). */
export function docKey(src) {
  const r = docRef(src);
  if (!r) return "";
  if (r.nodeId) return `${r.lib}|${r.nodeId}`;
  if (r.path != null && r.path !== "") return `${r.lib}|${r.path}`;
  if (r.bookId != null && r.bookId !== "") return `${r.lib}|book:${r.bookId}`;
  return "";
}

/** Legacy v2 key `lib|path`, used only for compatibility fallback / migration. */
export function legacyDocKey(src) {
  const r = docRef(src);
  if (!r || r.path == null || r.path === "") return "";
  return `${r.lib}|${r.path}`;
}

/** True when two document references refer to the same document. */
export function sameDoc(a, b) {
  const ra = docRef(a);
  const rb = docRef(b);
  if (!ra || !rb || ra.lib !== rb.lib) return false;
  if (ra.nodeId && rb.nodeId) return ra.nodeId === rb.nodeId;
  if (ra.path != null && rb.path != null && ra.path !== "" && rb.path !== "") {
    return ra.path === rb.path;
  }
  if (ra.bookId != null && rb.bookId != null) return ra.bookId === rb.bookId;
  return false;
}

/** True when a document reference matches `(lib, idOrPath)` by either nodeId or path. */
export function matchesDoc(src, lib, idOrPath) {
  const r = docRef(src);
  if (!r || r.lib !== lib || idOrPath == null) return false;
  const target = String(idOrPath);
  return String(r.nodeId ?? "") === target || String(r.path ?? "") === target;
}

/** Read a document entry from a key-indexed map, falling back from canonical key to legacy key. */
export function getByDoc(map, src, fallbackKey = null) {
  if (!map || !src) return undefined;
  const k = docKey(src);
  if (k && k in map) return map[k];
  const lk = legacyDocKey(src);
  if (lk && lk in map) return map[lk];
  if (fallbackKey && fallbackKey in map) return map[fallbackKey];
  return undefined;
}

/** Icon name for a document or folder node in lists and tabs. */
export function docIcon({ isFolder = false, path = "", bookId = null, libKind = "" } = {}) {
  if (isFolder) return "folder";
  const lower = String(path || "").toLowerCase();
  if (lower.endsWith(".mindmap")) return "mindmap";
  if (lower.endsWith(".whiteboard")) return "whiteboard";
  if (bookId || libKind === "cbeta" || libKind === "html" || libKind === "zim") return "book";
  return "file";
}

// Keyboard shortcuts shared by the main window and the pop-out readers.
// User overrides are stored in `settings.shortcuts` (`{ [id]: comboString }`).
import { settings } from "./settings.svelte.js";
import { IS_MAC } from "./platform.js";

export const SHORTCUT_GROUPS = [
  { id: "nav", label: "全局与导航" },
  { id: "doc", label: "标签与当前文档" },
  { id: "selection", label: "选中文字操作（阅读器 / 编辑器有选区时生效）" },
];

export const SHORTCUT_DEFS = [
  // 全局与导航
  { id: "quick", group: "nav", label: "标题快搜", defaultKey: "Ctrl+G", note: "也可双击 Shift" },
  { id: "search", group: "nav", label: "全文搜索", defaultKey: "Ctrl+H" },
  { id: "dict", group: "nav", label: "查词典", defaultKey: "Ctrl+K", note: "有选中文字时查这个词" },
  { id: "recent", group: "nav", label: "最近访问", defaultKey: "Ctrl+E" },
  { id: "view-history", group: "nav", label: "访问历史", defaultKey: "" },
  { id: "marks", group: "nav", label: "收藏与标签", defaultKey: "Ctrl+B" },
  { id: "diary", group: "nav", label: "今日日记", defaultKey: "Ctrl+J" },
  { id: "ai", group: "nav", label: "AI 助手", defaultKey: "F1" },
  { id: "toggle-sidebar", group: "nav", label: "显示 / 隐藏左侧目录栏", defaultKey: "" },
  { id: "toggle-theme", group: "nav", label: "切换浅色 / 深色主题", defaultKey: "" },
  { id: "settings", group: "nav", label: "打开设置", defaultKey: "Ctrl+," },
  { id: "new", group: "nav", label: "新建笔记", defaultKey: "Ctrl+N", docOnly: true },
  { id: "new-mindmap", group: "nav", label: "新建脑图", defaultKey: "Ctrl+Shift+2" },
  { id: "new-whiteboard", group: "nav", label: "新建白板", defaultKey: "Ctrl+Shift+3" },

  // 标签与当前文档
  { id: "close", group: "doc", label: "关闭当前标签", defaultKey: "Ctrl+W", docOnly: true },
  { id: "next-tab", group: "doc", label: "下一个标签", defaultKey: "Ctrl+Tab" },
  { id: "prev-tab", group: "doc", label: "上一个标签", defaultKey: "Ctrl+Shift+Tab" },
  { id: "split-right", group: "doc", label: "当前标签向右分栏", defaultKey: "" },
  { id: "split-below", group: "doc", label: "当前标签向下分栏", defaultKey: "" },
  { id: "popout", group: "doc", label: "在新窗口打开当前标签", defaultKey: "", docOnly: true },
  { id: "nav-back", group: "doc", label: "上一个视图（后退）", defaultKey: "Ctrl+Shift+ArrowLeft" },
  { id: "nav-forward", group: "doc", label: "下一个视图（前进）", defaultKey: "Ctrl+Shift+ArrowRight" },
  { id: "tag", group: "doc", label: "当前文档标签", defaultKey: "Ctrl+T", docOnly: true, inEditor: true },
  { id: "bookmark", group: "doc", label: "当前文档书签", defaultKey: "Ctrl+D", docOnly: true, inEditor: true },
  { id: "props", group: "doc", label: "当前文档属性", defaultKey: "Ctrl+P", docOnly: true, inEditor: true },
  { id: "locate", group: "doc", label: "在目录树中定位", defaultKey: "Ctrl+L", docOnly: true, inEditor: true },
  { id: "snapshot", group: "doc", label: "当前文档快照", defaultKey: "", docOnly: true, inEditor: true },
  { id: "find-in-page", group: "doc", label: "页内查找", defaultKey: "", docOnly: true, inEditor: true },
  { id: "script", group: "doc", label: "简体 / 原文切换", defaultKey: "Ctrl+Shift+S" },
  { id: "font-up", group: "doc", label: "放大阅读字号", defaultKey: "" },
  { id: "font-down", group: "doc", label: "缩小阅读字号", defaultKey: "" },
  { id: "rename", group: "doc", label: "重命名（目录树）", defaultKey: "F2", local: true },
  { id: "save", group: "doc", label: "保存（笔记 / 脑图 / 白板）", defaultKey: "Ctrl+S", local: true },
  { id: "preview", group: "doc", label: "预览切换（Markdown 编辑）", defaultKey: "Ctrl+Shift+P", local: true },

  // 选中文字操作（阅读器 / 编辑器选区作用域）
  { id: "sel-note", group: "selection", scope: "selection", label: "加入笔记…", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-diary", group: "selection", scope: "selection", label: "追加到今日日记", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-note-last", group: "selection", scope: "selection", label: "追加到最近的笔记", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-clip", group: "selection", scope: "selection", label: "添加收藏…", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-pinyin", group: "selection", scope: "selection", label: "查看拼音 / 注音", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-phrase", group: "selection", scope: "selection", label: "全文精确匹配检索", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-book", group: "selection", scope: "selection", label: "篇内检索", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-parent", group: "selection", scope: "selection", label: "父目录检索", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-ai-send", group: "selection", scope: "selection", label: "发给 AI 助手", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-ai-append", group: "selection", scope: "selection", label: "追加到 AI 会话", defaultKey: "", docOnly: true, inEditor: true },
  { id: "sel-ai-explain", group: "selection", scope: "selection", label: "AI 解释选中文字", defaultKey: "", docOnly: true, inEditor: true },
];

const DEF_MAP = new Map(SHORTCUT_DEFS.map((d) => [d.id, d]));

const CODE_KEY_MAP = {
  Space: "Space",
  Comma: ",",
  Period: ".",
  Slash: "/",
  Backslash: "\\",
  Semicolon: ";",
  Quote: "'",
  BracketLeft: "[",
  BracketRight: "]",
  Minus: "-",
  Equal: "=",
  Backquote: "`",
};

const MODIFIER_KEYS = new Set(["Control", "Shift", "Alt", "Meta", "CapsLock", "NumLock", "ScrollLock"]);

const DISPLAY_KEY_MAP = {
  Ctrl: IS_MAC ? "Cmd" : "Ctrl",
  Alt: IS_MAC ? "Option" : "Alt",
  ArrowUp: "↑",
  ArrowDown: "↓",
  ArrowLeft: "←",
  ArrowRight: "→",
};

let recording = false;

/** Pause global/local shortcut handling while recording a new shortcut in Settings. */
export function setShortcutRecording(active) {
  recording = !!active;
}

/** Return the active combo string for `id` (may be `""` if cleared). */
export function getShortcut(id, overrides = settings.shortcuts) {
  if (overrides && Object.prototype.hasOwnProperty.call(overrides, id)) {
    return overrides[id] ?? "";
  }
  return DEF_MAP.get(id)?.defaultKey ?? "";
}

/** Split a combo string into displayable keycap labels (platform-aware). */
export function comboParts(combo) {
  if (!combo) return [];
  return combo.split("+").filter(Boolean).map((k) => DISPLAY_KEY_MAP[k] ?? k);
}

/** Format a canonical combo string for display on the current platform (e.g. `"Cmd+G"` on macOS, `"Ctrl+G"` on Windows/Linux). */
export function formatCombo(combo) {
  return comboParts(combo).join("+");
}

/** Format the active shortcut for `id` on the current platform (may be `""` if cleared). */
export function formatShortcut(id, overrides = settings.shortcuts) {
  return formatCombo(getShortcut(id, overrides));
}

/** Tooltip of the document-level tag button: the personal 标签 are text-level. */
export function tagTooltip() {
  const key = formatShortcut("tag");
  return `${key ? `为本篇加标签（${key}）` : "为本篇加标签"}；文字级标签选中文字后用「添加收藏」`;
}

function normalizeEventKey(e) {
  if (!e.key || MODIFIER_KEYS.has(e.key)) return null;
  const code = e.code || "";
  if (code.startsWith("Digit") && code.length === 6) return code.slice(5);
  if (code.startsWith("Key") && code.length === 4) return code.slice(3).toUpperCase();
  if (CODE_KEY_MAP[code]) return CODE_KEY_MAP[code];
  if (e.key === " ") return "Space";
  if (e.key.length === 1) return e.key.toUpperCase();
  return e.key;
}

/** Convert a KeyboardEvent to a canonical combo string (e.g. `"Ctrl+Shift+S"`), or `null` if modifier-only. */
export function eventToCombo(e) {
  const key = normalizeEventKey(e);
  if (!key) return null;
  const parts = [];
  if (e.ctrlKey || e.metaKey) parts.push("Ctrl");
  if (e.altKey) parts.push("Alt");
  if (e.shiftKey) parts.push("Shift");
  parts.push(key);
  return parts.join("+");
}

function parseCombo(combo) {
  if (!combo) return null;
  const parts = combo.split("+").filter(Boolean);
  if (!parts.length) return null;
  let ctrl = false;
  let alt = false;
  let shift = false;
  let key = "";
  for (const p of parts) {
    if (p === "Ctrl") ctrl = true;
    else if (p === "Alt") alt = true;
    else if (p === "Shift") shift = true;
    else key = p;
  }
  return key ? { ctrl, alt, shift, key: key.toLowerCase() } : null;
}

/** True when KeyboardEvent `e` matches the given combo string. */
export function matchesCombo(e, combo) {
  const parsed = parseCombo(combo);
  if (!parsed) return false;
  if ((e.ctrlKey || e.metaKey) !== parsed.ctrl) return false;
  if (!!e.altKey !== parsed.alt) return false;
  if (!!e.shiftKey !== parsed.shift) return false;
  const key = normalizeEventKey(e);
  return !!key && key.toLowerCase() === parsed.key;
}

/** True when KeyboardEvent `e` matches the configured shortcut for `id`. */
export function matchesShortcut(e, id) {
  if (recording) return false;
  return matchesCombo(e, getShortcut(id));
}

/** The global shortcuts are for reading/navigating, not for text fields. */
function isTypingTarget(e) {
  const t = e.target;
  if (!t || t.nodeType !== 1) return false;
  if (t.isContentEditable) return true;
  return t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.tagName === "SELECT";
}

/** The text selected in a reader or note editor (not in a plain input), else "". */
export function readerSelection() {
  const s = window.getSelection();
  if (!s || s.isCollapsed || !s.rangeCount) return "";
  const n = s.anchorNode;
  const el = n?.nodeType === 1 ? n : n?.parentElement;
  if (!el?.closest?.(".reader, .note-editor")) return "";
  return s.toString().trim();
}

export function installShortcuts(fire) {
  let lastShift = 0;
  let shiftAlone = false;
  // about the document: not where a drawing board or a mind map has its own use of the keys
  const ownKeys = ".excalidraw, .mind-elixir, .map-container";
  const globalDefs = SHORTCUT_DEFS.filter((d) => !d.local);

  function down(e) {
    if (recording) return;
    const typing = isTypingTarget(e);
    // The note editor is a contenteditable: its toolbar advertises the
    // document shortcuts, so those still fire there (but not in dialogs/inputs).
    const el = e.target?.nodeType === 1 ? e.target : e.target?.parentElement;
    const inNoteEditor = typing && !!el?.closest?.(".note-editor");

    for (const def of globalDefs) {
      if (typing && !(inNoteEditor && def.inEditor)) continue;
      if (def.scope === "selection" && inNoteEditor && !readerSelection()) continue;
      const combo = getShortcut(def.id);
      if (!combo || !matchesCombo(e, combo)) continue;
      if (def.docOnly && e.target?.closest?.(ownKeys)) continue;
      e.preventDefault();
      shiftAlone = false;
      fire(def.id);
      return;
    }

    if (typing) return;

    // Legacy secondary shortcut: Ctrl+Shift+1 -> new note when `new` is not overridden.
    const overrides = settings.shortcuts || {};
    if (!Object.prototype.hasOwnProperty.call(overrides, "new") && matchesCombo(e, "Ctrl+Shift+1")) {
      e.preventDefault();
      shiftAlone = false;
      fire("new");
      return;
    }

    if (e.key === "Shift") {
      if (!e.repeat) shiftAlone = true;
    } else {
      shiftAlone = false;
      lastShift = 0;
    }
  }

  // Shift pressed twice (no other key in between, within 400 ms)
  function up(e) {
    if (recording || isTypingTarget(e)) return;
    if (e.key !== "Shift" || !shiftAlone) return;
    const now = performance.now();
    if (now - lastShift < 400) {
      lastShift = 0;
      fire("quick");
    } else {
      lastShift = now;
    }
  }

  window.addEventListener("keydown", down, true);
  window.addEventListener("keyup", up, true);
  return () => {
    window.removeEventListener("keydown", down, true);
    window.removeEventListener("keyup", up, true);
  };
}

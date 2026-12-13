// The reading workspace: dockview tabs that can be split, docked, floated
// inside the window, or popped out into their own system window.
//
// Rules (design-spec 9a):
//  * one tab per document: the tab id is `<library>|<path>` (a CBETA volume
//    or an HTML article); opening a document that is already open (in a tab
//    or a pop-out window) focuses it and jumps;
//  * reading progress (top line `lb` and view mode) is kept per document,
//    also after the tab is closed, and restored when it is opened again;
//  * the layout, the open tabs and the pop-out windows are saved to
//    `workspace.json` in the app data directory and restored at start-up.
// The main window owns that file; pop-out windows report to it with events.

import { createDockview } from "dockview-core";
import { mount, unmount } from "svelte";
import { emit, emitTo, listen } from "@tauri-apps/api/event";
import { WebviewWindow, getAllWebviewWindows } from "@tauri-apps/api/webviewWindow";
import * as api from "./api.js";
import ReaderPanel from "./ReaderPanel.svelte";
import FolderPanel from "./FolderPanel.svelte";
import SearchPage from "./SearchPage.svelte";
import AiPanel from "./AiPanel.svelte";
import StartPage from "./StartPage.svelte";
import WorkspaceTab from "./WorkspaceTab.svelte";
import { addScopesToSearch, mergeSearchScopes } from "./searchScope.js";
import { formatShortcut, formatCombo } from "./shortcuts.js";
import { effectiveAncestors, computeDisambiguators } from "./tabSubtitles.js";
import { docRef, docKey, docIcon, sameDoc, matchesDoc, getByDoc } from "./docRef.js";
import { getCurrentWindow } from "@tauri-apps/api/window";

// 3: tabs are `<library>|<nodeId>` (version 2 had `<library>|<path>`, version 1 had CBETA paths only)
const WORKSPACE_VERSION = 3;
const MAX_PROGRESS = 500;
const MAX_VIEW_HISTORY = 100;
const FOLDER_BROWSE_ID = "folder:browse";

let dv = null; // DockviewApi
let hostEl = null; // the element holding the dockview
let hooks = {};
let progress = {}; // tab -> { lb, mode, t }
let popouts = {}; // tab -> { label, lib, bookId, path, title }
const readyPopouts = new Set();
let draftCheckSeq = 0;
let tooltips = {}; // tab -> tooltip of its tab (title, author, path)
let baseTooltips = {}; // tab -> base tooltip before appending tree path
let tabTreePaths = {}; // tab -> string[] segments [libTitle, ..., docTitle]
let tabChapterFlags = {}; // tab -> boolean (show immediate parent name as subtitle)
let tabChapterParents = {}; // tab -> resolved parent display title from open_node
const tabViews = new Map(); // tab -> reactive { icon, title, subtitle } for WorkspaceTab
let states = {}; // tab -> the reactive state of its panel (for notes changed from outside)
const readerClose = new Map(); // panel id -> editor and the original Dockview close action
let appendSeq = 0;
let searchStates = {}; // tab -> the reactive state of a search page
let searchSeq = 0; // search tabs are `search:<n>`
let lastSearchId = null; // the search tab used last (it receives "add to range")
let searchWinSeq = 0;
let rawWinSeq = 0;
let aiChatStates = {}; // tab -> { sessionId, title }
const aiChatPanels = new Map(); // tab -> mounted AiPanel instance
let sideAiPanel = null;
export function registerSideAiPanel(panel) {
  sideAiPanel = panel || null;
}
let aiChatSeq = 0; // ai chat tabs are `aichat:<n>`
let aiChatWinSeq = 0;
let folderStates = {}; // tab -> { lib, rel, key, title, reload }
let folderSeq = 0; // explicit new folder tabs are `folder:<n>`
let infos = {}; // tab -> { title, lib, path, bookId, author } of its document
let docStates = {}; // tab -> { lib, path, bookId, title, contentType, writable, getText, editDoc }
let searchResults = {}; // tab -> { query, hits, totalVolumes, totalBooks }
let restoring = false;
let saveTimer = null;
let defaultMode = "para";
let viewHistory = []; // [{ tab, lib, bookId, path }]
let viewIndex = -1;
let navigatingHistory = false;
let activationOrder = []; // panel ids in MRU order (most recently active last)
let lastActiveId = null;
let pendingCloseTarget = null; // panel id to activate after Dockview's own close fallback

function touchActivation(id) {
  if (!id) return;
  const idx = activationOrder.indexOf(id);
  if (idx >= 0) activationOrder.splice(idx, 1);
  activationOrder.push(id);
}

function dropActivation(id) {
  const idx = activationOrder.indexOf(id);
  if (idx >= 0) activationOrder.splice(idx, 1);
}

function pickNextActiveAfterClose(closedGroupId) {
  let fallback = null;
  for (let i = activationOrder.length - 1; i >= 0; i--) {
    const p = dv?.getPanel(activationOrder[i]);
    if (!p) continue;
    if (closedGroupId && p.group?.id === closedGroupId) return p;
    if (!fallback) fallback = p;
  }
  return fallback;
}

export const ws = $state({
  empty: true,
  current: null,
  activeTab: null, // { kind: "doc" | "search" | "aichat", title?: string } of the active tab
  opened: 0,
  activeDoc: null,
  activeSearch: null,
  canBack: false, // a previous view is in the history
  canForward: false, // a later view is in the history
}); // current: { title, lib } of the active reading tab

export const startState = $state({
  libraries: [],
  aiConfigured: false,
  mcpRunning: false,
});

export function setStartState(patch) {
  Object.assign(startState, patch);
}

function labelFor(tab) {
  return "reader-" + tab.replace(/[^A-Za-z0-9]/g, "_");
}

// ------------------------------------------------------------ persistence

function scheduleSave() {
  if (restoring) return;
  clearTimeout(saveTimer);
  saveTimer = setTimeout(save, 800);
}

async function save() {
  if (!dv) return;
  const entries = Object.entries(progress).sort((a, b) => (b[1].t || 0) - (a[1].t || 0));
  progress = Object.fromEntries(entries.slice(0, MAX_PROGRESS));
  const layout = dv.toJSON();
  try {
    await api.saveWorkspace({ version: WORKSPACE_VERSION, layout, progress, popouts, defaultMode, viewHistory, viewIndex });
  } catch (e) {
    console.warn("save workspace", e);
  }
}

const historyTimers = {};

function recordProgress(tab, lb, mode) {
  const i = tab.indexOf("|");
  const lib = tab.slice(0, i);
  const key = tab.slice(i + 1);
  const st = states[tab] || infos[tab] || popouts[tab];
  const progressKey = docKey(st) || tab;
  progress[progressKey] = { lb, mode, t: Date.now() };
  if (progressKey !== tab && tab in progress) delete progress[tab];
  if (mode) defaultMode = mode;
  scheduleSave();
  // the history keeps the position of every document ever opened
  clearTimeout(historyTimers[tab]);
  historyTimers[tab] = setTimeout(() => {
    const path = st?.path ?? key;
    const nodeId = st?.nodeId ?? null;
    api.recentProgress(lib, path, lb, mode || null, nodeId).catch(() => {});
  }, 1500);
}

/** Remember where a document was left (from the history), so that opening it
 * goes back there quietly. */
export function seedProgress(doc, lb, mode) {
  const tab = docKey(doc);
  if (tab && lb) progress[tab] = { lb, mode: mode || defaultMode, t: Date.now() };
}

// ------------------------------------------------------------ panels

function readerRenderer() {
  const element = document.createElement("div");
  element.className = "panel-host";
  let instance = null;
  let p = null;
  let panelApi = null;
  // dockview takes a hidden tab's element out of the page, which resets its
  // scroll position: remember it while visible, put it back when shown
  let scrollTop = 0;
  // a tab restored after a restart but never shown has no scroll position
  // yet (its content was laid out while hidden): go to the saved line when
  // it is first shown
  let positioned = false;
  element.addEventListener(
    "scroll",
    (e) => {
      if (element.isConnected && e.target.classList?.contains("scroll")) {
        scrollTop = e.target.scrollTop;
        if (scrollTop > 0) positioned = true;
      }
    },
    true,
  );
  return {
    element,
    init(params) {
      panelApi = params.api;
      {
        const prm = params.params || {};
        infos[panelApi.id] = {
          title: params.title || "",
          lib: prm.lib,
          nodeId: prm.nodeId ?? null,
          path: prm.path,
          bookId: prm.bookId ?? null,
          author: "",
        };
      }
      panelApi.onDidVisibilityChange(({ isVisible }) => {
        if (p) p.visible = isVisible;
        if (!isVisible) return;
        if (!positioned && p?.target) {
          positioned = true;
          p.nonce += 1;
          return;
        }
        const top = scrollTop;
        requestAnimationFrame(() => {
          const s = element.querySelector(".scroll");
          if (s && top && Math.abs(s.scrollTop - top) > 1) s.scrollTop = top;
        });
      });
      const prm = params.params || {};
      const tab = panelApi.id || docKey(prm);
      const saved = getByDoc(progress, prm, tab);
      // after a restart (or reopening a closed document) go back to where
      // the reader was, quietly; an explicit target (search hit) wins
      const state = $state({
        lib: prm.lib,
        nodeId: prm.nodeId ?? null,
        bookId: prm.bookId ?? null,
        path: prm.path,
        query: prm.query || null,
        phrase: !!prm.phrase,
        target: prm.target ?? (prm.query ? null : saved?.lb ?? null),
        quiet: prm.target == null && !prm.query,
        nonce: 0,
        mode: prm.mode || saved?.mode || defaultMode,
        reload: 0, // +1: read the document again
        visible: panelApi.isVisible, // whether this tab is currently shown
        check: 0, // +1: check if a folder file changed outside
        editing: false, // a note is open in its editor
        append: null, // { text }: a clipping for the editor
      });
      p = state;
      states[panelApi.id] = state;
      instance = mount(ReaderPanel, {
        target: element,
        props: {
          p,
          isActive: () => !!panelApi.isActive,
          getNodePath: hooks.onnodepath,
          tabMenuItems: getTabMenuItems,
          onopen: (req) => {
            if (req?.kind === "folder" && !req.path && req.folderPath != null) {
              const title = req.title || req.folderPath.split("/").filter(Boolean).pop() || "";
              return openFolder({ lib: req.lib, rel: req.folderPath, title });
            }
            return openVolume(req);
          },
          onlocate: () => hooks.onlocate?.({ lib: state.lib, bookId: state.bookId, path: state.path }),
          onaction: (a) => hooks.onaction?.(a),
          onai: (req) => hooks.onai?.(req),
          ondocstate: (docState) => {
            docStates[panelApi.id] = docState;
            syncTabView(panelApi.id);
            if (panelApi?.isActive) {
              ws.activeDoc = docState;
              ws.activeSearch = null;
            }
          },
          onprogress: (lb, mode) => recordProgress(tab, lb, mode),
          onrelocate: (nextPath, nextNodeId) => {
            const id = panelApi.id;
            const resolvedNid = nextNodeId ?? state.nodeId;
            if (panelApi?.params) {
              panelApi.updateParameters({ path: nextPath, nodeId: resolvedNid });
            }
            if (resolvedNid) {
              const nextKey = `${state.lib}|${resolvedNid}`;
              if (nextKey !== id && progress[id]) {
                if (!progress[nextKey]) progress[nextKey] = progress[id];
                delete progress[id];
              }
            }
            if (infos[id]) {
              infos[id].path = nextPath;
              if (nextNodeId) infos[id].nodeId = nextNodeId;
              if (panelApi?.isActive) ws.current = { ...infos[id] };
            }
            scheduleSave();
          },
          ontitle: (t, tooltip, meta) => {
            panelApi?.setTitle(t);
            infos[panelApi.id] = { title: t, lib: state.lib, nodeId: state.nodeId ?? null, path: state.path, bookId: state.bookId, author: meta?.author || "", parentTitle: meta?.parentTitle || "" };
            if (panelApi?.isActive) ws.current = { ...infos[panelApi.id] };
            const id = panelApi.id;
            if (meta && "parentTitle" in meta) {
              tabChapterParents[id] = meta.parentTitle || "";
              tabChapterFlags[id] = !!meta.parentTitle;
              recomputeTabSubtitles();
              let historyChanged = false;
              for (const h of viewHistory) {
                if (h.kind !== "folder" && sameDoc(h, state)) {
                  if (h.parentTitle !== (meta.parentTitle || "")) {
                    h.parentTitle = meta.parentTitle || "";
                    historyChanged = true;
                  }
                  if (t && h.title !== t) {
                    h.title = t;
                    historyChanged = true;
                  }
                }
              }
              if (historyChanged) scheduleSave();
            }
            baseTooltips[id] = tooltip;
            tooltips[id] = tooltip;
            applyTooltip(id);
            // the path in the tree joins the tooltip when it is known
            refreshReaderTooltip(id);
          },
        },
      });
      const close = panelApi.close.bind(panelApi);
      readerClose.set(panelApi.id, { editor: instance, close });
      // Dockview's close button and keyboard navigation both call this action.
      panelApi.close = () => {
        if (!instance?.hasDraft()) return close();
        return prepareClose([panelApi.id]).then(() => {
          if (readerClose.has(panelApi.id)) close();
        }).catch((e) => hooks.onaction?.({ type: "error", text: e.message }));
      };
    },
    update(event) {
      const q = event.params || {};
      if (!p) return;
      if ("query" in q) p.query = q.query || null;
      if ("phrase" in q) p.phrase = !!q.phrase;
      if (q.target != null) {
        p.target = q.target;
        p.quiet = false;
        p.nonce += 1;
      } else if (q.query) {
        p.target = null;
        p.quiet = false;
        p.nonce += 1;
      }
    },
    dispose() {
      if (panelApi) {
        readerClose.delete(panelApi.id);
        delete states[panelApi.id];
        delete tooltips[panelApi.id];
        delete baseTooltips[panelApi.id];
        delete infos[panelApi.id];
        delete docStates[panelApi.id];
      }
      if (instance) unmount(instance);
    },
  };
}

/** The tooltip of a reading tab (the tab element may be made again when
 * the tab moves, so it is set again after layout changes). */
function applyTooltip(id) {
  const el = dv?.getPanel(id)?.view?.tab?.element;
  if (el && tooltips[id] && el.title !== tooltips[id]) el.title = tooltips[id];
}

function refreshReaderTooltip(id) {
  const state = states[id];
  if (!state) return;
  const base = baseTooltips[id];
  Promise.resolve(hooks.ontreepath?.({ lib: state.lib, bookId: state.bookId, path: state.path }))
    .then((tp) => {
      if (tp) {
        const segs = tp.split(" › ").filter(Boolean);
        tabTreePaths[id] = segs;
        if (tabChapterFlags[id]) {
          tabChapterParents[id] = segs.length > 1 ? segs[segs.length - 2] : "";
        }
        recomputeTabSubtitles();
      }
      if (base === undefined || baseTooltips[id] !== base || tooltips[id] === undefined) return;
      tooltips[id] = tp ? `${base}\n${tp}` : base;
      applyTooltip(id);
    })
    .catch(() => {});
}

const isSearchTab = (id) => typeof id === "string" && id.startsWith("search:");
const isAiChatTab = (id) => typeof id === "string" && id.startsWith("aichat:");
const isFolderTab = (id) => typeof id === "string" && id.startsWith("folder:");

function iconForTab(id, params = null) {
  if (isSearchTab(id) || id === "search") return "search";
  if (isAiChatTab(id)) return "sparkles";
  if (isFolderTab(id)) return "folder-open";
  const ds = docStates[id];
  if (ds?.contentType === "mindmap") return "mindmap";
  if (ds?.contentType === "whiteboard") return "whiteboard";
  const path = ds?.path ?? states[id]?.path ?? params?.path ?? "";
  const lower = String(path).toLowerCase();
  if (lower.endsWith(".mindmap")) return "mindmap";
  if (lower.endsWith(".whiteboard")) return "whiteboard";
  const bookId = ds?.bookId ?? states[id]?.bookId ?? params?.bookId ?? null;
  if (bookId) return "book";
  const libId = ds?.lib ?? states[id]?.lib ?? params?.lib ?? "";
  const lib = (hooks.libraries || []).find((l) => l.id === libId);
  if (lib && (lib.kind === "cbeta" || lib.kind === "html" || lib.kind === "zim")) return "book";
  return "file";
}

function syncTabView(id) {
  const view = tabViews.get(id);
  if (!view) return;
  const panel = dv?.getPanel(id);
  view.icon = iconForTab(id, panel?.params);
  if (panel?.title != null && view.title !== panel.title) {
    view.title = panel.title;
  }
}

function ancestorsForTab(panel) {
  const id = panel.id;
  const cached = tabTreePaths[id];
  if (cached?.length > 1) return cached.slice(0, -1);
  if (isFolderTab(id)) {
    const st = folderStates[id] || panel.params || {};
    const libTitle = (hooks.libraries || []).find((l) => l.id === st.lib)?.title || "";
    const parts = String(st.rel || "").split("/").filter(Boolean);
    const parents = parts.length > 0 ? parts.slice(0, -1) : [];
    return [libTitle, ...parents].filter(Boolean);
  }
  const st = states[id] || panel.params || {};
  const libTitle = (hooks.libraries || []).find((l) => l.id === st.lib)?.title || "";
  const parts = String(st.path || "").split("/").filter(Boolean);
  const parents = parts.length > 1 ? parts.slice(0, -1) : [];
  return [libTitle, ...parents].filter(Boolean);
}

function recomputeTabSubtitles() {
  if (!dv) return;
  const items = [];
  for (const p of dv.panels) {
    if (isSearchTab(p.id) || isAiChatTab(p.id) || p.id === "search") {
      const view = tabViews.get(p.id);
      if (view) view.subtitle = "";
      continue;
    }
    const title = p.title || "";
    const rawAncestors = ancestorsForTab(p);
    items.push({
      id: p.id,
      kind: isFolderTab(p.id) ? "folder" : "doc",
      title,
      ancestors: effectiveAncestors(title, rawAncestors),
      rawAncestors,
      immediateParent: rawAncestors.length > 0 ? rawAncestors[rawAncestors.length - 1] : "",
    });
  }
  const subs = computeDisambiguators(items);
  for (const item of items) {
    let sub = subs.get(item.id) || "";
    if (!sub && item.kind === "doc" && tabChapterFlags[item.id]) {
      // `is_chapter` only applies to leaf documents and only uses the immediate parent;
      // if the immediate parent has the same name as the document, deduplicate (no subtitle).
      const title = item.title.trim();
      const parent = (tabChapterParents[item.id] || item.immediateParent || "").trim();
      if (parent && parent !== title) {
        sub = parent;
      }
    }
    const view = tabViews.get(item.id);
    if (view && view.subtitle !== sub) view.subtitle = sub;
  }
}

function ensureTabTreePath(id, params = null) {
  if (!id || tabTreePaths[id] || isSearchTab(id) || isAiChatTab(id) || isFolderTab(id) || id === "search") return;
  const st = states[id] || params;
  if (!st?.lib || st.path == null) return;
  Promise.resolve(hooks.ontreepath?.({ lib: st.lib, bookId: st.bookId ?? null, path: st.path }))
    .then((tp) => {
      if (!tp || !dv?.getPanel(id)) return;
      tabTreePaths[id] = tp.split(" › ").filter(Boolean);
      recomputeTabSubtitles();
    })
    .catch(() => {});
}

function ensureTabChapterFlag(id, params = null, force = false) {
  if (!id || (!force && id in tabChapterFlags) || isSearchTab(id) || isAiChatTab(id) || isFolderTab(id) || id === "search") return;
  const st = states[id] || params;
  if (!st?.lib || st.path == null) return;
  api.propsGet(st.lib, st.bookId ?? null, st.path)
    .then((r) => {
      if (!dv?.getPanel(id)) return;
      const val = r?.own?.is_chapter?.[0] ?? r?.derived?.is_chapter?.[0] ?? null;
      tabChapterFlags[id] = val === "on";
      if (!tabChapterFlags[id]) delete tabChapterParents[id];
      recomputeTabSubtitles();
    })
    .catch(() => {});
}

export function refreshLibraryTabProps(lib) {
  if (!dv) return;
  for (const p of dv.panels) {
    if (isSearchTab(p.id) || isAiChatTab(p.id) || isFolderTab(p.id) || p.id === "search") continue;
    const st = states[p.id] || p.params;
    if (!lib || st?.lib === lib) {
      ensureTabChapterFlag(p.id, st, true);
    }
  }
}

function tabRenderer() {
  const element = document.createElement("div");
  element.style.height = "100%";
  let instance = null;
  let titleSub = null;
  let panelId = null;
  let tabState = null;
  return {
    element,
    init(params) {
      const api = params.api;
      panelId = api.id;
      const next = $state({
        icon: iconForTab(panelId, params.params),
        title: params.title || "",
        subtitle: "",
      });
      tabState = next;
      tabViews.set(panelId, tabState);
      titleSub = api.onDidTitleChange((e) => {
        tabState.title = e.title || "";
        recomputeTabSubtitles();
      });
      instance = mount(WorkspaceTab, {
        target: element,
        props: {
          tab: tabState,
          onclose: () => api.close(),
        },
      });
      ensureTabTreePath(panelId, params.params);
      ensureTabChapterFlag(panelId, params.params);
      recomputeTabSubtitles();
    },
    update(event) {
      if (!panelId || !tabState) return;
      tabState.icon = iconForTab(panelId, event.params);
      ensureTabTreePath(panelId, event.params);
      ensureTabChapterFlag(panelId, event.params);
      recomputeTabSubtitles();
    },
    dispose() {
      if (titleSub) titleSub.dispose();
      if (panelId && tabViews.get(panelId) === tabState) tabViews.delete(panelId);
      if (instance) unmount(instance);
    },
  };
}

function folderHistoryKey(lib, rel = "", key = "") {
  return `folder:${lib}|${rel || ""}|${key || ""}`;
}

function folderRenderer() {
  const element = document.createElement("div");
  element.className = "panel-host";
  let instance = null;
  let state = null;
  let panelApi = null;
  return {
    element,
    init(params) {
      panelApi = params.api;
      const prm = params.params || {};
      const next = $state({
        lib: prm.lib || "",
        rel: prm.rel || "",
        key: prm.key || "",
        title: prm.title || params.title || "",
        reload: 0,
      });
      state = next;
      folderStates[panelApi.id] = state;
      instance = mount(FolderPanel, {
        target: element,
        props: {
          p: state,
          getLibrary: (id) => (hooks.libraries || []).find((l) => l.id === id) || null,
          tabMenuItems: getTabMenuItems,
          onnavigate: (req, opts = {}) =>
            openFolder(req, { ...opts, panelId: opts?.newTab ? null : panelApi.id }),
          onopen: (req) => openVolume(req),
          onlocate: () =>
            hooks.onlocate?.({ lib: state.lib, rel: state.rel, key: state.key, isFolder: true }),
          onrules: (id) => hooks.onindexdialog?.(id, "rules"),
          ontitle: (t, tooltip) => {
            panelApi?.setTitle(t);
            state.title = t;
            tooltips[panelApi.id] = tooltip;
            applyTooltip(panelApi.id);
            if (panelApi?.isActive) ws.activeTab = { kind: "folder", title: t };
          },
        },
      });
    },
    update(event) {
      const q = event.params || {};
      if (!state) return;
      const nextLib = q.lib ?? state.lib;
      const nextRel = q.rel ?? "";
      const nextKey = q.key ?? "";
      const nextTitle = q.title ?? "";
      const same = nextLib === state.lib && nextRel === state.rel && nextKey === state.key;
      state.lib = nextLib;
      state.rel = nextRel;
      state.key = nextKey;
      if (nextTitle) {
        state.title = nextTitle;
        panelApi?.setTitle(nextTitle);
      }
      if (same || q.forceReload) state.reload += 1;
      scheduleSave();
    },
    dispose() {
      if (panelApi) {
        delete folderStates[panelApi.id];
        delete tooltips[panelApi.id];
        delete baseTooltips[panelApi.id];
      }
      if (instance) unmount(instance);
    },
  };
}

function aiChatRenderer() {
  const element = document.createElement("div");
  element.className = "panel-host";
  let instance = null;
  let panelApi = null;
  return {
    element,
    init(params) {
      panelApi = params.api;
      const prm = params.params || {};
      const st = {
        sessionId: prm.sessionId || null,
        title: params.title || "AI 助手",
      };
      aiChatStates[panelApi.id] = st;
      instance = mount(AiPanel, {
        target: element,
        props: {
          scopeKind: "chat",
          initialSessionId: st.sessionId,
          onOpenDoc: (req) => openVolume(req).catch((e) => hooks.onaction?.({ type: "error", text: String(e) })),
          onPopout: () => popOutAiChat(panelApi.id),
          onSessionChange: ({ sessionId, title }) => {
            st.sessionId = sessionId;
            if (title) {
              st.title = `AI：${title.slice(0, 14)}`;
              panelApi?.setTitle(st.title);
              if (panelApi?.isActive) ws.activeTab = { kind: "aichat", title: st.title };
            }
            panelApi?.updateParameters({ kind: "aichat", sessionId: st.sessionId });
            scheduleSave();
          },
        },
      });
      aiChatPanels.set(panelApi.id, instance);
    },
    update() {},
    dispose() {
      if (panelApi) {
        aiChatPanels.delete(panelApi.id);
        delete aiChatStates[panelApi.id];
      }
      if (instance) unmount(instance);
    },
  };
}

/** What of a search page is kept with its tab (and handed to a window). */
function searchSnapshot(st) {
  const x = $state.snapshot(st);
  return { kind: "search", query: x.query, phrase: x.phrase, library: x.lib, libraryPinned: x.libraryPinned, filters: x.filters, scopes: x.scopes, tab: x.tab, page: x.page, ran: x.ran };
}

function searchRenderer() {
  const element = document.createElement("div");
  element.className = "panel-host";
  let instance = null;
  let panelApi = null;
  // a hidden tab's element is taken out of the page, which resets scroll
  // positions: remember them while visible, put them back when shown
  const tops = new Map();
  element.addEventListener(
    "scroll",
    (e) => {
      if (element.isConnected && e.target instanceof HTMLElement) tops.set(e.target, e.target.scrollTop);
    },
    true,
  );
  return {
    element,
    init(params) {
      panelApi = params.api;
      const prm = params.params || {};
      const st = $state({
        query: prm.query || "",
        phrase: !!prm.phrase,
        lib: prm.library ?? null, // (not `lib`: a tab with that parameter belongs to a library)
        libraryPinned: !!prm.libraryPinned,
        filters: prm.filters || {},
        scopes: prm.scopes || [],
        tab: prm.tab || "scope",
        page: prm.page || 1,
        ran: !!prm.ran,
        autorun: !!prm.autorun, // search once when shown
        focusOnOpen: !!prm.focusOnOpen,
        rerun: 0, // +1: the range changed from outside, search again
        focus: 0, // +1: put the cursor in the search box
      });
      searchStates[panelApi.id] = st;
      panelApi.onDidVisibilityChange(({ isVisible }) => {
        if (!isVisible) return;
        requestAnimationFrame(() => {
          for (const [el, top] of tops) {
            if (!el.isConnected) tops.delete(el);
            else if (top && Math.abs(el.scrollTop - top) > 1) el.scrollTop = top;
          }
        });
      });
      instance = mount(SearchPage, {
        target: element,
        props: {
          s: st,
          get libraries() { return startState.libraries; },
          onopen: (req) => openVolume(req).catch((e) => hooks.onaction?.({ type: "error", text: String(e) })),
          onstate: () => {
            panelApi.updateParameters(searchSnapshot(st));
            scheduleSave();
          },
          ontitle: (t) => {
            panelApi.setTitle(t);
            if (panelApi?.isActive) ws.activeTab = { kind: "search", title: t };
          },
          onpopout: () => popOutSearch(panelApi.id),
          onsetup: (action) => hooks.onsearchsetup?.(action),
          onai: (req) => hooks.onai?.(req),
          onclip: (clips) => hooks.onaction?.({ type: "search-clip", clips }),
          onsearchresult: (sr) => {
            searchResults[panelApi.id] = sr;
            if (panelApi?.isActive) {
              ws.activeSearch = sr;
              ws.activeDoc = null;
            }
          },
        },
      });
    },
    update() {},
    dispose() {
      if (panelApi) {
        delete searchStates[panelApi.id];
        delete searchResults[panelApi.id];
      }
      if (instance) unmount(instance);
    },
  };
}

/** Workspaces saved before search pages had tabs of their own hold a `results` tab: it is closed at start. */
function oldResultsRenderer() {
  const element = document.createElement("div");
  return { element, init() {}, update() {}, dispose() {} };
}

function watermark() {
  const element = document.createElement("div");
  element.className = "dock-watermark";
  let instance = null;
  return {
    element,
    init() {
      instance = mount(StartPage, {
        target: element,
        props: {
          state: startState,
          actions: hooks.startActions || {},
        },
      });
    },
    dispose() {
      if (instance) {
        unmount(instance);
        instance = null;
      }
    },
  };
}

function tabMenu({ panel, group }) {
  const isSearch = isSearchTab(panel.id);
  const isAiChat = isAiChatTab(panel.id);
  const isFolder = isFolderTab(panel.id);
  const isReader = !isSearch && !isAiChat && !isFolder && panel.id !== "search";
  const where = group.api.location.type;
  const items = [
    { label: formatShortcut("close") ? `关闭（${formatShortcut("close")}）` : "关闭", action: () => panel.api.close() },
    {
      label: "关闭其他标签",
      action: () => group.panels.filter((x) => x !== panel).forEach((x) => x.api.close()),
    },
    "separator",
  ];
  if (where === "grid" && group.panels.length > 1) {
    items.push({ label: formatShortcut("split-right") ? `向右分栏（${formatShortcut("split-right")}）` : "向右分栏", action: () => split(panel, "right") });
    items.push({ label: formatShortcut("split-below") ? `向下分栏（${formatShortcut("split-below")}）` : "向下分栏", action: () => split(panel, "below") });
  }
  if (where === "floating") {
    items.push({ label: "停靠回主区", action: () => dockBack(panel) });
  } else {
    items.push({ label: "浮动", action: () => float(panel) });
  }
  if (isSearch) items.push({ label: "在新窗口打开", action: () => popOutSearch(panel.id) });
  if (isAiChat) items.push({ label: "在新窗口打开", action: () => popOutAiChat(panel.id) });
  if (isFolder) {
    items.push("separator", {
      label: "在目录树中定位",
      action: () => {
        const st = folderStates[panel.id] || panel.params || {};
        hooks.onlocate?.({ lib: st.lib, rel: st.rel || "", key: st.key || "", isFolder: true });
      },
    });
  }
  if (isReader) {
    items.push({ label: "在新窗口打开", action: () => popOut(panel) });
    items.push("separator");
    items.push({
      label: "在目录树中定位",
      action: () => {
        const i = infos[panel.id] || panel.params || {};
        hooks.onlocate?.({ lib: i.lib, bookId: i.bookId, path: i.path });
      },
    });
    for (const [label, tree] of [["复制原文件路径", false], ["复制目录树路径", true]]) {
      items.push({
        label,
        action: () => {
          const i = infos[panel.id] || panel.params || {};
          hooks.oncopypath?.({ lib: i.lib, bookId: i.bookId, path: i.path, title: panel.title, tree });
        },
      });
    }
    items.push({
      label: "查看原始（Raw）数据",
      action: () => {
        const i = infos[panel.id] || panel.params || {};
        openRaw({ lib: i.lib, bookId: i.bookId ?? null, path: i.path ?? null, title: panel.title });
      },
    });
  }
  return items;
}

/**
 * Return the tab context menu items for the panel containing `anchorEl`
 * (or the active panel when omitted), reusing the same `tabMenu` builder.
 */
export function getTabMenuItems(anchorEl = null) {
  const panel =
    (anchorEl && dv?.panels?.find((p) => p.view?.content?.element?.contains(anchorEl))) ||
    dv?.activePanel;
  if (!panel?.group) return null;
  return tabMenu({ panel, group: panel.group });
}

/**
 * Show the active tab's context menu at `(x, y)` (client coordinates), the
 * same menu a right-click on the tab itself builds. The reader's title link
 * uses it, so the menu is not defined twice.
 */
export function showTabMenuAt(x, y, anchorEl = null) {
  const panel =
    (anchorEl && dv?.panels?.find((p) => p.view?.content?.element?.contains(anchorEl))) ||
    dv?.activePanel;
  if (!panel) return;
  const tab =
    panel.view?.tab?.element?.closest?.(".dv-tab") ||
    [...(hostEl?.querySelectorAll(".dv-tab") || [])].find((el) => el.dataset?.tabPanelId === panel.id);
  if (!tab) return;
  tab.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2, clientX: x, clientY: y }));
}

/**
 * Bring the active tab into view. Tabs that do not fit stay in the strip but
 * are clipped (dockview lists them in a dropdown), so activating one of them
 * would otherwise leave its tab out of sight.
 */
function revealActiveTab(panel = dv?.activePanel) {
  const strip = panel?.group?.element?.querySelector(".dv-tabs-container");
  if (!strip) return;
  const tab = [...strip.children].find((el) => el.dataset?.tabPanelId === panel.id);
  if (!tab) return;
  const left = tab.offsetLeft;
  const right = left + tab.offsetWidth;
  if (left < strip.scrollLeft) strip.scrollLeft = left;
  else if (right > strip.scrollLeft + strip.clientWidth) strip.scrollLeft = right - strip.clientWidth;
}

/** Float a tab over the workspace, at a size large enough to read. */
function float(panel) {
  const box = hostEl?.getBoundingClientRect() || { width: 1000, height: 700 };
  const width = Math.max(420, Math.round(box.width * 0.45));
  const height = Math.max(360, Math.round(box.height * 0.7));
  dv.addFloatingGroup(panel, { x: Math.round(box.width - width - 40), y: 40, width, height });
}

/** Move a tab into a new group beside (or below) its group, for comparing. */
function split(panel, direction) {
  const g = dv.addGroup({ referenceGroup: panel.group, direction });
  panel.api.moveTo({ group: g, position: "center" });
}

function dockBack(panel) {
  const target = dv.groups.find((g) => g.api.location.type === "grid" && g !== panel.group);
  if (target) panel.api.moveTo({ group: target, position: "center" });
  else panel.api.moveTo({ position: "right" });
}

// ------------------------------------------------------------ pop-out windows

function popoutUrl(info) {
  return "/?popout=" + encodeURIComponent(JSON.stringify(info));
}

async function createPopout({ tab, lib, nodeId = null, bookId, path, title }) {
  const label = labelFor(tab);
  const existing = await WebviewWindow.getByLabel(label);
  if (existing) {
    await existing.setFocus();
    return;
  }
  const saved = getByDoc(progress, { lib, nodeId, path }, tab) || {};
  new WebviewWindow(label, {
    url: popoutUrl({ tab, lib, nodeId, bookId, path, lb: saved.lb || null, mode: saved.mode || defaultMode, title }),
    title: `${title} — Smart Library`,
    width: 960,
    height: 860,
  });
  popouts[tab] = { label, lib, nodeId, bookId, path, title };
  scheduleSave();
}

async function popOut(panel) {
  const prm = panel.params || {};
  const st = states[panel.id];
  const nodeId = st?.nodeId ?? prm.nodeId ?? null;
  const path = st?.path ?? prm.path;
  const title = panel.title || path;
  try {
    await prepareClose([panel.id]);
  } catch (e) {
    hooks.onaction?.({ type: "error", text: e.message });
    return;
  }
  closePrepared(panel);
  await createPopout({ tab: panel.id, lib: prm.lib, nodeId, bookId: prm.bookId, path, title });
}

/** A document's original file, read-only, in a window of its own. */
function openRaw(info) {
  new WebviewWindow(`raw-win-${Date.now()}-${++rawWinSeq}`, {
    url: "/?raw=" + encodeURIComponent(JSON.stringify(info)),
    title: `${info.title || "原始数据"} — 原始数据 — Smart Library`,
    width: 1000,
    height: 860,
  });
}

/** A search tab into a window of its own (not kept after a restart). */
async function popOutSearch(id) {
  const st = searchStates[id];
  if (!st) return;
  const info = searchSnapshot(st);
  dv.getPanel(id)?.api.close();
  scheduleSave();
  new WebviewWindow(`search-win-${Date.now()}-${++searchWinSeq}`, {
    url: "/?search=" + encodeURIComponent(JSON.stringify(info)),
    title: "全文搜索 — Smart Library",
    width: 1100,
    height: 820,
  });
}

/** A standalone AI chat tab into a window of its own. */
export async function popOutAiChat(id) {
  const inst = aiChatPanels.get(id);
  let saved = null;
  if (inst?.flushBeforeClose) {
    try {
      saved = await inst.flushBeforeClose();
    } catch (e) {
      dv?.getPanel(id)?.api.setActive();
      hooks.onaction?.({
        type: "error",
        text: `保存当前对话失败，已取消在新窗口打开：${e?.message || e}`,
      });
      return;
    }
  }
  const st = aiChatStates[id];
  const info = {
    sessionId: saved?.sessionId || st?.sessionId || null,
    title: st?.title || "AI 助手",
  };
  dv?.getPanel(id)?.api.close();
  scheduleSave();
  new WebviewWindow(`aichat-win-${Date.now()}-${++aiChatWinSeq}`, {
    url: "/?aichat=" + encodeURIComponent(JSON.stringify(info)),
    title: `${info.title} — Smart Library`,
    width: 760,
    height: 820,
  });
}

function listenToPopouts() {
  listen("popout-progress", (e) => recordProgress(e.payload.tab, e.payload.lb, e.payload.mode));
  listen("popout-relocate", (e) => {
    const w = popouts[e.payload.tab];
    if (!w) return;
    if (e.payload.path) w.path = e.payload.path;
    if (e.payload.nodeId) w.nodeId = e.payload.nodeId;
    scheduleSave();
  });
  listen("popout-closed", (e) => {
    const w = popouts[e.payload.tab];
    readyPopouts.delete(e.payload.tab);
    delete popouts[e.payload.tab];
    scheduleSave();
    if (w) {
      api.recentBump(w.lib, w.path, w.nodeId || null).then(() => emit("data-changed").catch(() => {})).catch(() => {});
    }
  });
  listen("popout-dock", (e) => {
    const q = e.payload;
    readyPopouts.delete(q.tab);
    delete popouts[q.tab];
    openVolume({ lib: q.lib, nodeId: q.nodeId || null, bookId: q.bookId, path: q.path, lb: q.lb });
  });
  listen("popout-ready", (e) => readyPopouts.add(e.payload.tab));
  listen("popout-open", async (e) => {
    // from a reader or search window: the document opens here, so show this window
    const w = getCurrentWindow();
    await w.unminimize().catch(() => {});
    await w.setFocus().catch(() => {});
    openVolume(e.payload).catch((err) => hooks.onaction?.({ type: "error", text: String(err) }));
  });
  listen("search-dock", (e) => openSearch({ ...e.payload, autorun: !!e.payload.ran, fresh: true }));
  listen("search-setup", async ({ payload }) => {
    const win = getCurrentWindow();
    await win.unminimize().catch(() => {});
    await win.setFocus().catch(() => {});
    hooks.onsearchsetup?.(payload);
  });
  listen("aichat-dock", async (e) => {
    const w = getCurrentWindow();
    await w.unminimize().catch(() => {});
    await w.setFocus().catch(() => {});
    if (hooks.onaidock) hooks.onaidock(e.payload || {});
    else openAiChat({ sessionId: e.payload?.sessionId || null, title: e.payload?.title || "AI 助手" });
  });
}

// ------------------------------------------------------------ public

/** Refresh tooltips of all open reading tabs and reload open folder tabs of a library
 *  (e.g. after renaming a library or any ancestor folder/node). */
export function refreshLibraryTooltips(lib) {
  for (const [id, st] of Object.entries(states)) {
    if (st.lib === lib) refreshReaderTooltip(id);
  }
  for (const st of Object.values(folderStates)) {
    if (st.lib === lib) st.reload += 1;
  }
}

export function setLibraries(libs) {
  const prev = new Map((hooks.libraries || []).map((l) => [l.id, l.title]));
  hooks.libraries = libs || [];
  const renamed = new Set();
  for (const l of hooks.libraries) {
    const oldTitle = prev.get(l.id);
    if (oldTitle !== undefined && oldTitle !== l.title) renamed.add(l.id);
  }
  if (dv) {
    for (const p of dv.panels) syncTabView(p.id);
    recomputeTabSubtitles();
  }
  if (!renamed.size) return;
  for (const lib of renamed) {
    for (const [id, segs] of Object.entries(tabTreePaths)) {
      const oldTitle = prev.get(lib);
      const newTitle = hooks.libraries.find((l) => l.id === lib)?.title;
      if (oldTitle && newTitle && segs[0] === oldTitle) segs[0] = newTitle;
    }
    refreshLibraryTooltips(lib);
  }
  recomputeTabSubtitles();
  for (const st of Object.values(searchStates)) {
    if (!st.scopes?.length) continue;
    let changed = false;
    const next = st.scopes.map((sc) => {
      if (!renamed.has(sc.lib)) return sc;
      const oldTitle = prev.get(sc.lib);
      const newTitle = hooks.libraries.find((l) => l.id === sc.lib)?.title;
      if (!oldTitle || !newTitle) return sc;
      if (sc.label === oldTitle) {
        changed = true;
        return { ...sc, label: newTitle };
      }
      if (sc.label?.startsWith(`${oldTitle} › `)) {
        changed = true;
        return { ...sc, label: `${newTitle}${sc.label.slice(oldTitle.length)}` };
      }
      return sc;
    });
    if (changed) st.scopes = next;
  }
}

/** Create the dockview in `element` and restore the saved workspace. */
export async function init(element, h) {
  hooks = h;
  hostEl = element;
  dv = createDockview(element, {
    className: "dockview-theme-light sl-dock",
    defaultTabComponent: "sl-tab",
    createTabComponent: () => tabRenderer(),
    createComponent: (opts) =>
      opts.name === "search"
        ? searchRenderer()
        : opts.name === "aichat"
          ? aiChatRenderer()
          : opts.name === "folder"
            ? folderRenderer()
            : opts.name === "results"
              ? oldResultsRenderer()
              : readerRenderer(),
    createWatermarkComponent: watermark,
    getTabContextMenuItems: tabMenu,
  });
  dv.onDidLayoutChange(() => {
    scheduleSave();
    for (const id of Object.keys(tooltips)) applyTooltip(id);
    recomputeTabSubtitles();
  });
  const refreshEmpty = () => (ws.empty = dv.panels.length === 0);
  // the document being read = the last active reader (the results tab and
  // an empty workspace keep / clear it)
  dv.onDidActivePanelChange((e) => {
    const panel = e?.panel; // the event is { panel, origin }; panel is undefined when nothing is active
    // Ignore Dockview's intermediate auto-activation while we are redirecting
    // a closed active tab back to the previous MRU tab.
    if (pendingCloseTarget && panel?.id !== pendingCloseTarget) {
      return;
    }
    if (panel?.id === pendingCloseTarget) {
      pendingCloseTarget = null;
    }
    lastActiveId = panel?.id ?? null;
    if (!restoring && panel) touchActivation(panel.id);
    if (panel && isSearchTab(panel.id)) lastSearchId = panel.id;
    recordViewHistory(panel);
    const isReaderPanel = panel && !isSearchTab(panel.id) && !isAiChatTab(panel.id) && !isFolderTab(panel.id) && panel.id !== "search";
    // a restored tab that was never shown has no document info yet: its parameters have it
    const i = isReaderPanel
      ? infos[panel.id] || (panel.params?.lib ? { title: panel.title, lib: panel.params.lib, nodeId: panel.params.nodeId ?? null, path: panel.params.path, bookId: panel.params.bookId ?? null, author: "" } : null)
      : null;
    if (i) ws.current = { ...i, title: panel.title || i.title };
    else if (!panel || !dv.panels.some((x) => infos[x.id])) ws.current = null;

    if (panel && isSearchTab(panel.id)) {
      ws.activeTab = { kind: "search", title: panel.title || "全文搜索" };
      ws.activeDoc = null;
      ws.activeSearch = searchResults[panel.id] || null;
    } else if (panel && isAiChatTab(panel.id)) {
      ws.activeTab = { kind: "aichat", title: panel.title || "AI 助手" };
      ws.activeDoc = null;
      ws.activeSearch = null;
    } else if (panel && isFolderTab(panel.id)) {
      ws.activeTab = { kind: "folder", title: panel.title || "目录" };
      ws.activeDoc = null;
      ws.activeSearch = null;
    } else if (panel && i) {
      ws.activeTab = { kind: "doc" };
      ws.activeDoc = docStates[panel.id] || null;
      ws.activeSearch = null;
    } else {
      ws.activeTab = panel ? { kind: "other", title: panel.title || "" } : null;
      ws.activeDoc = null;
      ws.activeSearch = null;
    }
    if (panel && states[panel.id]) {
      states[panel.id].check = (states[panel.id].check ?? 0) + 1;
    }
    if (!restoring && panel) {
      if (isFolderTab(panel.id)) {
        const fs = folderStates[panel.id] || panel.params;
        if (fs?.lib) hooks.onactivetab?.({ lib: fs.lib, rel: fs.rel || "", key: fs.key || "", isFolder: true });
      } else if (i?.lib && i.path != null) {
        hooks.onactivetab?.({ lib: i.lib, bookId: i.bookId ?? null, path: i.path });
      }
    }
    requestAnimationFrame(() => revealActiveTab(panel));
  });
  dv.onDidAddPanel((panel) => {
    refreshEmpty();
    if (panel?.id) {
      ensureTabTreePath(panel.id, panel.params);
      ensureTabChapterFlag(panel.id, panel.params);
    }
    recomputeTabSubtitles();
  });
  dv.onDidRemovePanel((panel) => {
    const wasActive = panel?.id != null && panel.id === lastActiveId;
    const closedGroupId = panel?.group?.id ?? null;
    if (panel?.id) {
      dropActivation(panel.id);
      delete tabTreePaths[panel.id];
      delete tabChapterFlags[panel.id];
      delete tabChapterParents[panel.id];
    }
    if (wasActive) lastActiveId = null;

    refreshEmpty();
    recomputeTabSubtitles();
    if (ws.current && (panel.id === docKey(ws.current) || sameDoc(panel.params, ws.current))) {
      ws.current = null;
    }
    if (dv.panels.length === 0) {
      pendingCloseTarget = null;
      ws.activeTab = null;
      ws.activeDoc = null;
      ws.activeSearch = null;
    } else if (!restoring && wasActive) {
      const next = pickNextActiveAfterClose(closedGroupId);
      if (next) {
        const targetId = next.id;
        pendingCloseTarget = targetId;
        queueMicrotask(() => {
          const target = dv?.getPanel(targetId);
          if (!target) {
            if (pendingCloseTarget === targetId) pendingCloseTarget = null;
            return;
          }
          if (dv.activePanel?.id === targetId) {
            if (pendingCloseTarget === targetId) pendingCloseTarget = null;
            lastActiveId = targetId;
            touchActivation(targetId);
            return;
          }
          target.api.setActive();
        });
      }
    }
    if (!restoring && !isFolderTab(panel?.id) && panel?.params?.lib && panel?.params?.path != null) {
      const { lib, path, nodeId } = panel.params;
      const tabId = panel.id;
      queueMicrotask(() => {
        if (!popouts[tabId]) {
          api.recentBump(lib, path, nodeId || null).then(() => emit("data-changed").catch(() => {})).catch(() => {});
        }
      });
    }
  });
  listenToPopouts();

  const saved = await api.loadWorkspace().catch(() => null);
  if (saved && saved.version === 1) {
    // CBETA paths of version 1 belong to the library `cbeta` (migrated
    // registry); the layout is rebuilt by the user
    progress = Object.fromEntries(Object.entries(saved.progress || {}).map(([k, v]) => [`cbeta|${k}`, v]));
    defaultMode = saved.defaultMode || "para";
  } else if (saved && (saved.version === 2 || saved.version === WORKSPACE_VERSION)) {
    const libs = h.libraries || [];
    const known = new Set(libs.map((l) => l.id));
    const fallbackMap = new Map();
    for (const l of libs) {
      for (const fb of l.id_fallbacks || []) {
        if (fb && !known.has(fb)) fallbackMap.set(fb, l.id);
      }
    }
    const resolveLib = (id) => (typeof id === "string" ? fallbackMap.get(id) ?? id : id);

    // When upgrading from workspace v2 (lib|path) to v3 (lib|nodeId), or retrying
    // unresolved entries left over from a previous startup while a library was
    // offline, batch-resolve any document references still missing `nodeId`.
    const v2TabMap = new Map(); // oldTabId -> { tab, nodeId, path, bookId }
    {
      const isV2 = saved.version === 2;
      const reqs = [];
      const seenReq = new Set();
      const enqueue = (lib, path, bookId = null) => {
        const l = resolveLib(lib);
        if (!l || !known.has(l) || !path) return;
        const key = `${l}|${path}`;
        if (seenReq.has(key)) return;
        seenReq.add(key);
        reqs.push({ lib: l, path, book_id: bookId ?? null });
      };
      for (const k of Object.keys(saved.progress || {})) {
        const sep = k.indexOf("|");
        if (sep <= 0) continue;
        const rest = k.slice(sep + 1);
        if (isV2 || (!/^n[0-9a-f]{16}$/i.test(rest) && (rest.includes("/") || rest.includes("\\") || rest.includes(".")))) {
          enqueue(k.slice(0, sep), rest);
        }
      }
      for (const x of saved.viewHistory || []) {
        if (x && x.kind !== "folder" && x.lib && x.path && !x.nodeId) enqueue(x.lib, x.path, x.bookId);
      }
      for (const p of Object.values(saved.layout?.panels || {})) {
        if (p?.params?.lib && p?.params?.path && p?.params?.kind !== "folder" && !p?.params?.nodeId) {
          enqueue(p.params.lib, p.params.path, p.params.bookId);
        }
      }
      for (const w of Object.values(saved.popouts || {})) {
        if (w?.lib && w?.path && !w?.nodeId) enqueue(w.lib, w.path, w.bookId);
      }
      if (reqs.length > 0) {
        const resolved = await api.resolveNodes(reqs).catch(() => []);
        for (let i = 0; i < reqs.length; i++) {
          const r = resolved[i];
          if (r?.resolved && r.node_id) {
            const oldKey = `${reqs[i].lib}|${reqs[i].path}`;
            v2TabMap.set(oldKey, {
              tab: `${r.lib}|${r.node_id}`,
              nodeId: r.node_id,
              path: r.path || reqs[i].path,
              bookId: r.book_id ?? reqs[i].book_id,
            });
          }
        }
      }
    }

    const remapTabId = (tabId) => {
      if (typeof tabId !== "string") return tabId;
      const sep = tabId.indexOf("|");
      if (sep <= 0) return tabId;
      const oldLib = tabId.slice(0, sep);
      const nextLib = resolveLib(oldLib);
      const normalized = nextLib !== oldLib ? `${nextLib}${tabId.slice(sep)}` : tabId;
      return v2TabMap.get(normalized)?.tab ?? normalized;
    };

    const rawProgress = saved.progress || {};
    progress = {};
    for (const [k, v] of Object.entries(rawProgress)) {
      progress[remapTabId(k)] = v;
    }
    defaultMode = saved.defaultMode || "para";
    if (Array.isArray(saved.viewHistory)) {
      const normalized = saved.viewHistory
        .map((x) => (x && typeof x.lib === "string" ? { ...x, lib: resolveLib(x.lib) } : x))
        .map((x) => {
          // Preserve saved positions until the cursor has been remapped.
          if (!x || typeof x.lib !== "string" || !known.has(x.lib) || (x.kind !== "folder" && x.path == null)) return null;
          if (x.kind === "folder") {
            return {
              kind: "folder",
              tab: folderHistoryKey(x.lib, x.rel || "", x.key || ""),
              lib: x.lib,
              rel: x.rel || "",
              key: x.key || "",
              title: x.title || "",
            };
          }
          const upgraded = !x.nodeId ? v2TabMap.get(`${x.lib}|${x.path}`) : null;
          const nodeId = x.nodeId || upgraded?.nodeId || null;
          const path = upgraded?.path || x.path;
          return {
            tab: docKey({ lib: x.lib, nodeId, path }),
            lib: x.lib,
            nodeId,
            bookId: x.bookId ?? upgraded?.bookId ?? null,
            path,
            title: x.title || "",
            ...(typeof x.parentTitle === "string" ? { parentTitle: x.parentTitle } : {}),
            ...(typeof x.reversePath === "string" ? { reversePath: x.reversePath } : {}),
          };
        });
      // Collapse consecutive duplicates (e.g. left over from earlier versions)
      // while keeping `viewIndex` pointing at the corresponding surviving entry.
      const rawIdx = Number.isInteger(saved.viewIndex) ? saved.viewIndex : normalized.length - 1;
      const clampedRawIdx = normalized.length ? Math.max(0, Math.min(rawIdx, normalized.length - 1)) : -1;
      const deduped = [];
      let mappedIdx = -1;
      for (let i = 0; i < normalized.length; i++) {
        const item = normalized[i];
        if (item && !sameViewHistoryEntry(deduped.at(-1), item)) {
          deduped.push(item);
        }
        if (i === clampedRawIdx) mappedIdx = deduped.length - 1;
      }
      if (deduped.length > MAX_VIEW_HISTORY) {
        const drop = deduped.length - MAX_VIEW_HISTORY;
        viewHistory = deduped.slice(drop);
        viewIndex = Math.max(0, mappedIdx - drop);
      } else {
        viewHistory = deduped;
        viewIndex = deduped.length ? Math.max(0, mappedIdx) : -1;
      }
      if (deduped.length !== normalized.length) scheduleSave();
    }
    restoring = true;
    try {
      if (saved.layout) {
        let layoutToRestore = saved.layout;
        if ((fallbackMap.size > 0 || v2TabMap.size > 0) && layoutToRestore?.panels && typeof layoutToRestore.panels === "object") {
          const cloned = JSON.parse(JSON.stringify(layoutToRestore));
          const idRename = new Map();
          const nextPanels = {};
          for (const [pid, p] of Object.entries(cloned.panels)) {
            if (p?.params?.lib) p.params.lib = resolveLib(p.params.lib);
            const up =
              p?.params?.lib && p?.params?.path && !p?.params?.nodeId
                ? v2TabMap.get(`${p.params.lib}|${p.params.path}`)
                : null;
            if (up) {
              p.params.nodeId = up.nodeId;
              p.params.path = up.path;
              p.id = up.tab;
              idRename.set(pid, up.tab);
              nextPanels[up.tab] = p;
            } else {
              nextPanels[pid] = p;
            }
          }
          cloned.panels = nextPanels;
          if (idRename.size > 0) {
            const rewriteNode = (n) => {
              if (!n || typeof n !== "object") return;
              if (Array.isArray(n.views)) n.views = n.views.map((v) => idRename.get(v) ?? v);
              if (typeof n.activeView === "string" && idRename.has(n.activeView)) n.activeView = idRename.get(n.activeView);
              if (n.data) rewriteNode(n.data);
              if (Array.isArray(n.data)) n.data.forEach(rewriteNode);
            };
            rewriteNode(cloned.grid?.root);
            if (Array.isArray(cloned.floatingGroups)) cloned.floatingGroups.forEach((g) => rewriteNode(g.data));
          }
          layoutToRestore = cloned;
        }
        dv.fromJSON(layoutToRestore);
      }
    } catch (e) {
      console.warn("restore layout", e);
      dv.clear();
    }
    // the old single results tab is gone; tabs of unbound libraries are dropped
    dv.getPanel("search")?.api.close();
    for (const panel of dv.panels) {
      if (isSearchTab(panel.id)) searchSeq = Math.max(searchSeq, Number(panel.id.slice(7)) || 0);
      if (isAiChatTab(panel.id)) aiChatSeq = Math.max(aiChatSeq, Number(panel.id.slice(7)) || 0);
      if (isFolderTab(panel.id) && panel.id !== FOLDER_BROWSE_ID) folderSeq = Math.max(folderSeq, Number(panel.id.slice(7)) || 0);
    }
    for (const panel of [...dv.panels]) {
      const lib = panel.params?.lib;
      if (lib && !known.has(lib)) panel.api.close();
    }
    restoring = false;
    if (saved.version === 2 || v2TabMap.size > 0) scheduleSave();
    for (const [tab, w] of Object.entries(saved.popouts || {})) {
      const nextLib = resolveLib(w.lib);
      const up = w?.path && !w?.nodeId ? v2TabMap.get(`${nextLib}|${w.path}`) : null;
      if (known.has(nextLib)) {
        await createPopout({
          tab: up?.tab ?? remapTabId(tab),
          ...w,
          lib: nextLib,
          nodeId: w.nodeId || up?.nodeId || null,
          path: up?.path || w.path,
        });
      }
    }
  }
  refreshEmpty();
  syncHistoryButtons();
  if (dv.activePanel) {
    lastActiveId = dv.activePanel.id;
    touchActivation(dv.activePanel.id);
    recordViewHistory(dv.activePanel);
  }
}

/**
 * Open a document: focus its tab (or pop-out window) if it is open, else
 * open a new tab in the active group. CBETA: `bookId` (+ `path` of a
 * volume); HTML libraries: `path` of the article. `lb` jumps to a line or
 * paragraph; `query`/`phrase` highlight the hits.
 */
export async function openVolume({ lib, nodeId = null, bookId = null, path = null, lb = null, query = null, phrase = false }) {
  const id = await api.resolveNode(lib, bookId, path, nodeId);
  api.recentTouch(id.lib, id.path, id.book_id, id.title, id.node_id || null).then(() => {
      ws.opened++;
      emit("data-changed").catch(() => {});
    }).catch(() => {});
  const popoutEntry = popouts[id.tab] || Object.values(popouts).find((w) => sameDoc(w, id)) || null;
  if (popoutEntry) {
    const w = await WebviewWindow.getByLabel(popoutEntry.label);
    if (w) {
      await w.unminimize().catch(() => {});
      await w.setFocus();
      await emitTo(popoutEntry.label, "popout-jump", { lb, query, phrase });
      return;
    }
    for (const [k, v] of Object.entries(popouts)) {
      if (v === popoutEntry) delete popouts[k];
    }
  }
  const panel = dv.getPanel(id.tab) || dv.panels.find((p) => !isFolderTab(p.id) && sameDoc(p.params, id)) || null;
  if (panel) {
    panel.api.setActive();
    panel.api.updateParameters({ target: lb, query, phrase });
    if (states[panel.id]) states[panel.id].check = (states[panel.id].check ?? 0) + 1;
    return;
  }
  dv.addPanel({
    id: id.tab,
    component: "reader",
    title: id.title,
    params: { lib: id.lib, nodeId: id.node_id || null, bookId: id.book_id, path: id.path, target: lb, query, phrase },
  });
}

/**
 * Open a folder / library root in a directory card tab. By default reuses the
 * active folder tab (or the shared `folder:browse` tab) so browsing folders
 * does not flood the tab strip, while leaving standard document tabs untouched.
 * Pass `newTab: true` (e.g. Ctrl/middle-click) to open an independent folder tab.
 */
export function openFolder({ lib, rel = "", key = "", title = "" }, { newTab = false, panelId = null, recordHistory = true } = {}) {
  if (!dv || !lib) return null;
  const libObj = (hooks.libraries || []).find((l) => l.id === lib);
  const label = title || (rel ? rel.split("/").filter(Boolean).pop() : "") || libObj?.title || lib;
  let target = null;
  if (!newTab) {
    if (panelId && isFolderTab(panelId)) target = dv.getPanel(panelId);
    if (!target && isFolderTab(dv.activePanel?.id)) target = dv.activePanel;
    if (!target) target = dv.getPanel(FOLDER_BROWSE_ID);
  }
  const params = { kind: "folder", lib, rel: rel || "", key: key || "", title: label };
  if (target) {
    // Activation records the folder immediately, so install the destination first.
    target.api.updateParameters(params);
    target.api.setTitle(label);
    target.api.setActive();
    if (recordHistory) recordFolderHistory({ lib, rel: rel || "", key: key || "", title: label });
    return target.id;
  }
  const id = !newTab && !dv.getPanel(FOLDER_BROWSE_ID) ? FOLDER_BROWSE_ID : `folder:${++folderSeq}`;
  dv.addPanel({
    id,
    component: "folder",
    title: label,
    params,
  });
  if (recordHistory) recordFolderHistory({ lib, rel: rel || "", key: key || "", title: label });
  return id;
}

/** Reload all open folder tabs belonging to `lib` (e.g. after files change). */
export function refreshFolderTabs(lib) {
  for (const st of Object.values(folderStates)) {
    if (!lib || st.lib === lib) st.reload += 1;
  }
}

/**
 * Add text to a note that is being edited in a tab: it goes to the editor
 * (saving the editor later must not lose it). False when it is not edited.
 */
/** Close the tab being read. */
export function closeActive() {
  dv?.activePanel?.api.close();
}

/** Move the active tab into a new split group ("right" or "below"). */
export function splitActive(direction) {
  const panel = dv?.activePanel;
  if (!panel) return false;
  const group = panel.group;
  if (!group || group.api.location.type !== "grid" || group.panels.length <= 1) return false;
  split(panel, direction);
  return true;
}

/** Pop the active tab out into its own window, when supported. */
export function popOutActive() {
  const panel = dv?.activePanel;
  if (!panel) return false;
  if (isSearchTab(panel.id)) { popOutSearch(panel.id); return true; }
  if (isAiChatTab(panel.id)) { popOutAiChat(panel.id); return true; }
  if (isFolderTab(panel.id) || panel.id === "search") return false;
  popOut(panel);
  return true;
}

let snapshotSeq = 0;

/** Open the snapshot dialog for the currently active document tab, if writable. */
export function openActiveSnapshot() {
  const panel = dv?.activePanel;
  if (!panel) return false;
  const st = states[panel.id];
  if (!st || !docStates[panel.id]?.writable) return false;
  st.snapshotSeq = ++snapshotSeq;
  return true;
}

/** The next (1) or previous (-1) tab, round the list. */
export function cycleTab(delta) {
  const list = dv?.panels ?? [];
  if (list.length < 2) return;
  const i = list.indexOf(dv.activePanel);
  list[(i + delta + list.length) % list.length].api.setActive();
}

function sameViewHistoryEntry(a, b) {
  if (!a || !b) return false;
  if (a.tab && a.tab === b.tab) return true;
  if (a.kind === "folder" || b.kind === "folder") return false;
  return sameDoc(a, b);
}

function recordFolderHistory({ lib, rel = "", key = "", title = "" }) {
  if (restoring || navigatingHistory || !lib) return;
  const tab = folderHistoryKey(lib, rel, key);
  if (viewIndex >= 0 && viewHistory[viewIndex]?.tab === tab) return;
  viewHistory = viewHistory.slice(0, viewIndex + 1);
  viewHistory.push({ kind: "folder", tab, lib, rel, key, title });
  if (viewHistory.length > MAX_VIEW_HISTORY) {
    viewHistory.shift();
  }
  viewIndex = viewHistory.length - 1;
  syncHistoryButtons();
  scheduleSave();
}

function recordViewHistory(panel) {
  if (restoring || navigatingHistory || !panel) return;
  if (isFolderTab(panel.id)) {
    const st = folderStates[panel.id] || panel.params || {};
    if (st.lib) recordFolderHistory({ lib: st.lib, rel: st.rel || "", key: st.key || "", title: panel.title || st.title || "" });
    return;
  }
  const ref = docRef(panel?.params);
  if (!ref || ref.path == null) return;
  const tab = docKey(ref);
  const knownParent = infos[panel.id]?.parentTitle ?? infos[tab]?.parentTitle ?? tabChapterParents[panel.id];
  const tp = tabTreePaths[panel.id] || tabTreePaths[tab];
  const knownReverse = tp?.length >= 2 ? tp.slice(0, -1).reverse().join(" ‹ ") : undefined;
  const entry = {
    tab,
    ...ref,
    title: panel.title || infos[panel.id]?.title || infos[tab]?.title || "",
    ...(typeof knownParent === "string" ? { parentTitle: knownParent } : {}),
    ...(typeof knownReverse === "string" ? { reversePath: knownReverse } : {}),
  };
  const cur = viewIndex >= 0 ? viewHistory[viewIndex] : null;
  if (sameViewHistoryEntry(cur, entry)) {
    let updated = false;
    if (ref.nodeId && !cur.nodeId) {
      cur.nodeId = ref.nodeId;
      cur.tab = tab;
      updated = true;
    }
    if (typeof knownParent === "string" && cur.parentTitle !== knownParent) {
      cur.parentTitle = knownParent;
      updated = true;
    }
    if (typeof knownReverse === "string" && cur.reversePath !== knownReverse) {
      cur.reversePath = knownReverse;
      updated = true;
    }
    if (updated) scheduleSave();
    return;
  }
  viewHistory = viewHistory.slice(0, viewIndex + 1);
  viewHistory.push(entry);
  if (viewHistory.length > MAX_VIEW_HISTORY) {
    viewHistory.shift();
  }
  viewIndex = viewHistory.length - 1;
  syncHistoryButtons();
  scheduleSave();
}

/** Enable the back / forward arrows of the sidebar's view navigation. */
function syncHistoryButtons() {
  ws.canBack = viewHistory.length > 0 && viewIndex > 0;
  ws.canForward = viewIndex >= 0 && viewIndex < viewHistory.length - 1;
}

async function activateHistoryEntry(entry) {
  if (entry.kind === "folder") {
    const exists = (hooks.libraries || []).some((l) => l.id === entry.lib);
    if (!exists) return false;
    openFolder(
      { lib: entry.lib, rel: entry.rel || "", key: entry.key || "", title: entry.title || "" },
      { newTab: false, recordHistory: false },
    );
    return true;
  }
  const popoutPair =
    (popouts[entry.tab] ? [entry.tab, popouts[entry.tab]] : null) ||
    Object.entries(popouts).find(([, w]) => sameDoc(w, entry));
  if (popoutPair) {
    const [popKey, popInfo] = popoutPair;
    const w = await WebviewWindow.getByLabel(popInfo.label);
    if (w) {
      await w.unminimize().catch(() => {});
      await w.setFocus();
      return true;
    }
    delete popouts[popKey];
  }
  const panel = dv?.getPanel(entry.tab) || dv?.panels.find((p) => !isFolderTab(p.id) && sameDoc(p.params, entry));
  if (panel) {
    panel.api.setActive();
    return true;
  }
  try {
    await api.openNode(entry.lib, entry.bookId, entry.path, null, false, entry.nodeId ?? null);
    await openVolume({ lib: entry.lib, nodeId: entry.nodeId ?? null, bookId: entry.bookId, path: entry.path });
    return true;
  } catch {
    return false;
  }
}

/** Navigate document view history: `-1` for previous view, `+1` for next view. */
export async function navigateHistory(delta) {
  if (!dv || navigatingHistory || !viewHistory.length) return false;
  navigatingHistory = true;
  try {
    let idx = viewIndex + delta;
    while (idx >= 0 && idx < viewHistory.length) {
      const entry = viewHistory[idx];
      if (await activateHistoryEntry(entry)) {
        viewIndex = idx;
        scheduleSave();
        return true;
      }
      viewHistory.splice(idx, 1);
      scheduleSave();
      if (delta < 0) {
        if (viewIndex > idx) viewIndex -= 1;
        idx -= 1;
      }
    }
    return false;
  } finally {
    navigatingHistory = false;
    syncHistoryButtons();
  }
}

/**
 * The view history for the "视图历史" dialog, newest first: what each entry
 * is, and which one is the view being read now (`index` is the position in
 * the history, so a row can be picked directly).
 */
export function viewHistorySnapshot() {
  const items = viewHistory.map((e, index) => {
    const libObj = (hooks.libraries || []).find((l) => l.id === e.lib);
    const libTitle = libObj?.title || e.lib;
    let reversePath = "";
    if (e.kind === "folder") {
      const segs = (e.rel || "").split("/").filter(Boolean);
      reversePath = segs.length > 0 ? [...segs.slice(0, -1).reverse(), libTitle].join(" ‹ ") : "";
    } else if (typeof e.reversePath === "string" && e.reversePath) {
      reversePath = e.reversePath;
    } else if (tabTreePaths[e.tab]?.length >= 2) {
      reversePath = tabTreePaths[e.tab].slice(0, -1).reverse().join(" ‹ ");
    } else {
      const parent = e.parentTitle || infos[e.tab]?.parentTitle || tabChapterParents[e.tab] || "";
      reversePath = parent && parent !== libTitle ? `${parent} ‹ ${libTitle}` : libTitle;
    }
    return {
      index,
      title: e.title || infos[e.tab]?.title || e.path || e.rel || e.bookId || libTitle || e.tab,
      reversePath,
      icon: docIcon({ isFolder: e.kind === "folder", path: e.path, bookId: e.bookId, libKind: libObj?.kind || "" }),
      lib: e.lib,
      libTitle,
      path: e.kind === "folder" ? (e.rel || e.key || "") : e.path,
      bookId: e.bookId ?? null,
      isFolder: e.kind === "folder",
    };
  });
  return { index: viewIndex, items: items.reverse() };
}

/**
 * Resolve and cache reverse ancestor paths (`parent ‹ ... ‹ library`) for
 * view-history entries that do not have them recorded yet.
 */
export async function hydrateViewHistoryPaths() {
  if (!hooks.ontreepath) return false;
  const pending = new Map();
  let anyChanged = false;
  let anySaved = false;
  for (const e of viewHistory) {
    if (e.kind === "folder" || typeof e.reversePath === "string" || !e.lib || e.path == null) continue;
    const tp = tabTreePaths[e.tab];
    if (tp?.length >= 2) {
      e.reversePath = tp.slice(0, -1).reverse().join(" ‹ ");
      anyChanged = true;
      anySaved = true;
      continue;
    }
    const k = docKey(e);
    if (k && !pending.has(k)) pending.set(k, e);
  }
  if (pending.size) {
    await Promise.all(
      [...pending.entries()].map(async ([k, sample]) => {
        try {
          const tp = await hooks.ontreepath({ lib: sample.lib, bookId: sample.bookId ?? null, path: sample.path });
          if (!tp) return;
          const parts = String(tp).split(" › ").map((s) => s.trim()).filter(Boolean);
          const libTitle = (hooks.libraries || []).find((l) => l.id === sample.lib)?.title || sample.lib;
          const reverse = parts.length >= 2 ? parts.slice(0, -1).reverse().join(" ‹ ") : libTitle;
          const parent = parts.length >= 3 ? parts[parts.length - 2] : "";
          for (const e of viewHistory) {
            if (e.kind !== "folder" && docKey(e) === k && e.reversePath === undefined) {
              e.reversePath = reverse;
              if (e.parentTitle === undefined) e.parentTitle = parent;
              anySaved = true;
              anyChanged = true;
            }
          }
        } catch {}
      }),
    );
  }
  if (anySaved) scheduleSave();
  return anyChanged;
}

/**
 * Go straight to one entry of the view history (a row of the dialog). Unlike
 * `navigateHistory` there are no entries in between; an entry that cannot be
 * opened any more is dropped, as when stepping past it.
 */
export async function navigateHistoryTo(index) {
  if (!dv || navigatingHistory || index < 0 || index >= viewHistory.length) return false;
  navigatingHistory = true;
  try {
    if (await activateHistoryEntry(viewHistory[index])) {
      viewIndex = index;
      scheduleSave();
      return true;
    }
    viewHistory.splice(index, 1);
    if (viewIndex >= index) viewIndex -= 1;
    scheduleSave();
    return false;
  } finally {
    navigatingHistory = false;
    syncHistoryButtons();
  }
}

/** Forget the view history (the back / forward arrows become unavailable). */
export function clearViewHistory() {
  viewHistory = [];
  viewIndex = -1;
  syncHistoryButtons();
  scheduleSave();
}

/** The line the active tab was last read at (null: none known). */
export function currentLine() {
  return getByDoc(progress, ws.current)?.lb ?? null;
}

function findState(lib, id) {
  return states[`${lib}|${id}`] || Object.values(states).find((st) => matchesDoc(st, lib, id)) || null;
}

export function appendIfEditing(lib, id, text) {
  const st = findState(lib, id);
  if (!st?.editing) return false;
  st.append = { text, n: ++appendSeq };
  return true;
}

/** Read an open document again (a note changed outside its tab). */
export function refreshDocument(lib, id) {
  const st = findState(lib, id);
  if (st) st.reload += 1;
  for (const info of Object.values(popouts)) {
    if (matchesDoc(info, lib, id)) {
      emitTo(info.label, "popout-reload", null).catch(() => {});
    }
  }
}

export function refreshLibraryReaders(lib) {
  for (const state of Object.values(states)) if (state.lib === lib) state.reload += 1;
  for (const info of Object.values(popouts)) {
    if (info.lib === lib) emitTo(info.label, "popout-reload", null).catch(() => {});
  }
}

async function prepareClose(ids) {
  for (const id of ids) {
    try {
      await readerClose.get(id)?.editor.flushDraft();
    } catch (e) {
      dv?.getPanel(id)?.api.setActive();
      throw e;
    }
  }
}

function closePrepared(panel) {
  const reader = readerClose.get(panel.id);
  if (reader) reader.close();
  else panel.api.close();
}

async function preparePopout(tab, info) {
  const win = await WebviewWindow.getByLabel(info.label);
  if (!win || !readyPopouts.has(tab)) return win;
  const id = ++draftCheckSeq;
  let resolve;
  const result = new Promise((done) => { resolve = done; });
  const off = await listen("popout-draft-checked", ({ payload }) => {
    if (payload.id === id && payload.tab === tab) resolve(payload.error);
  });
  try {
    const offClosed = await win.once("tauri://destroyed", () => resolve(null));
    try {
      await emitTo(info.label, "popout-check-draft", { id });
      const error = await result;
      if (error) {
        await win.setFocus().catch(() => {});
        throw new Error(error);
      }
    } finally {
      offClosed();
    }
  } finally {
    off();
  }
  return win;
}

async function prepareAiChatWindow(win) {
  const id = ++draftCheckSeq;
  let resolve;
  let settled = false;
  const finish = (val) => {
    if (settled) return;
    settled = true;
    resolve(val);
  };
  const result = new Promise((done) => { resolve = done; });
  const off = await listen("aichat-draft-checked", ({ payload }) => {
    if (payload.id === id && payload.label === win.label) finish(payload.error);
  });
  let retryTimer = null;
  let timeoutTimer = null;
  const offAck = await listen("aichat-check-ack", ({ payload }) => {
    if (payload.id === id && payload.label === win.label) {
      // Once the standalone window acknowledges receipt, stop retrying and
      // cancel the readiness timeout so a slow save is never treated as success.
      clearInterval(retryTimer);
      retryTimer = null;
      clearTimeout(timeoutTimer);
      timeoutTimer = null;
    }
  });
  try {
    const offClosed = await win.once("tauri://destroyed", () => finish(null));
    try {
      // Retry emitting the flush check briefly in case the standalone AI window
      // was just created and has not finished mounting its listener yet, and
      // cap only the readiness wait before ack so a never-initialized window
      // cannot hang exit forever while a slow save is always awaited.
      const sendCheck = () => emitTo(win.label, "aichat-check-draft", { id }).catch(() => {});
      await sendCheck();
      retryTimer = setInterval(sendCheck, 150);
      timeoutTimer = setTimeout(() => finish(null), 5000);
      const error = await result;
      if (error) {
        await win.setFocus().catch(() => {});
        throw new Error(error);
      }
    } finally {
      clearInterval(retryTimer);
      clearTimeout(timeoutTimer);
      offClosed();
    }
  } finally {
    offAck();
    off();
  }
}

export async function flushDrafts() {
  await prepareClose(readerClose.keys());
  for (const [tab, info] of Object.entries(popouts)) await preparePopout(tab, info);
  for (const [panelId, inst] of aiChatPanels.entries()) {
    try {
      await inst?.flushBeforeClose?.();
    } catch (e) {
      dv?.getPanel(panelId)?.api.setActive();
      throw e;
    }
  }
  if (sideAiPanel) {
    await sideAiPanel.flushBeforeClose?.();
  }
  const allWins = await getAllWebviewWindows().catch(() => []);
  for (const win of allWins) {
    if (win.label.startsWith("aichat-win-")) {
      await prepareAiChatWindow(win);
    }
  }
}

/** Close one document (main tab and any pop-out window) after flushing drafts. */
export async function closeDocument(lib, path) {
  await closeDocuments(lib, [path]);
}

/** Close a set of documents (main tabs and pop-out windows) after flushing drafts. */
export async function closeDocuments(lib, paths) {
  const pathSet = new Set((paths || []).filter(Boolean));
  if (!pathSet.size) return;
  const open = (dv?.panels || []).filter(
    (p) => !isFolderTab(p.id) && p.params?.lib === lib && pathSet.has(p.params.path),
  );
  await prepareClose(open.map((p) => p.id));
  open.forEach(closePrepared);
  const matchedPopouts = Object.entries(popouts).filter(
    ([, info]) => info?.lib === lib && pathSet.has(info.path),
  );
  for (const [tab, info] of matchedPopouts) {
    const win = await preparePopout(tab, info);
    try {
      await win?.close?.();
    } catch {}
  }
  if (open.length || matchedPopouts.length) scheduleSave();
}

/**
 * Close the tabs of a file or of the files below a folder (before it is renamed
 * or moved: their editors save while closing). Resolves to the paths that were
 * open, and the one that was active, after saving their drafts.
 */
export async function closeUnder(lib, path) {
  const open = (dv?.panels || []).filter((p) => !isFolderTab(p.id) && p.params?.lib === lib && (p.params.path === path || p.params.path?.startsWith(path + "/")));
  const openFolders = (dv?.panels || []).filter((p) => {
    if (!isFolderTab(p.id)) return false;
    const st = folderStates[p.id] || p.params;
    return st?.lib === lib && (st.rel === path || st.rel?.startsWith(path + "/"));
  });
  const matchedPopouts = Object.entries(popouts).filter(
    ([, info]) => info?.lib === lib && (info.path === path || info.path?.startsWith(path + "/")),
  );
  const active = ws.current?.lib === lib ? ws.current.path : null;
  const paths = open.map((p) => p.params.path);
  await prepareClose(open.map((p) => p.id));
  open.forEach(closePrepared);
  openFolders.forEach((p) => p.api.close());
  for (const [tab, info] of matchedPopouts) {
    const win = await preparePopout(tab, info);
    try {
      await win?.close?.();
    } catch {}
  }
  if (open.length || openFolders.length || matchedPopouts.length) scheduleSave();
  return { paths, active: active && paths.includes(active) ? active : null };
}

/**
 * Close the reading tabs of a library, run `change` (a change of its mode: the
 * readers differ), and open the same documents again (the active one last).
 */
export async function reopenLibrary(lib, change) {
  const open = (dv?.panels || []).filter((p) => p.params?.lib === lib && p.params.path != null);
  const active = ws.current?.lib === lib ? ws.current.path : null;
  const paths = open.map((p) => p.params.path);
  await prepareClose(open.map((p) => p.id));
  open.forEach(closePrepared);
  if (open.length) scheduleSave();
  try {
    await change();
  } finally {
    for (const path of paths.filter((x) => x !== active)) await openVolume({ lib, path }).catch(() => {});
    if (active) await openVolume({ lib, path: active }).catch(() => {});
  }
}

/** Show a new title (and optional new path) on the tab of a document. */
export function retitle(lib, pathOrNodeId, title, nextPath = null) {
  let panel = dv?.getPanel(`${lib}|${pathOrNodeId}`);
  if (!panel) {
    panel = (dv?.panels || []).find((p) => !isFolderTab(p.id) && matchesDoc(p.params, lib, pathOrNodeId));
  }
  if (!panel) return;
  const id = panel.id;
  panel.api.setTitle(title);
  if (nextPath && panel.params) {
    panel.api.updateParameters({ path: nextPath });
  }
  const st = states[id];
  if (st) {
    st.retitled = title; // the title in the tab's own tool bar
    if (nextPath) st.path = nextPath;
  }
  if (infos[id]) {
    infos[id].title = title;
    if (nextPath) infos[id].path = nextPath;
    if (panel.api.isActive) ws.current = { ...infos[id] };
  }
  if (baseTooltips[id]) {
    const lines = baseTooltips[id].split("\n");
    lines[0] = title;
    baseTooltips[id] = lines.join("\n");
  }
}

/** Close every tab and pop-out window of a library (after unbinding it). */
export async function closeLibrary(lib) {
  const panels = (dv?.panels || []).filter((p) => p.params?.lib === lib);
  await prepareClose(panels.map((p) => p.id));
  const windows = [];
  for (const [tab, info] of Object.entries(popouts)) {
    if (info.lib === lib) windows.push([tab, await preparePopout(tab, info)]);
  }
  panels.forEach(closePrepared);
  for (const [tab, win] of windows) {
    await win?.destroy();
    delete popouts[tab];
    readyPopouts.delete(tab);
  }
  scheduleSave();
}

/**
 * Open a search page in a new tab (several can be open). `query` / `phrase` /
 * `scopes` fill it in. The page searches at once (an empty query lists
 * everything); a page that already shows everything is used again.
 */
export function openSearch({ query = "", phrase = false, scopes = [], autorun = false, fresh = false, ...more } = {}) {
  const blank = !query && !scopes.length && !fresh;
  if (blank) {
    for (const [id, st] of Object.entries(searchStates)) {
      if (st.ran && !st.libraryPinned && !st.query.trim() && !st.scopes.length && !Object.values(st.filters).some((v) => v.length)) {
        dv.getPanel(id)?.api.setActive();
        st.focus += 1;
        return id;
      }
    }
  }
  const id = `search:${++searchSeq}`;
  const library = scopes[0]?.lib ?? null;
  dv.addPanel({
    id,
    component: "search",
    title: "全文搜索",
    params: {
      kind: "search", library, libraryPinned: library != null, tab: "scope",
      ...more, query, phrase, scopes: mergeSearchScopes([], scopes), autorun: autorun || !fresh, focusOnOpen: !fresh && !query,
    },
  });
  return id;
}

/** Add nodes to the search range of the search page used last (a new page when there is none). */
export function addSearchScopes(items) {
  const st = lastSearchId && searchStates[lastSearchId];
  if (!st) return openSearch({ scopes: items });
  if (addScopesToSearch(st, items, true)) st.rerun += 1;
  dv.getPanel(lastSearchId)?.api.setActive();
  return lastSearchId;
}

/** Open a standalone AI chat tab in the workspace. */
export function openAiChat({ sessionId = null, title = "AI 助手" } = {}) {
  const id = `aichat:${++aiChatSeq}`;
  dv.addPanel({
    id,
    component: "aichat",
    title,
    params: { kind: "aichat", sessionId },
  });
  return id;
}

/** Open a standalone AI chat window directly. */
export function openAiWindow({ sessionId = null, title = "AI 助手" } = {}) {
  const info = { sessionId, title };
  new WebviewWindow(`aichat-win-${Date.now()}-${++aiChatWinSeq}`, {
    url: "/?aichat=" + encodeURIComponent(JSON.stringify(info)),
    title: `${title} — Smart Library`,
    width: 760,
    height: 820,
  });
}

/** Save now (e.g. before the window closes). */
export function flush() {
  clearTimeout(saveTimer);
  return save();
}

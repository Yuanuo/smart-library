<script>
  import { onMount } from "svelte";
  import { fly } from "svelte/transition";
  import { cubicOut } from "svelte/easing";
  import { ask } from "@tauri-apps/plugin-dialog";
  import * as api from "./lib/api.js";
  import * as workspace from "./lib/workspace.svelte.js";
  import LibraryPanel from "./lib/LibraryPanel.svelte";
  import LibraryIndexDialog from "./lib/LibraryIndexDialog.svelte";
  import RelinkLibraryDialog from "./lib/RelinkLibraryDialog.svelte";
  import BindDialog from "./lib/BindDialog.svelte";
  import QuickSearch from "./lib/QuickSearch.svelte";
  import { openDictWindow } from "./lib/dictWindow.js";
  import Icon from "./lib/Icon.svelte";
  import DialogHeader from "./lib/DialogHeader.svelte";
  import RecentDialog from "./lib/RecentDialog.svelte";
  import ViewHistoryDialog from "./lib/ViewHistoryDialog.svelte";
  import SettingsDialog from "./lib/SettingsDialog.svelte";
  import TagDialog from "./lib/TagDialog.svelte";
  import MarksDialog from "./lib/MarksDialog.svelte";
  import PropsDialog from "./lib/PropsDialog.svelte";
  import AboutDialog from "./lib/AboutDialog.svelte";
  import UpdateDialog from "./lib/UpdateDialog.svelte";
  import PinyinDialog from "./lib/PinyinDialog.svelte";
  import { checkUpdates, startPeriodicUpdateChecks, updateState, hasPendingUpdate } from "./lib/updater.svelte.js";
  import { installShortcuts, readerSelection, formatShortcut } from "./lib/shortcuts.js";
  import { localDate, localTime } from "./lib/diary.js";
  import { settings, update as updateSettings, activeAiPreset, isAiConfigured } from "./lib/settings.svelte.js";
  import { kv } from "./lib/kv.svelte.js";
  import { daily, check as checkDaily, again as dailyAgain, markSeen as dailySeen } from "./lib/daily.svelte.js";
  import { status } from "./lib/status.svelte.js";
  import { openPanelWindow } from "./lib/panels.js";
  import { fullPath } from "./lib/paths.js";
  import ClipDialog from "./lib/ClipDialog.svelte";
  import ExportDialog from "./lib/ExportDialog.svelte";
  import UnbindRemoteDialog from "./lib/UnbindRemoteDialog.svelte";
  import LocalGitDialog from "./lib/LocalGitDialog.svelte";
  import AiPanel from "./lib/AiPanel.svelte";
  import { open as openFile } from "@tauri-apps/plugin-dialog";
  import { clipMarkdown, clipNode } from "./lib/clip.js";
  import { getLast, setLast } from "./lib/clipTarget.js";
  import { emit, listen } from "@tauri-apps/api/event";
  import { getCurrentWindow } from "@tauri-apps/api/window";

  let st = $state(null);
  let error = $state("");
  let pinyinDlg = $state("");
  let notice = $state("");

  const motionDur = (ms) =>
    typeof window !== "undefined" && window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ? 0 : ms;

  // Messages appear as a toast over the window (the layout never moves) and
  // are kept in a list for the rest of the run. A toast stays visible until
  // user activity is detected, then renders a countdown ring around its close
  // icon and auto-dismisses when the ring reaches 0 (hovering pauses the ring;
  // clicking the close icon dismisses immediately).
  let log = $state([]); // { id, time, kind, text, unread }, newest first
  let toast = $state(null);
  let showLog = $state(false);
  const unreadLog = $derived(log.filter((m) => m.unread && m.id !== toast?.id).length);
  const TOAST_RING_R = 10.5;
  const TOAST_RING_C = 2 * Math.PI * TOAST_RING_R;
  let toastSeq = 0;
  let toastHover = false;
  let toastCounting = $state(false);
  let toastProgress = $state(1); // 1 -> 0
  let toastDuration = 5000;
  let toastRemaining = 5000;
  let toastLastTick = 0;
  let toastRaf = 0;

  function stopToastRaf() {
    if (toastRaf) {
      cancelAnimationFrame(toastRaf);
      toastRaf = 0;
    }
  }

  function tickToast(now) {
    toastRaf = 0;
    if (!toast || !toastCounting || toastHover) return;
    const elapsed = Math.max(0, now - toastLastTick);
    toastLastTick = now;
    toastRemaining = Math.max(0, toastRemaining - elapsed);
    toastProgress = toastDuration > 0 ? toastRemaining / toastDuration : 0;
    if (toastRemaining <= 0) {
      dismissToast();
      return;
    }
    toastRaf = requestAnimationFrame(tickToast);
  }

  function startToastCountdown() {
    if (!toast || toastCounting) return;
    toastCounting = true;
    toastProgress = toastDuration > 0 ? toastRemaining / toastDuration : 0;
    if (!toastHover && !toastRaf) {
      toastLastTick = performance.now();
      toastRaf = requestAnimationFrame(tickToast);
    }
  }

  function onToastEnter() {
    toastHover = true;
    stopToastRaf();
  }

  function onToastLeave() {
    toastHover = false;
    if (toast && toastCounting && toastRemaining > 0 && !toastRaf) {
      toastLastTick = performance.now();
      toastRaf = requestAnimationFrame(tickToast);
    }
  }

  function markAllRead() {
    for (const m of log) m.unread = false;
  }

  function dismissToast() {
    if (toast) {
      toast.unread = false;
      toast = null;
    }
    toastHover = false;
    toastCounting = false;
    toastProgress = 1;
    stopToastRaf();
  }

  function toggleLog() {
    showLog = !showLog;
    if (showLog) markAllRead();
  }

  function push(kind, text, actions = null) {
    stopToastRaf();
    const m = { id: ++toastSeq, time: new Date().toLocaleTimeString("zh-CN", { hour12: false }), kind, text, actions, unread: !showLog };
    log = [m, ...log].slice(0, 200);
    toast = log[0];
    toastHover = false;
    toastCounting = false;
    toastDuration = actions?.length ? 12000 : kind === "error" ? 8000 : 5000;
    toastRemaining = toastDuration;
    toastProgress = 1;
  }

  $effect(() => {
    if (error) {
      push("error", error);
      error = "";
    }
  });
  $effect(() => {
    if (notice) {
      push("notice", notice);
      notice = "";
    }
  });
  $effect(() => {
    const onActivity = () => {
      if (toast && !toastCounting) startToastCountdown();
    };
    const evs = ["mousemove", "pointerdown", "keydown", "wheel"];
    evs.forEach((e) => window.addEventListener(e, onActivity, { passive: true }));
    return () => {
      evs.forEach((e) => window.removeEventListener(e, onActivity));
      stopToastRaf();
    };
  });

  let progress = $state({}); // lib id -> { done, total }
  let indexDialog = $state(null);
  let relinkDialog = $state(null);
  let localGitDlg = $state(null);
  const indexDialogLibrary = $derived(libraries.find((l) => l.id === indexDialog?.id));

  function openIndexDialog(id, mode) {
    indexDialog = { id, mode };
  }

  async function updateFolderRules(id, exts, maxMb) {
    st = await api.setFolderFilter(id, exts, maxMb);
    await startIndex(id);
    await libPanel?.refreshFolderRules(id);
  }

  function bookcaseSiblings(library) {
    if (!library || (library.kind !== "cbeta" && library.kind !== "html") || !library.source) return [];
    const norm = (s) => (s || "").replace(/[\\/]+/g, "/").toLowerCase();
    const srcKey = norm(library.source);
    return libraries.filter(
      (l) => l.id !== library.id && (l.kind === "cbeta" || l.kind === "html") && norm(l.source) === srcKey,
    );
  }

  async function relinkSource(library, path, relinkSiblings = false) {
    const siblingIds = relinkSiblings ? new Set(bookcaseSiblings(library).map((s) => s.id)) : new Set();
    st = await api.relinkLibrary(library.id, path, relinkSiblings);
    const norm = (s) => (s || "").replace(/[\\/]+/g, "/").toLowerCase();
    const updatedPrimary = (st?.libraries || []).find(
      (l) => l.id === library.id || (l.id_fallbacks || []).includes(library.id),
    );
    const targetSrc = norm(updatedPrimary?.source || path);
    const affected = (st?.libraries || []).filter(
      (l) =>
        (updatedPrimary && l.id === updatedPrimary.id) ||
        l.id === library.id ||
        (siblingIds.has(l.id) && norm(l.source) === targetSrc),
    );
    for (const target of affected) {
      workspace.refreshLibraryReaders(target.id);
      if (target.id !== library.id && (target.id_fallbacks || []).includes(library.id)) {
        workspace.refreshLibraryReaders(library.id);
      }
      startIndex(target.id);
      await libPanel?.refreshLibrarySource(target).catch((e) => { error = String(e); });
    }
    if (library.remote) checkGitStatus(false, false);
  }
  let titlesProgress = $state({}); // lib id -> { done, total }: title list being built
  let binding = $state(null); // null, or { path } for the bind dialog
  let quick = $state(false); // title quick search popup

  /**
   * A shortcut (or one forwarded from a pop-out reader). With text selected
   * in a reader the searches start from it: Ctrl+G / Shift twice = title
   * quick search, Ctrl+H = full-text search.
   */
  function shortcut(type, text = "", src = null) {
    if (binding) return;
    const query = text.slice(0, 200);
    if (type === "quick") query ? readerAction({ type: "quick", text: query }) : openQuickSearch();
    else if (type === "search") query ? readerAction({ type: "search", text: query }) : openSearch();
    else if (type === "dict") openDictWindow(query);
    else if (type === "recent") openRecent();
    else if (type === "view-history") viewHistoryBox = true;
    else if (type === "marks") openMarks();
    else if (type === "settings") openSettings("appearance");
    else if (type === "toggle-sidebar") setSideOpen(!sideOpen);
    else if (type === "toggle-theme") {
      const dark = settings.theme === "dark" || (settings.theme === "auto" && window.matchMedia?.("(prefers-color-scheme: dark)").matches);
      updateSettings({ theme: dark ? "light" : "dark" });
    }
    else if (type === "ai") {
      if (!settings.aiOn) updateSettings({ aiOn: true });
      setAiOpen(!aiOpen);
    }
    else if (type === "diary") libPanel?.openDiary();
    else if (type === "new") libPanel?.newNote();
    else if (type === "new-mindmap") libPanel?.newMindMap();
    else if (type === "new-whiteboard") libPanel?.newWhiteboard();
    else if (type === "close") workspace.closeActive();
    else if (type === "next-tab") workspace.cycleTab(1);
    else if (type === "prev-tab") workspace.cycleTab(-1);
    else if (type === "split-right") {
      if (!workspace.splitActive("right")) notice = "当前分组至少需要两个标签页才能分栏。";
    }
    else if (type === "split-below") {
      if (!workspace.splitActive("below")) notice = "当前分组至少需要两个标签页才能分栏。";
    }
    else if (type === "popout") {
      if (!workspace.popOutActive()) notice = "当前标签不支持独立窗口打开。";
    }
    else if (type === "nav-back") workspace.navigateHistory(-1);
    else if (type === "nav-forward") workspace.navigateHistory(1);
    else if (type === "script") updateSettings({ readerScript: settings.readerScript === "simp" ? "orig" : "simp" });
    else if (type === "font-up") updateSettings({ readerSize: Math.min(72, (settings.readerSize || 19) + 1) });
    else if (type === "font-down") updateSettings({ readerSize: Math.max(14, (settings.readerSize || 19) - 1) });
    else if (type === "find-in-page") api.findInPage().catch(() => {});
    else if (type.startsWith("sel-")) selectionShortcut(type, text, src);
    else docShortcut(type);
  }

  /** Shortcuts that operate on the current text selection in reader or editor. */
  function selectionShortcut(type, text, src = null) {
    if (!text) {
      notice = "先选中一段文字。";
      return;
    }
    const c = workspace.ws.current;
    const hasSrcVol = !!(src?.vol && src.vol.lib);
    const libInfo = hasSrcVol
      ? libraries.find((l) => l.id === src.vol.lib)
      : (c ? libraries.find((l) => l.id === c.lib) : null);
    const vol = hasSrcVol
      ? { ...src.vol, kind: src.vol.kind ?? libInfo?.kind }
      : (c
        ? { lib: c.lib, kind: libInfo?.kind, book_id: c.bookId ?? null, path: c.path, title: c.title, author: c.author ?? "" }
        : {});
    const hasDoc = hasSrcVol || !!c;
    const lb = hasSrcVol ? (src.lb ?? "") : workspace.currentLine();
    if (type === "sel-note") readerAction({ type: "note", text, vol, lb });
    else if (type === "sel-diary") readerAction({ type: "diary", text, vol, lb });
    else if (type === "sel-note-last") readerAction({ type: "note-last", text, vol, lb });
    else if (type === "sel-clip") {
      if (!hasDoc) { notice = "先打开一篇文档。"; return; }
      markAction({ type: "clip", text, vol, lb });
    }
    else if (type === "sel-pinyin") readerAction({ type: "pinyin", text });
    else if (type === "sel-phrase") readerAction({ type: "phrase", text: text.slice(0, 200), vol });
    else if (type === "sel-book") {
      if (!hasDoc) { notice = "先打开一篇文档。"; return; }
      readerAction({ type: "book", text: text.slice(0, 200), vol });
    }
    else if (type === "sel-parent") {
      if (!hasDoc) { notice = "先打开一篇文档。"; return; }
      readerAction({ type: "parent", text: text.slice(0, 200), vol });
    }
    else if (type === "sel-ai-send" || type === "sel-ai-append" || type === "sel-ai-explain") {
      if (!settings.aiOn) updateSettings({ aiOn: true });
      handleAiRequest({
        text,
        title: vol.title || "",
        lb,
        append: type === "sel-ai-append",
        autoSend: type === "sel-ai-explain",
        prompt: type === "sel-ai-explain" ? "请用通俗准确的现代汉语解释以上引文，并说明其核心义理与背景。" : "",
      });
    }
  }

  /** The shortcuts about the document of the active tab. */
  function docShortcut(type) {
    const c = workspace.ws.current;
    if (!c) {
      notice = "先打开一篇文档。";
      return;
    }
    const vol = { lib: c.lib, book_id: c.bookId ?? null, path: c.path, title: c.title, author: c.author ?? "" };
    if (type === "tag") markAction({ type: "tag", vol });
    else if (type === "bookmark") markAction({ type: "bookmark", vol, lb: workspace.currentLine() });
    else if (type === "locate") locate({ lib: c.lib, bookId: c.bookId ?? null, path: c.path });
    else if (type === "props") openPropsOf(c);
    else if (type === "snapshot") {
      if (!workspace.openActiveSnapshot()) notice = "当前文档不支持快照。";
    }
  }

  let quickQuery = $state(null); // text to start the quick search with

  /** Actions of the reader's context menu that the main window carries out. */
  function readerAction(a) {
    const v = a.vol ?? {};
    if (a.type === "search" || a.type === "phrase" || a.type === "book") {
      // a new search page; "search in this book" limits it to the book
      const scopes = a.type === "book" ? [{ lib: v.lib, kind: v.kind, label: v.title, books: v.book_id ? [v.book_id] : [], paths: v.book_id ? [] : [v.path], rels: [], whole: false }] : [];
      workspace.openSearch({ query: a.text, phrase: a.type === "phrase", scopes, autorun: true });
    } else if (a.type === "parent") {
      (async () => {
        const sc = await libPanel?.parentScope({ lib: v.lib, bookId: v.book_id ?? null, path: v.path ?? null });
        const scopes = sc ? [sc] : [];
        workspace.openSearch({ query: a.text, phrase: false, scopes, autorun: true });
      })();
    } else if (a.type === "note") {
      clipDlg = { text: a.text, vol: v, lb: a.lb };
    } else if (a.type === "search-clip") {
      clipDlg = { clips: a.clips };
    } else if (a.type === "search-ai") {
      handleAiRequest(a.request);
    } else if (a.type === "diary") {
      sendToDiary({ text: a.text, vol: v, lb: a.lb }).catch((e) => (error = String(e)));
    } else if (a.type === "note-last") {
      const t = getLast();
      if (!t) error = "还没有最近的笔记。";
      else doClip({ mode: "append", target: t, comment: "" }, { text: a.text, vol: v, lb: a.lb }).catch((e) => (error = String(e)));
    } else if (a.type === "ai-external") {
      handleAiRequest({
        text: a.text,
        prompt: a.prompt,
        autoSend: a.autoSend,
        title: v.title || v.url,
        lb: a.lb,
        append: !!a.append,
        source: a.source || "",
      });
    } else if (a.type === "error") {
      error = a.text;
    } else if (a.type === "quick") {
      quickScope = null;
      quickQuery = a.text;
      recentBox = false;
      quick = true;
    } else if (a.type === "pinyin") {
      if (a.text) pinyinDlg = a.text;
    } else if (a.type === "dict" || a.type === "dict-search" || a.type === "dict-lookup") {
      openDictWindow(a.text || "");
    } else {
      markAction(a);
    }
  }

  async function copyPath(text) {
    try {
      await navigator.clipboard.writeText(text);
      notice = `已复制路径：${text}`;
    } catch (e) {
      error = String(e);
    }
  }

  /** "Copy path" of a reading tab: the original file, or the titles in the tree. */
  async function copyTabPath({ lib, bookId, path, title, tree }) {
    const l = libraries.find((x) => x.id === lib);
    if (tree || !l || l.kind === "notes" || !path) {
      const tp = await libPanel?.treePath({ lib, bookId, path });
      copyPath(tp ?? [l?.title, title].filter(Boolean).join(" › "));
    } else copyPath(fullPath(l, path));
  }

  // ---- export and import of libraries
  let exportDlg = $state(null); // { lib, sel, label }
  let importing = $state(false);
  let importConflictDlg = $state(null); // { path, target, conflicts, policy, title, pathText }

  async function runImportIntoNotes(path, target, conflictPolicy = null) {
    importing = true;
    notice = "正在导入…";
    try {
      const r = await api.importPackage(path, target.lib, target.parent ?? null, null, "", conflictPolicy);
      st = r.status;
      await libPanel?.reloadNode(target.lib, target.key);
      notice = `已导入到「${r.title}」：${r.notes} 篇笔记。`;
      api.prepareTitles().catch(() => {});
    } catch (e) {
      error = String(e);
    } finally {
      importing = false;
    }
  }

  /** `target`: { lib, parent, key } to import below a place of an internal library. */
  async function importLibrary(target) {
    if (importing || !target) return;
    try {
      const path = await openFile({
        multiple: false,
        title: "选择数据包",
        filters: [
          { name: "知识库数据包（*.smartlib, *.smartdir）", extensions: ["smartlib", "smartdir"] },
          { name: "文件夹数据包（*.smartdir）", extensions: ["smartdir"] },
          { name: "ZIP", extensions: ["zip"] },
        ],
      });
      if (!path) return;
      const sim = await api.simulateImportPackage(path, "notes", null, null, "", target.lib, target.parent ?? null);
      if (!sim.can_import) {
        error = (sim.blocking_errors || []).join("\n") || "数据包校验未通过，无法导入。";
        return;
      }
      if (sim.conflict_files?.length > 0) {
        const libObj = libraries.find((l) => l.id === target.lib);
        const nodeLabel = target.parent
          ? (libPanel?.nodePath(target.lib, target.key) || libObj?.title || target.lib)
          : (libObj?.title || target.lib);
        importConflictDlg = {
          path,
          target,
          conflicts: sim.conflict_files,
          policy: "keep_both",
          title: libObj?.title || target.lib,
          pathText: nodeLabel,
        };
        return;
      }
      await runImportIntoNotes(path, target, null);
    } catch (e) {
      error = String(e);
    }
  }

  // ---- clippings: selected text into a note
  /** Add the selected text to today's diary (made when missing), after the time. */
  async function sendToDiary(a) {
    const r = await api.diaryToday(localDate());
    applyLibrariesStatus(r.status);
    const md = `**${localTime()}**

` + (await clipMarkdown({ text: a.text, vol: a.vol, lb: a.lb, comment: "" }));
    const t = r.note;
    if (a.vol && a.vol.lib === t.lib && String(a.vol.path) === String(t.id)) {
      notice = "当前已是今日记，不能追加到当前文档自身。";
      return;
    }
    if (!workspace.appendIfEditing(t.lib, t.id, md)) {
      await api.noteAppend(t.lib, t.id, md);
      workspace.refreshDocument(t.lib, t.id);
    }
    await libPanel?.showNew(t, false);
    notice = `已追加到今日记：${localDate()}`;
    api.prepareTitles().catch(() => {});
  }

  let clipDlg = $state(null);
  const clipVolume = $derived(clipDlg?.clips?.length === 1 ? clipDlg.clips[0].vol : clipDlg?.vol);
  const clipPath = $derived(clipVolume ? libPanel?.nodePath(clipVolume.lib, {
    bookId: clipVolume.book_id ?? null, path: clipVolume.path,
  }) || clipVolume.path || "" : "");

  /** Add a clipping (`a`: { text, vol, lb }) to a new or an existing note. */
  async function doClip(req, a) {
    const clips = a.clips ?? [a];
    if (req.mode === "append" && req.target.mind) {
      // a mind map: the text becomes a node under its root, linked to the source
      const t = req.target;
      await api.mindmapAddClips(t.lib, t.id, await Promise.all(clips.map((clip) => clipNode(clip))));
      workspace.refreshDocument(t.lib, t.id);
      setLast(t);
      notice = `已加入脑图：${t.title}`;
      return;
    }
    const quotes = await Promise.all(clips.map((clip) => clipMarkdown(clip)));
    const md = [...quotes, req.comment?.trim()].filter(Boolean).join("\n\n");
    if (req.mode === "new") {
      const r = await api.createNoteAt(null, req.where, req.title);
      await api.saveNote(r.lib, r.id, md + "\n");
      await libPanel?.showNew(r, false);
      setLast({ lib: r.lib, id: r.id, title: req.title });
      notice = `已加入新笔记：${req.title}`;
    } else {
      const t = req.target;
      if (!a.clips && a.vol && a.vol.lib === t.lib && String(a.vol.path) === String(t.id)) {
        notice = "不能将选中文字追加到当前文档自身。";
        return;
      }
      if (!workspace.appendIfEditing(t.lib, t.id, md)) {
        await api.noteAppend(t.lib, t.id, md);
        workspace.refreshDocument(t.lib, t.id);
      }
      setLast(t);
      notice = `已追加到笔记：${t.title}`;
    }
    api.prepareTitles().catch(() => {});
  }

  // ---- bookmarks, collections and tags
  /** Tell the windows of their own (recent, marks) that data changed. */
  const ping = () => emit("data-changed").catch(() => {});
  let tagDlg = $state(null); // props of the TagDialog
  let tagDlgSeq = 0; // only the latest opener may fill / replace its dialog
  let marksBox = $state(false);

  const docTitle = (v) => (v.label ? `${v.title} ${v.label}` : v.title);

  async function markAction(a) {
    const v = a.vol;
    try {
      if (a.type === "bookmark") {
        await api.markAdd({
          kind: "bookmark", lib: v.lib, nodeId: v.node_id ?? null, path: v.path, bookId: v.book_id ?? null, lb: a.lb ?? null,
          quote: a.excerpt ?? "", note: "", docTitle: docTitle(v), author: v.author ?? "", tags: "",
        });
        notice = `已添加书签：${docTitle(v)}${a.lb ? " · " + a.lb : ""}`;
        ping();
      } else if (a.type === "clip") {
        tagDlg = {
          heading: "添加收藏", subtitle: `${docTitle(v)}${a.lb ? " · " + a.lb : ""}`, quote: a.text, withNote: true, okLabel: "添加",
          onok: async (tags, note) => {
            await api.markAdd({
              kind: "clip", lib: v.lib, nodeId: v.node_id ?? null, path: v.path, bookId: v.book_id ?? null, lb: a.lb ?? null,
              quote: a.text, note, docTitle: docTitle(v), author: v.author ?? "", tags,
            });
            notice = "已添加收藏。";
            ping();
          },
        };
      } else if (a.type === "tag") {
        openDocTagsOf({ lib: v.lib, bookId: v.book_id ?? null, path: v.path, title: docTitle(v) });
      } else if (a.type === "props") {
        openPropsOf({ lib: v.lib, bookId: v.book_id ?? null, path: v.path, title: docTitle(v) });
      }
    } catch (e) {
      error = String(e);
    }
  }

  let propsDlg = $state(null); // { lib, libTitle, bookId, path, title, nodePath }
  function docMetaTarget(c) {
    const l = libraries.find((x) => x.id === c.lib);
    if (!l) return null;
    const bookId = l.kind === "cbeta" ? c.bookId : null;
    const path = l.kind === "cbeta" ? "" : c.path;
    const nodePath = libPanel?.nodePath(l.id, { bookId, path }) || [l.title, c.title].filter(Boolean).join("/");
    return { lib: l.id, libTitle: l.title, bookId, path, title: c.title, nodePath };
  }
  function openPropsOf(c) {
    const t = docMetaTarget(c);
    if (t) propsDlg = t;
  }
  /** The properties dialog of a node: CBETA the whole book; the others the article / file / folder / note. */
  /** Where a tree node's properties live: CBETA books by book id, everything else by path. */
  function propsTarget(l, node, treeKey = "", nodePath = "") {
    if (!node) return { lib: l.id, libTitle: l.title, bookId: null, path: "", title: l.title, nodePath: l.title };
    const bookId = l.kind === "cbeta" ? node.book_id : null;
    const isNavFolder = (l.kind === "cbeta" || l.kind === "html") && !node.book_id && !node.path;
    const path = isNavFolder ? `@nav${treeKey}` : l.kind === "cbeta" ? "" : (node.path ?? node.rel);
    if (path == null) return null;
    return { lib: l.id, libTitle: l.title, bookId, path, title: node.title, nodePath: nodePath || l.title };
  }

  function propsFromTree(l, node, treeKey = "", nodePath = "") {
    const t = propsTarget(l, node, treeKey, nodePath);
    if (t) propsDlg = t;
  }

  /** Unified editor for document-level tags (stored in props / .meta.json and indexed for search). */
  function openDocTags(t) {
    if (!t) return;
    const seq = ++tagDlgSeq;
    tagDlg = {
      heading: `标签：${t.title}`,
      nodePath: t.nodePath,
      subtitle: "文档标签，用于全文搜索筛选（可多个）。",
      knownTags: [],
      tags: "",
      loading: true,
      onok: async () => {},
    };
    Promise.all([
      api.propsGet(t.lib, t.bookId, t.path),
      api.propsValues(t.lib).catch(() => ({})),
    ]).then(([r, vals]) => {
      if (seq !== tagDlgSeq || !tagDlg) return;
      const current = r.own.tags ?? r.derived.tags ?? [];
      const known = (vals?.tags ?? []).slice(0, 40).map((tag) => ({ tag }));
      tagDlg = {
        ...tagDlg,
        knownTags: known,
        tags: current.join(", "),
        loading: false,
        onok: async (text) => {
          const tags = text.split(/[,，、;；]/).map((v) => v.trim()).filter(Boolean);
          // keep every other own dimension (and index_content); aliases stay as they are
          const dims = { ...r.own, tags };
          await api.propsSet(t.lib, t.bookId, t.path, dims, null);
          notice = tags.length ? "标签已保存。" : "已清除标签。";
          ping();
        },
      };
    }).catch((e) => {
      if (seq !== tagDlgSeq) return;
      tagDlg = null;
      error = String(e);
    });
  }

  function openDocTagsOf(c) {
    const t = docMetaTarget(c);
    if (t) openDocTags(t);
  }

  function openDocTagsFromTree(l, node, treeKey = "", nodePath = "") {
    const t = propsTarget(l, node, treeKey, nodePath);
    if (t) openDocTags(t);
  }

  /** Open a mark: at its place, the quote highlighted. */
  async function openMark(m) {
    try {
      const quote = m.kind === "clip" && m.quote && m.quote.length <= 80 ? m.quote : null;
      await workspace.openVolume({
        lib: m.lib, nodeId: m.node_id || null, bookId: m.book_id, path: m.path || null, lb: m.lb, query: quote, phrase: !!quote,
      });
    } catch (e) {
      error = String(e);
    }
  }

  let quickScope = $state(null);
  /** A node of the tree as an item of a search range. */
  function rangeItem({ lib, label, within }) {
    return {
      lib,
      label,
      books: within?.books ?? [],
      paths: within?.paths ?? [],
      rels: within?.rels ?? (within?.rel ? [within.rel] : []),
      whole: !within,
    };
  }
  /** From the tree: title quick search, a new full-text search page, or add to the range of the page used last. */
  function searchFrom(kind, scope) {
    if (kind === "title") {
      quickScope = scope;
      openQuickSearch(scope);
    } else if (kind === "scope-add") workspace.addSearchScopes(scope.scopes);
    else if (kind === "daily-add") {
      const it = rangeItem(scope);
      const have = settings.dailySources.some((x) => x.lib === it.lib && x.label === it.label);
      if (!have) updateSettings({ dailySources: [...settings.dailySources, it] });
      notice = have ? `已经是每日一句的来源：${it.label}` : `已加入每日一句来源：${it.label}`;
    }
    else openSearch(scope);
  }
  function openMarks() {
    quick = false;
    recentBox = false;
    marksBox = true;
  }
  let settingsBox = $state(false);
  let settingsTab = $state("appearance");
  function openSettings(tab = "appearance") {
    settingsTab = tab || "appearance";
    settingsBox = true;
  }
  let mcpState = $state({ running: false, url: "http://127.0.0.1:27123/mcp", error: "" });
  const aiConfigured = $derived(isAiConfigured(activeAiPreset()));
  async function refreshMcpStatus() {
    try {
      const r = await api.mcpStatusGet();
      mcpState = {
        running: !!r?.running,
        url: r?.url || `http://127.0.0.1:${r?.config?.port || 27123}/mcp`,
        error: r?.error || "",
      };
    } catch {}
  }
  let recentBox = $state(false); // reading history popup
  function openRecent() {
    quick = false;
    recentBox = true;
  }
  let viewHistoryBox = $state(false); // the back / forward arrows' history
  /** Right-click on a view arrow: the history dialog (a menu has no room for a long history). */
  function openViewHistory(e) {
    e.preventDefault();
    viewHistoryBox = true;
  }
  async function openRecentItem(it) {
    try {
      workspace.seedProgress(it, it.lb, it.mode);
      await workspace.openVolume({ lib: it.lib, nodeId: it.node_id || null, bookId: it.book_id, path: it.path });
    } catch (e) {
      error = String(e);
    }
  }
  function openQuickSearch(scope = null) {
    recentBox = false;
    quickScope = scope && scope.lib ? scope : null; // a click passes the event
    quickQuery = null;
    quick = true;
  }
  /** A full-text search page (a click on the button passes the event). */
  function openSearch(scope = null) {
    quick = false;
    workspace.openSearch({ scopes: scope?.scopes ?? [] });
  }

  // window title: the active tab (document with author & library, search, or AI chat),
  // then the program and its version; just the program when nothing is open
  let appInfo = $state(null);
  $effect(() => {
    const tab = workspace.ws.activeTab;
    const prog = `Smart Library${appInfo ? " " + appInfo.version : ""}`;
    let title = prog;
    if (tab?.kind === "doc") {
      const c = workspace.ws.current;
      const lib = c ? libraries.find((l) => l.id === c.lib)?.title : "";
      title = c
        ? [`${c.title}${c.author ? " by " + c.author : ""}`, lib ? `『${lib}』` : "", prog].filter(Boolean).join(" - ")
        : prog;
    } else if (tab?.title) {
      title = `${tab.title} - ${prog}`;
    }
    document.title = title;
    getCurrentWindow().setTitle(title).catch(() => {});
  });

  // the dialogs that can live in a window of their own
  async function popoutPanel(kind) {
    recentBox = false;
    marksBox = false;
    try {
      await openPanelWindow(kind);
    } catch (e) {
      error = String(e);
    }
  }
  function sendDoc() {
    const c = workspace.ws.current;
    emit("current-doc", c ? { ...c } : null).catch(() => {});
  }
  $effect(() => {
    workspace.ws.current;
    sendDoc();
  });
  let aboutBox = $state(false);

  let wsEl = $state();
  let libPanel = $state();

  // ---- unified right AI assistant sidebar
  const AI_MIN = 280;
  let aiOpen = $state(kv.get("ai.open", "0") === "1");
  function setAiOpen(v) {
    aiOpen = !!v;
    kv.set("ai.open", aiOpen ? "1" : "0");
  }
  let aiWidth = $state(Math.max(AI_MIN, Number(kv.get("ai.width", 380)) || 380));
  let aiDragging = $state(false);
  let aiSeq = 0;
  let aiIncoming = $state(null);
  let aiSessionId = $state(null);

  function handleAiRequest(req = {}) {
    if (!settings.aiOn) return;
    if (req.toggle && !req.text && !req.prompt) {
      setAiOpen(!aiOpen);
      return;
    }
    setAiOpen(true);
    if (req.text || req.prompt || req.quotes?.length) {
      const source = req.source || [req.sourceDoc?.title || req.title, req.lb].filter(Boolean).join(" · ");
      aiIncoming = {
        nonce: ++aiSeq,
        text: req.text || "",
        prompt: req.prompt || "",
        sourceDoc: req.sourceDoc || null,
        source,
        append: !!req.append,
        quotes: req.quotes ?? null,
      };
    }
  }

  function startAiDrag(e) {
    e.preventDefault();
    aiDragging = true;
    const x0 = e.clientX;
    const w0 = aiWidth;
    const moveTo = (ev) => {
      aiWidth = Math.round(Math.min(Math.max(AI_MIN, w0 - (ev.clientX - x0)), window.innerWidth * 0.65));
    };
    const stop = () => {
      aiDragging = false;
      window.removeEventListener("pointermove", moveTo);
      window.removeEventListener("pointerup", stop);
      kv.set("ai.width", String(aiWidth));
    };
    window.addEventListener("pointermove", moveTo);
    window.addEventListener("pointerup", stop);
  }
  function aiSplitterKey(e) {
    const d = e.key === "ArrowLeft" ? 20 : e.key === "ArrowRight" ? -20 : 0;
    if (!d) return;
    e.preventDefault();
    aiWidth = Math.max(AI_MIN, aiWidth + d);
    kv.set("ai.width", String(aiWidth));
  }

  // width and visibility of the tree panel
  let sideOpen = $state(kv.get("side.open", "1") !== "0");
  function setSideOpen(v) {
    sideOpen = !!v;
    kv.set("side.open", sideOpen ? "1" : "0");
  }

  const SIDE_MIN = 180;
  let sideWidth = $state(Math.max(SIDE_MIN, Number(kv.get("side.width", 300)) || 300));
  let dragging = $state(false);
  $effect(() => {
    aiOpen = kv.get("ai.open", "0") === "1";
    sideOpen = kv.get("side.open", "1") !== "0";
    if (!aiDragging) aiWidth = Math.max(AI_MIN, Number(kv.get("ai.width", 380)) || 380);
    if (!dragging) sideWidth = Math.max(SIDE_MIN, Number(kv.get("side.width", 300)) || 300);
  });
  function startDrag(e) {
    e.preventDefault();
    dragging = true;
    const x0 = e.clientX;
    const w0 = sideWidth;
    const moveTo = (ev) => {
      sideWidth = Math.round(Math.min(Math.max(SIDE_MIN, w0 + ev.clientX - x0), window.innerWidth * 0.7));
    };
    const stop = () => {
      dragging = false;
      window.removeEventListener("pointermove", moveTo);
      window.removeEventListener("pointerup", stop);
      kv.set("side.width", String(sideWidth));
    };
    window.addEventListener("pointermove", moveTo);
    window.addEventListener("pointerup", stop);
  }
  function splitterKey(e) {
    const d = e.key === "ArrowLeft" ? -20 : e.key === "ArrowRight" ? 20 : 0;
    if (!d) return;
    e.preventDefault();
    sideWidth = Math.max(SIDE_MIN, sideWidth + d);
    kv.set("side.width", String(sideWidth));
  }

  async function locate(doc) {
    if (!sideOpen) setSideOpen(true);
    const ok = await libPanel?.reveal(doc);
    if (!ok) notice = "目录树里没有找到这个文档。";
  }

  function autoRevealTab(target) {
    if (!settings.autoRevealTree || !sideOpen || !target?.lib) return;
    const l = libraries.find((x) => x.id === target.lib);
    if (!l || l.kind === "zim") return;
    libPanel?.reveal(target).catch(() => {});
  }
  let wsReady = false;

  const libraries = $derived(st?.libraries ?? []);
  // Active background tasks (index building, title indexing, git pull, status tasks).
  // Shown via a circular progress indicator on the left rail + a dismissible progress popup.
  const activeTasks = $derived.by(() => {
    const list = [];
    for (const id of Object.keys(progress)) {
      const p = progress[id];
      const title = libraries.find((l) => l.id === id)?.title ?? id;
      if (p.stage) {
        list.push({ id: `idx:${id}`, title: `${title} · 建立全文索引`, detail: p.stage, pct: null });
      } else {
        const pct = Math.min(100, Math.floor((100 * (p.done || 0)) / Math.max(1, p.total || 1)));
        list.push({ id: `idx:${id}`, title: `${title} · 建立全文索引`, detail: `${p.done || 0} / ${p.total || 1}`, pct });
      }
    }
    for (const id of queuedIndexes) {
      if (progress[id]) continue;
      const title = libraries.find((l) => l.id === id)?.title ?? id;
      list.push({ id: `idxq:${id}`, title: `${title} · 建立全文索引`, detail: "排队中", pct: null, queued: true });
    }
    for (const id of Object.keys(titlesProgress)) {
      const p = titlesProgress[id];
      const title = libraries.find((l) => l.id === id)?.title ?? id;
      const pct = Math.min(100, Math.floor((100 * (p.done || 0)) / Math.max(1, p.total || 1)));
      list.push({ id: `ttl:${id}`, title: `${title} · 更新标题列表`, detail: `${p.done || 0} / ${p.total || 1}`, pct });
    }
    for (const id of Object.keys(gitUpdating)) {
      const title = libraries.find((l) => l.id === id)?.title ?? id;
      list.push({ id: `git:${id}`, title: `${title} · 拉取远程更新`, detail: "同步中…", pct: null });
    }
    if (status.text) {
      list.push({ id: "status", title: status.text, detail: "处理中…", pct: null });
    }
    return list;
  });
  const taskOverallPct = $derived.by(() => {
    const known = activeTasks.filter((t) => t.pct != null);
    if (!known.length) return null;
    return Math.round(known.reduce((s, t) => s + t.pct, 0) / known.length);
  });
  let showTasks = $state(false);
  let tasksDismissed = $state(false);
  $effect(() => {
    if (!activeTasks.length) {
      showTasks = false;
      tasksDismissed = false;
    } else if (!tasksDismissed) {
      showTasks = true;
    }
  });
  const RING_R = 7.5;
  const RING_C = 2 * Math.PI * RING_R;

  // the full-text search pages are tabs of the workspace (lib/SearchPage.svelte)

  // ---- sentence of the day (lib/daily.svelte.js): checked on a timer, since the program stays open
  let dailyShown = $state(false);
  let dailyHover = false;
  let dailyTimer = null;
  function showDaily() {
    dailyShown = true;
    dailySeen();
    clearTimeout(dailyTimer);
    const hide = () => (dailyHover ? (dailyTimer = setTimeout(hide, 3000)) : (dailyShown = false));
    dailyTimer = setTimeout(hide, 12000);
  }
  async function openDaily() {
    if (dailyShown) {
      clearTimeout(dailyTimer);
      dailyShown = false;
      return;
    }
    if (!daily.item) {
      await checkDaily(libraries);
      if (!daily.item) {
        notice = "今天的句子还没有：需要先为知识库建立索引。";
        return;
      }
    }
    showDaily();
  }
  async function anotherDaily() {
    try {
      await dailyAgain();
      showDaily();
    } catch (e) {
      error = String(e);
    }
  }
  function openDailySource() {
    const d = daily.item;
    workspace
      .openVolume({ lib: d.lib, bookId: d.book_id, path: d.path, lb: d.lb || null, query: d.sentence, phrase: true })
      .catch((e) => (error = String(e)));
    dailyShown = false;
  }
  $effect(() => {
    // first check a little after start (indexes need to be open), then every 30 minutes
    const first = setTimeout(() => checkDaily(libraries), 15000);
    const every = setInterval(() => checkDaily(libraries), 30 * 60 * 1000);
    return () => {
      clearTimeout(first);
      clearInterval(every);
    };
  });
  onMount(() => {
    const stopUpdateChecks = startPeriodicUpdateChecks();
    refresh().then(() => {
      if (!st?.libraries.length) return;
      api.prepareTitles().catch(() => {});
      // Detect folder libraries with outdated snapshots or external edits right on startup
      // instead of waiting for a window focus cycle; the global backend IndexService serializes them.
      api.checkFolderChanges()
        .then((changed) => {
          for (const c of changed || []) startIndex(c.lib, true);
        })
        .catch(() => {});
    });
    refreshMcpStatus();
    const offKeys = installShortcuts((type) => shortcut(type, readerSelection()));
    api.appInfo().then((i) => (appInfo = i)).catch(() => {});
    const focusMain = async () => {
      const w = getCurrentWindow();
      await w.unminimize().catch(() => {});
      await w.setFocus().catch(() => {});
    };
    // what the windows of their own ask of this one
    const offs = [
      listen("popout-action", (e) => {
        focusMain();
        readerAction(e.payload);
      }),
      listen("popout-shortcut", (e) => {
        focusMain();
        shortcut(e.payload.type, e.payload.text || "", e.payload);
      }),
      listen("panel-open", (e) => {
        focusMain();
        if (e.payload.kind === "recent") openRecentItem(e.payload.item);
        else openMark(e.payload.item);
      }),
      listen("panel-ready", () => sendDoc()),
      listen("ai-note-created", async (e) => {
        await refresh();
        if (e.payload?.lib && e.payload?.id) {
          await libPanel?.showNew(e.payload, false);
        }
        api.prepareTitles().catch(() => {});
      }),
      listen("library-mutated", async (e) => {
        const lib = e.payload?.lib;
        const path = e.payload?.path;
        await refresh();
        if (lib) libPanel?.reloadNode?.(lib, "");
        if (lib && path) workspace.refreshDocument(lib, path);
      }),
      listen("note-index-synced", refresh),
    ];
    const un0a = api.onTitlesProgress((p) => (titlesProgress[p.lib] = p));
    const un0b = api.onTitlesDone((d) => delete titlesProgress[d.lib]);
    const un1 = api.onIndexProgress((p) => (progress[p.lib] = p));
    const un1q = api.onIndexQueue((ids) => (queuedIndexes = Array.isArray(ids) ? ids : []));
    const un2 = api.onIndexDone((d) => {
      delete progress[d.lib];
      const l = libraries.find((x) => x.id === d.lib);
      // Success is silent: the left rail and progress popup already show the run.
      // Only failures and skipped files are worth interrupting the reader.
      if (!d.ok) error = `${l?.title ?? d.lib}：${d.message}`;
      else if (d.issues > 0) push("notice", `${l?.title ?? d.lib}：${d.message}`, [
        { label: "查看索引报告", onClick: () => openIndexDialog(d.lib, "report") },
      ]);
      refresh();
    });
    let closing = false;
    const win = getCurrentWindow();
    const offClose = win.onCloseRequested(async (event) => {
      event.preventDefault();
      if (closing) return;
      closing = true;
      try {
        await workspace.flushDrafts();
        await workspace.flush();
        await win.destroy();
      } catch (e) {
        error = e.message || String(e);
        closing = false;
      }
    });
    const flush = () => { if (!closing) workspace.flush(); };
    window.addEventListener("beforeunload", flush);
    return () => {
      un0a.then((f) => f());
      un0b.then((f) => f());
      un1.then((f) => f());
      un1q.then((f) => f());
      un2.then((f) => f());
      offClose.then((f) => f());
      window.removeEventListener("beforeunload", flush);
      stopUpdateChecks();
      offKeys();
      offs.forEach((p) => p.then((f) => f()));
    };
  });

  let sideAiPanel = $state(null);
  $effect(() => {
    workspace.registerSideAiPanel(sideAiPanel);
    return () => workspace.registerSideAiPanel(null);
  });

  $effect(() => {
    workspace.setLibraries(libraries);
    workspace.setStartState({
      libraries: libraries.map((library) => ({ ...library, building: library.building || !!progress[library.id] })),
      aiConfigured,
      mcpRunning: mcpState.running,
    });
  });

  $effect(() => {
    if (wsEl && st && !wsReady) {
      wsReady = true;
      workspace.init(wsEl, {
        libraries: st.libraries,
        onlocate: locate,
        onactivetab: autoRevealTab,
        onaction: readerAction,
        onai: handleAiRequest,
        onaidock: (payload) => {
          setAiOpen(true);
          if (payload?.sessionId) {
            aiIncoming = { nonce: ++aiSeq, sessionId: payload.sessionId };
          }
        },
        oncopypath: copyTabPath,
        ontreepath: (d) => libPanel?.treePath(d),
        onnodepath: (v) => libPanel?.nodePath(v.lib, { bookId: v.book_id ?? null, path: v.path }) || "",
        onindexdialog: openIndexDialog,
        onsearchsetup: (action) => {
          if (action.type === "folder") binding = { path: "", kind: "folder" };
          else if (action.type === "note") libPanel?.newNote();
          else if (action.type === "index") startIndex(action.id);
        },
        startActions: {
          onbind: (kind = "") => (binding = { path: "", kind }),
          onsearch: () => openSearch(),
          onquick: () => openQuickSearch(),
          onrecent: () => openRecent(),
          onopenrecent: (it) => openRecentItem(it),
          onai: () => {
            if (!settings.aiOn) updateSettings({ aiOn: true });
            setAiOpen(true);
          },
          onsettings: (tab) => openSettings(tab),
          onnewnote: () => libPanel?.newNote(),
          onnewmindmap: () => libPanel?.newMindMap(),
          onnewwhiteboard: () => libPanel?.newWhiteboard(),
          ondiary: () => libPanel?.openDiary(),
        },
      }).catch((e) => (error = String(e)));
    }
  });

  // Global index scheduling lives in the backend IndexService (`build_index`).
  // The frontend only tracks waiting IDs reported by `index-queue` and submits
  // outdated/stale libraries once per session.
  const autoIndexed = new Set();
  let queuedIndexes = $state([]);
  function removeQueuedIndex(id) {
    queuedIndexes = queuedIndexes.filter((q) => q !== id);
  }
  function queueAutoIndex(libs) {
    for (const l of libs ?? []) {
      if (l.error || l.building || progress[l.id] || autoIndexed.has(l.id)) continue;
      const outdated = !l.index_ready && l.index_outdated;
      const stale = l.index_ready && l.index_data_version && l.data_version && l.index_data_version !== l.data_version;
      if (!outdated && !stale) continue;
      autoIndexed.add(l.id);
      startIndex(l.id, false);
    }
  }

  /** Update library status and auto-start indexing for any newly created library (e.g. default diary/notes). */
  function applyLibrariesStatus(nextStatus) {
    const before = new Set(libraries.map((l) => l.id));
    st = nextStatus;
    const added = (nextStatus?.libraries ?? []).filter((l) => !before.has(l.id));
    for (const l of added) {
      if (!l.index_ready && !l.building && !l.error) startIndex(l.id);
    }
    queueAutoIndex(nextStatus?.libraries);
  }

  async function refresh() {
    try {
      st = await api.status();
      queueAutoIndex(st?.libraries);
    } catch (e) {
      error = String(e);
    }
  }

  async function openNode(lib, node, key = "") {
    try {
      if (!node) {
        workspace.openFolder({ lib: lib.id, rel: "", key: "", title: lib.title });
        return;
      }
      if (node.book_id || node.path) {
        await workspace.openVolume({ lib: lib.id, nodeId: node.node_id || null, bookId: node.book_id, path: node.path ?? node.start });
        return;
      }
      workspace.openFolder({ lib: lib.id, rel: node.rel || "", key: key || "", title: node.title });
    } catch (e) {
      error = String(e);
    }
  }

  async function openQuick(item) {
    try {
      if (item.kind === "folder") {
        workspace.openFolder({ lib: item.lib, rel: item.path || "", title: item.title || "" });
        await libPanel?.reveal({ lib: item.lib, rel: item.path || "", isFolder: true });
        return;
      }
      // a citation's quote is highlighted as a phrase
      await workspace.openVolume({
        lib: item.lib,
        bookId: item.book_id,
        path: item.path,
        lb: item.lb,
        query: item.quote ?? null,
        phrase: !!item.quote,
      });
    } catch (e) {
      error = String(e);
    }
  }

  function bound(newStatus, meta = null) {
    const before = new Set(libraries.map((l) => l.id));
    st = newStatus;
    binding = null;
    const added = newStatus.libraries.filter((l) => !before.has(l.id));
    const toIndex = added.filter((l) => !l.index_ready && !l.building && !l.error);
    for (const l of toIndex) startIndex(l.id);
    if (meta?.imported) {
      notice = toIndex.length
        ? `已导入「${meta.title}」：${meta.count} ${meta.unit}，正在后台建立索引…`
        : `已导入「${meta.title}」：${meta.count} ${meta.unit}。`;
    } else {
      notice = added.length
        ? toIndex.length
          ? `已添加：${added.map((l) => l.title).join("、")}，正在后台建立索引…`
          : `已添加：${added.map((l) => l.title).join("、")}。`
        : "目录树已更新。";
    }
    api.prepareTitles().catch(() => {});
  }

  let unbindRemoteDlg = $state(null);
  let gitStatus = $state({}); // lib id -> { dirty, has_update, error }
  let gitUpdating = $state({}); // lib id -> true
  let gitNotified = new Set();

  async function pullRemoteLibraries(targets, opts = {}) {
    for (const l of targets) {
      await updateRemoteLibrary(l, opts);
    }
  }

  async function checkGitStatus(fetch = false, notifyUpdates = false) {
    if (!libraries.some((l) => l.remote)) return;
    try {
      const list = await api.gitStatusAll(fetch);
      const autoPullTargets = [];
      const promptCleanTargets = [];
      const promptDirtyTargets = [];
      for (const item of list || []) {
        gitStatus[item.lib] = item;
        const l = libraries.find((x) => x.id === item.lib);
        if (!item.has_update) {
          gitNotified.delete(item.lib);
          continue;
        }
        if (!notifyUpdates || !l) continue;
        if (item.dirty) {
          if (!gitNotified.has(item.lib)) {
            gitNotified.add(item.lib);
            promptDirtyTargets.push(l);
          }
        } else if (settings.gitAutoPull) {
          if (!gitUpdating[l.id] && !l.building && !progress[l.id] && !gitNotified.has(item.lib)) {
            autoPullTargets.push(l);
          }
        } else if (!gitNotified.has(item.lib)) {
          gitNotified.add(item.lib);
          promptCleanTargets.push(l);
        }
      }
      if (autoPullTargets.length) {
        pullRemoteLibraries(autoPullTargets, { auto: true });
      }
      if (promptCleanTargets.length) {
        const names = promptCleanTargets.map((l) => l.title).join("、");
        push("notice", `远程知识库「${names}」有可用更新。`, [
          {
            label: "更新",
            primary: true,
            title: "立即拉取并合并远程最新内容，并更新索引",
            onClick: () => pullRemoteLibraries(promptCleanTargets),
          },
          {
            label: "更新并开启自动更新",
            title: "立即拉取更新，并开启自动更新：以后检测到更新且本地无修改时自动拉取合并；若本地有修改仍只提示，避免冲突",
            onClick: () => {
              updateSettings({ gitAutoPull: true });
              pullRemoteLibraries(promptCleanTargets);
            },
          },
        ]);
      }
      if (promptDirtyTargets.length) {
        const names = promptDirtyTargets.map((l) => l.title).join("、");
        push("notice", `远程知识库「${names}」有可用更新，但本地存在未提交修改，为避免冲突未自动合并。`, [
          {
            label: "打开本地文件夹",
            title: "打开本地 Git 文件夹手动处理修改，处理完成后可点击目录树中的「有更新」或右键更新",
            onClick: () => {
              for (const l of promptDirtyTargets) {
                api.openInFileManager(l.id, null).catch((e) => (error = String(e)));
              }
            },
          },
        ]);
      }
    } catch {}
  }

  $effect(() => {
    const hasRemotes = libraries.some((l) => l.remote);
    if (!hasRemotes) return;
    const first = setTimeout(() => checkGitStatus(true, true), 20000);
    const every = setInterval(() => checkGitStatus(true, true), 30 * 60 * 1000);
    return () => {
      clearTimeout(first);
      clearInterval(every);
    };
  });

  async function updateRemoteLibrary(l, opts = {}) {
    if (gitUpdating[l.id]) return;
    gitUpdating[l.id] = true;
    try {
      const r = await api.gitPullLibrary(l.id);
      const targetId = r.new_id ?? l.id;
      gitStatus[targetId] = { lib: targetId, dirty: false, has_update: false, error: null };
      gitNotified.delete(l.id);
      if (r.id_changed || r.title_changed) {
        await refresh();
      }
      if (r.id_changed) {
        await libPanel?.reloadNode(targetId, null);
        startIndex(targetId, false);
        notice = `已更新「${r.title}」并同步标准知识库 ID，正在后台重建索引…`;
        api.prepareTitles().catch(() => {});
      } else if (r.updated) {
        await libPanel?.reloadNode(targetId, null);
        startIndex(targetId, true);
        notice = opts.auto
          ? `已自动拉取并合并「${r.title}」，正在后台更新索引…`
          : `已更新「${r.title}」，正在后台更新索引…`;
        api.prepareTitles().catch(() => {});
      } else if (!opts.auto) {
        notice = `「${r.title}」已是最新版本。`;
      }
    } catch (e) {
      if (opts.auto) gitNotified.add(l.id);
      error = opts.auto ? `自动更新「${l.title}」失败：${String(e)}` : String(e);
      checkGitStatus(false, false);
    } finally {
      delete gitUpdating[l.id];
    }
  }

  async function confirmUnbindRemote(l, deleteLocal) {
    removeQueuedIndex(l.id);
    await workspace.closeLibrary(l.id);
    st = await api.unbindLibrary(l.id, deleteLocal);
    delete gitStatus[l.id];
    gitNotified.delete(l.id);
    unbindRemoteDlg = null;
    notice = deleteLocal ? `已解除绑定并删除本地数据：${l.title}` : `已解除绑定：${l.title}`;
  }

  async function unbind(l) {
    if (l.remote) {
      unbindRemoteDlg = l;
      return;
    }
    const own = l.kind === "notes";
    const ok = await ask(
      own
        ? `删除知识库「${l.title}」？\n里面的全部笔记会被永久删除，不能恢复。`
        : `解除绑定「${l.title}」？\n这会删除该知识库的搜索索引。原始资料将保留在磁盘上。`,
      {
        title: own ? "删除知识库" : "解除绑定",
        kind: "warning",
        okLabel: own ? "永久删除" : "解除绑定",
        cancelLabel: "取消",
      },
    );
    if (!ok) return;
    try {
      removeQueuedIndex(l.id);
      await workspace.closeLibrary(l.id);
      st = await api.unbindLibrary(l.id);
      notice = `${own ? "已删除" : "已解除绑定"}：${l.title}`;
    } catch (e) {
      error = String(e);
    }
  }

  async function startIndex(id, incremental = false) {
    if (!id) return;
    try {
      await api.buildIndex(id, incremental);
    } catch (e) {
      error = String(e);
    }
  }
</script>

<div class="app">

  <div class="body">
    <aside class="rail" aria-label="主功能栏">
      <div class="rail-top">
        <button class="rail-btn" class:on={sideOpen} onclick={() => setSideOpen(!sideOpen)}
          title={sideOpen ? "收起知识库目录" : "展开知识库目录"} aria-label="知识库目录" aria-pressed={sideOpen}>
          <Icon name="library" size={18} /><span>目录</span>
        </button>
        <button class="rail-btn" onclick={openSearch}
          title={formatShortcut("search", settings.shortcuts) ? `全文搜索（${formatShortcut("search", settings.shortcuts)}）` : "全文搜索"} aria-label="全文搜索">
          <Icon name="search" size={18} /><span>搜索</span>
        </button>
        <button class="rail-btn" onclick={openQuickSearch}
          title={`标题快搜（双击 Shift${formatShortcut("quick", settings.shortcuts) ? ` 或 ${formatShortcut("quick", settings.shortcuts)}` : ""}）`} aria-label="标题快搜">
          <Icon name="plane" size={18} /><span>快搜</span>
        </button>
        <button class="rail-btn" onclick={() => openDictWindow("")}
          title={formatShortcut("dict", settings.shortcuts) ? `查词典（${formatShortcut("dict", settings.shortcuts)}）` : "查词典"} aria-label="查词典">
          <Icon name="dict" size={18} /><span>词典</span>
        </button>
        <button class="rail-btn" onclick={openMarks}
          title={formatShortcut("marks", settings.shortcuts) ? `收藏与标签（${formatShortcut("marks", settings.shortcuts)}）` : "收藏与标签"} aria-label="收藏与标签">
          <Icon name="bookmark" size={18} /><span>收藏</span>
        </button>
        <button class="rail-btn" onclick={openRecent}
          title={formatShortcut("recent", settings.shortcuts) ? `最近访问（${formatShortcut("recent", settings.shortcuts)}）` : "最近访问"} aria-label="最近访问">
          <Icon name="clock" size={18} /><span>最近</span>
        </button>
        {#if settings.aiOn}
          <button class="rail-btn ai-rail" class:on={aiOpen} onclick={() => setAiOpen(!aiOpen)}
            title={formatShortcut("ai", settings.shortcuts) ? `打开 / 收起右侧 AI 助手栏（${formatShortcut("ai", settings.shortcuts)}）` : "打开 / 收起右侧 AI 助手栏"}
            aria-label="AI 助手" aria-pressed={aiOpen}>
            <Icon name="sparkles" size={18} /><span>AI</span>
            {#if !aiConfigured}<span class="rail-dot warn" title="待配置模型"></span>{/if}
          </button>
        {/if}
      </div>
      {#if !sideOpen}
        <div class="rail-mid" aria-label="视图切换">
          <button class="rail-nav-btn" class:off={!workspace.ws.canBack} aria-disabled={!workspace.ws.canBack}
            onclick={() => workspace.ws.canBack && workspace.navigateHistory(-1)} oncontextmenu={openViewHistory}
            title={`上一个视图（${formatShortcut("nav-back", settings.shortcuts) ? `${formatShortcut("nav-back", settings.shortcuts)}；` : ""}右键：视图历史）`} aria-label="上一个视图">
            <Icon name="arrow-left" size={18} />
          </button>
          <button class="rail-nav-btn" class:off={!workspace.ws.canForward} aria-disabled={!workspace.ws.canForward}
            onclick={() => workspace.ws.canForward && workspace.navigateHistory(1)} oncontextmenu={openViewHistory}
            title={`下一个视图（${formatShortcut("nav-forward", settings.shortcuts) ? `${formatShortcut("nav-forward", settings.shortcuts)}；` : ""}右键：视图历史）`} aria-label="下一个视图">
            <Icon name="arrow-right" size={18} />
          </button>
        </div>
      {/if}
      <div class="rail-foot">
        {#if activeTasks.length}
          <button class="rail-btn task-rail" class:on={showTasks}
            onclick={() => { showTasks = !showTasks; if (!showTasks) tasksDismissed = true; }}
            title={`进行中的后台任务（${activeTasks.length} 项）— 点击查看详情`} aria-label="后台任务进度">
            <svg class="ring" class:spin={taskOverallPct == null} viewBox="0 0 20 20" width="18" height="18" aria-hidden="true">
              <circle class="ring-bg" cx="10" cy="10" r={RING_R} />
              <circle class="ring-fg" cx="10" cy="10" r={RING_R}
                stroke-dasharray={RING_C}
                stroke-dashoffset={taskOverallPct == null ? RING_C * 0.72 : RING_C * (1 - taskOverallPct / 100)} />
            </svg>
            <span>{taskOverallPct == null ? "进度" : `${taskOverallPct}%`}</span>
          </button>
        {/if}
        <button class="rail-btn" class:mcp-on={mcpState.running} onclick={() => openSettings("mcp")}
          title={mcpState.running ? `本地 Agent (MCP) 运行中：${mcpState.url}（点击查看接入配置）` : "本地 Agent (MCP) 未开启（点击配置外部 AI 客户端接入）"}
          aria-label="本地 Agent (MCP)">
          <Icon name="sliders" size={17} /><span>MCP</span>
          <span class="rail-dot" class:ok={mcpState.running}></span>
        </button>
        {#if settings.dailyOn}
          <button class="rail-btn" class:on={dailyShown} onclick={openDaily} title="每日一句" aria-label="每日一句">
            <Icon name="speaker" size={17} /><span>一句</span>
            {#if daily.item && !daily.seen}<span class="badge">1</span>{/if}
          </button>
        {/if}
        <button class="rail-btn" class:on={showLog} onclick={toggleLog} title="本次运行期间的消息" aria-label="消息">
          <Icon name="message" size={17} /><span>消息</span>
          {#if unreadLog}<span class="badge">{unreadLog}</span>{/if}
        </button>
        <button class="rail-btn" onclick={() => openSettings("appearance")}
          title={formatShortcut("settings", settings.shortcuts) ? `设置（${formatShortcut("settings", settings.shortcuts)}）` : "设置"} aria-label="设置">
          <Icon name="gear" size={17} /><span>设置</span>
        </button>
        <button class="rail-btn" onclick={() => (aboutBox = true)}
          title={hasPendingUpdate() ? `关于（发现新版本 ${updateState.version}）` : "关于"} aria-label="关于">
          <Icon name="info" size={17} /><span>关于</span>
          {#if hasPendingUpdate()}<span class="rail-dot ok"></span>{/if}
        </button>
      </div>
    </aside>

    <nav class="side" class:collapsed={!sideOpen} aria-label="知识库目录" style="width: {sideWidth}px">
      <div class="side-head">
        <span class="side-title">知识库</span>
        <span class="side-head-actions">
          <button class="add-btn" onclick={(e) => { const r = e.currentTarget.getBoundingClientRect(); libPanel?.addMenu(r.left, r.bottom + 2); }} title="添加知识库、笔记、脑图或白板" aria-label="添加">
            <Icon name="plus" size={14} /><span>添加</span>
          </button>
          <span class="side-nav">
            <button class="icon" class:off={!workspace.ws.canBack} aria-disabled={!workspace.ws.canBack}
              onclick={() => workspace.ws.canBack && workspace.navigateHistory(-1)} oncontextmenu={openViewHistory}
              title={`上一个视图（${formatShortcut("nav-back", settings.shortcuts) ? `${formatShortcut("nav-back", settings.shortcuts)}；` : ""}右键：视图历史）`} aria-label="上一个视图">
              <Icon name="arrow-left" size={16} />
            </button>
            <button class="icon" class:off={!workspace.ws.canForward} aria-disabled={!workspace.ws.canForward}
              onclick={() => workspace.ws.canForward && workspace.navigateHistory(1)} oncontextmenu={openViewHistory}
              title={`下一个视图（${formatShortcut("nav-forward", settings.shortcuts) ? `${formatShortcut("nav-forward", settings.shortcuts)}；` : ""}右键：视图历史）`} aria-label="下一个视图">
              <Icon name="arrow-right" size={16} />
            </button>
          </span>
        </span>
      </div>
      <div class="tree">
        {#if st}
          <LibraryPanel
            bind:this={libPanel}
            {libraries}
            {progress}
            titles={titlesProgress}
            {gitStatus}
            {gitUpdating}
            onopen={openNode}
            onbind={(kind = "") => (binding = { path: "", kind: typeof kind === "string" ? kind : "" })}
            onrebind={(l) => (binding = { path: l.source, kind: "" })}
            onrelink={(l) => (relinkDialog = l)}
            onunbind={unbind}
            onindex={startIndex}
            onindexdialog={openIndexDialog}
            onupdate={updateRemoteLibrary}
            onlocalgit={(l) => (localGitDlg = l)}
            ongitstatus={(fetch) => checkGitStatus(fetch, false)}
            onsearchfrom={searchFrom}
            ondoctags={openDocTagsFromTree}
            onprops={propsFromTree}
            oncopy={copyPath}
            onexport={(lib, sel, label, name, nodePath = "") => (exportDlg = { lib, sel, label, name, nodePath })}
            onimport={importLibrary}
            onlibs={async () => applyLibrariesStatus(await api.status())}
            onnotice={(msg) => (notice = msg)}
            onerror={(e) => (error = e)} />
        {:else}
          <p class="muted">载入中…</p>
        {/if}
      </div>
    </nav>
    {#if sideOpen}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
      <div class="splitter" class:dragging role="separator" aria-orientation="vertical" aria-label="调整目录宽度"
        aria-valuenow={sideWidth} tabindex="0" onpointerdown={startDrag} onkeydown={splitterKey}
        ondblclick={() => (sideWidth = 300)} title="拖动调整宽度，双击还原"></div>
    {/if}
    <main class="content" bind:this={wsEl}></main>
    {#if settings.aiOn && aiOpen}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
      <div class="splitter ai-splitter" class:dragging={aiDragging} role="separator" aria-orientation="vertical" aria-label="调整 AI 助手宽度"
        aria-valuenow={aiWidth} tabindex="0" onpointerdown={startAiDrag} onkeydown={aiSplitterKey}
        ondblclick={() => (aiWidth = 380)} title="拖动调整宽度，双击还原"></div>
      <div class="ai-dock" style="width: {aiWidth}px">
        <AiPanel
          bind:this={sideAiPanel}
          scopeKind="unified"
          doc={workspace.ws.activeDoc}
          searchContext={workspace.ws.activeSearch}
          incoming={aiIncoming}
          onIncomingConsumed={() => (aiIncoming = null)}
          onEditDoc={workspace.ws.activeDoc?.writable ? workspace.ws.activeDoc.editDoc : null}
          onOpenDoc={(req) => workspace.openVolume(req).catch((e) => (error = String(e)))}
          onLibraryChanged={(lib, path) => {
            refresh();
            if (lib) libPanel?.reloadNode?.(lib, "");
            if (lib && path) workspace.refreshDocument(lib, path);
          }}
          onSessionChange={({ sessionId }) => (aiSessionId = sessionId)}
          onPopout={() => {
            setAiOpen(false);
            workspace.openAiWindow({ sessionId: aiSessionId });
          }}
          onOpenSettings={(tab) => openSettings(tab)}
          onClose={() => setAiOpen(false)} />
      </div>
    {/if}
  </div>
</div>

<div class="dock-popups">
  {#if dailyShown && daily.item}
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div class="daily" role="status" transition:fly={{ y: 10, duration: motionDur(170), easing: cubicOut }} onmouseenter={() => (dailyHover = true)} onmouseleave={() => (dailyHover = false)}>
      <div class="log-head">
        <strong>每日一句</strong>
        <span class="grow"></span>
        <button class="link" onclick={openDailySource}>打开原文</button>
        <button class="link" onclick={anotherDaily}>换一句</button>
        <button class="link" onclick={() => (dailyShown = false)}>关闭</button>
      </div>
      <p class="sentence">{daily.item.sentence}</p>
      <div class="src muted">
        《{daily.item.title}》{daily.item.subtitle}{daily.item.lb ? ` · ${daily.item.lb}` : ""}
      </div>
    </div>
  {/if}

  {#if showTasks && activeTasks.length}
    <div class="task-pop" role="status" aria-label="后台任务进度" transition:fly={{ y: 10, duration: motionDur(170), easing: cubicOut }}>
      <div class="log-head">
        <strong>后台任务（{activeTasks.length}）</strong>
        <span class="grow"></span>
        <button class="link" onclick={() => { showTasks = false; tasksDismissed = true; }}>收起</button>
      </div>
      <div class="task-list">
        {#each activeTasks as t (t.id)}
          <div class="task-item">
            <div class="task-row">
              <span class="task-title">{t.title}</span>
              <span class="muted task-meta">{t.pct != null ? `${t.pct}%（${t.detail}）` : t.detail}</span>
            </div>
            {#if t.pct != null}
              <progress value={t.pct} max="100"></progress>
            {:else if !t.queued}
              <progress></progress>
            {/if}
          </div>
        {/each}
      </div>
    </div>
  {/if}

  {#if showLog}
    <div class="log" role="dialog" aria-label="消息列表" transition:fly={{ y: 10, duration: motionDur(170), easing: cubicOut }}>
      <div class="log-head">
        <strong>消息</strong>
        <span class="grow"></span>
        <button class="link" onclick={() => { log = []; }}>清空</button>
        <button class="link" onclick={() => (showLog = false)}>关闭</button>
      </div>
      {#each log as m (m.id)}
        <div class="log-item" class:error={m.kind === "error"}><time>{m.time}</time> {m.text}</div>
      {:else}
        <p class="muted">还没有消息。</p>
      {/each}
    </div>
  {/if}
</div>

{#if toast}
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div class="toast" class:error={toast.kind === "error"} role={toast.kind === "error" ? "alert" : "status"}
    transition:fly={{ y: 12, duration: motionDur(170), easing: cubicOut }}
    onmouseenter={onToastEnter} onmouseleave={onToastLeave}>
    <div class="toast-body">
      <span>{toast.text}</span>
      {#if toast.actions?.length}
        <div class="toast-actions">
          {#each toast.actions as act}
            <button
              type="button"
              class:primary={act.primary}
              title={act.title || ""}
              onclick={() => {
                dismissToast();
                act.onClick?.();
              }}
            >{act.label}</button>
          {/each}
        </div>
      {/if}
    </div>
    <button type="button" class="toast-close" onclick={dismissToast} aria-label="关闭" title="关闭">
      <svg viewBox="0 0 26 26" width="26" height="26" aria-hidden="true">
        {#if toastCounting}
          <circle class="ring-track" cx="13" cy="13" r={TOAST_RING_R} />
          <circle
            class="ring-progress"
            cx="13"
            cy="13"
            r={TOAST_RING_R}
            transform="rotate(-90 13 13)"
            stroke-dasharray={TOAST_RING_C}
            stroke-dashoffset={TOAST_RING_C * (1 - toastProgress)}
          />
        {/if}
        <path class="close-x" d="M9.5 9.5l7 7M16.5 9.5l-7 7" />
      </svg>
    </button>
  </div>
{/if}

{#if exportDlg}
  <ExportDialog lib={exportDlg.lib} sel={exportDlg.sel} label={exportDlg.label} name={exportDlg.name} nodePath={exportDlg.nodePath}
    ondone={(r) => (notice = `已导出 ${r.docs} 项：${r.path}`)} onclose={() => (exportDlg = null)} />
{/if}

{#if indexDialogLibrary}
  {#key `${indexDialog.id}:${indexDialog.mode}`}
    <LibraryIndexDialog library={indexDialogLibrary} mode={indexDialog.mode}
      building={!!progress[indexDialog.id] || indexDialogLibrary.building}
      onapply={updateFolderRules} onclose={() => (indexDialog = null)} />
  {/key}
{/if}

{#if relinkDialog}
  <RelinkLibraryDialog
    library={relinkDialog}
    siblings={bookcaseSiblings(relinkDialog)}
    onapply={relinkSource}
    onclose={() => (relinkDialog = null)}
  />
{/if}

{#if localGitDlg}
  <LocalGitDialog
    library={localGitDlg}
    onpulled={async (l, res) => {
      if (res?.id_changed || res?.title_changed) {
        await refresh();
      }
      const targetId = res?.new_id ?? l.id;
      const targetLib = libraries.find((x) => x.id === targetId) ?? l;
      await libPanel?.refreshLibrarySource(targetLib);
      await startIndex(targetId, !res?.id_changed);
      api.prepareTitles().catch(() => {});
    }}
    onnotice={(msg) => (notice = msg)}
    onclose={() => (localGitDlg = null)} />
{/if}

{#if importConflictDlg}
  <div class="import-mask" role="dialog" aria-modal="true" aria-label="导入冲突处理">
    <div class="dialog dialog-shell" style="width: min(500px, 92vw);">
      <DialogHeader
        title={`导入冲突：${importConflictDlg.title}`}
        path={importConflictDlg.pathText}
        onclose={() => (importConflictDlg = null)} />
      <div class="dialog-content">
        <p style="margin: 0 0 8px;">
          目标位置已存在 {importConflictDlg.conflicts.length} 篇同名笔记：
        </p>
        <p class="muted" style="margin: 0 0 12px; font-size: 13px; word-break: break-word;">
          {importConflictDlg.conflicts.slice(0, 8).join("、")}{importConflictDlg.conflicts.length > 8 ? " 等" : ""}
        </p>
        <p style="margin: 0 0 8px; font-size: 13px; font-weight: 500;">请选择处理方式：</p>
        <div class="import-policy-list" role="radiogroup" aria-label="冲突处理方式">
          <label class="import-policy-opt">
            <input type="radio" name="notes-import-policy" value="keep_both" bind:group={importConflictDlg.policy} />
            <span><strong>保留两份</strong><span class="muted"> — 原笔记不变，新导入文档自动重命名</span></span>
          </label>
          <label class="import-policy-opt">
            <input type="radio" name="notes-import-policy" value="keep_existing" bind:group={importConflictDlg.policy} />
            <span><strong>保留源数据</strong><span class="muted"> — 跳过同名文档，仅导入不冲突的内容</span></span>
          </label>
          <label class="import-policy-opt">
            <input type="radio" name="notes-import-policy" value="overwrite" bind:group={importConflictDlg.policy} />
            <span><strong>保留新数据（覆盖）</strong><span class="muted"> — 用导入内容替换同名原文档</span></span>
          </label>
        </div>
      </div>
      <div class="actions">
        <button type="button" onclick={() => (importConflictDlg = null)}>取消</button>
        <button
          type="button"
          class="primary"
          onclick={async () => {
            const dlg = importConflictDlg;
            importConflictDlg = null;
            if (dlg) await runImportIntoNotes(dlg.path, dlg.target, dlg.policy);
          }}>继续导入</button>
      </div>
    </div>
  </div>
{/if}

{#if importing}
  <div class="import-mask" role="dialog" aria-modal="true" aria-label="正在导入">
    <div class="dialog dialog-shell import-busy">
      <div class="dialog-content">
        <p style="margin: 0 0 8px; font-weight: 500;">正在导入数据包…</p>
        <progress style="width: 100%;"></progress>
        <p class="muted" style="margin: 8px 0 0; font-size: 13px;">正在解压并写入笔记，请勿关闭窗口。</p>
      </div>
    </div>
  </div>
{/if}

{#if clipDlg}
  <ClipDialog text={clipDlg.text} vol={clipDlg.vol} clips={clipDlg.clips} path={clipPath}
    onok={(req) => doClip(req, clipDlg)} onclose={() => (clipDlg = null)} />
{/if}

{#if propsDlg}
  {@const propsLib = libraries.find((l) => l.id === propsDlg.lib) ?? null}
  <PropsDialog
    {...propsDlg}
    library={propsLib}
    isRoot={!propsDlg.bookId && !propsDlg.path}
    building={!!progress[propsDlg.lib] || !!propsLib?.building}
    gitUpdating={!!gitUpdating[propsDlg.lib]}
    onindex={propsLib ? () => startIndex(propsLib.id) : null}
    onrules={propsLib?.kind === "folder" ? () => { const id = propsLib.id; propsDlg = null; openIndexDialog(id, "rules"); } : null}
    onrelink={propsLib && propsLib.kind !== "notes" ? () => { const lib = propsLib; propsDlg = null; relinkDialog = lib; } : null}
    onclose={() => (propsDlg = null)}
    onsaved={() => {
      workspace.refreshLibraryTabProps(propsDlg?.lib);
    }}
  />
{/if}

{#if tagDlg}
  <TagDialog {...tagDlg} onclose={() => (tagDlg = null)} />
{/if}

{#if marksBox}
  <MarksDialog doc={workspace.ws.current} onopen={openMark} onclose={() => (marksBox = false)} onpopout={() => popoutPanel("marks")} />
{/if}

{#if pinyinDlg}
  <PinyinDialog text={pinyinDlg} onclose={() => (pinyinDlg = "")} />
{/if}

<UpdateDialog />

{#if aboutBox}
  <AboutDialog info={appInfo} oncheckupdate={() => { aboutBox = false; checkUpdates(true); }} onclose={() => (aboutBox = false)} />
{/if}

{#if settingsBox}
  <SettingsDialog
    dataDir={appInfo?.data_dir ?? ""}
    configDir={appInfo?.config_dir ?? ""}
    initialTab={settingsTab}
    onmcpchange={(next) => (mcpState = { ...mcpState, ...next })}
    onclose={() => { settingsBox = false; refreshMcpStatus(); }} />
{/if}

{#if recentBox}
  <RecentDialog onopen={openRecentItem} onclose={() => (recentBox = false)} onpopout={() => popoutPanel("recent")} />
{/if}

{#if viewHistoryBox}
  <ViewHistoryDialog onclose={() => (viewHistoryBox = false)} />
{/if}

{#if quick}
  <QuickSearch {libraries} scope={quickScope} initialQuery={quickQuery} onopen={openQuick} onclose={() => (quick = false)} />
{/if}

{#if binding}
  <BindDialog initialPath={binding.path} initialKind={binding.kind} existingTitles={libraries.map((l) => l.title)} onclose={() => (binding = null)} onbound={bound} />
{/if}

{#if unbindRemoteDlg}
  <UnbindRemoteDialog lib={unbindRemoteDlg} onconfirm={confirmUnbindRemote} onclose={() => (unbindRemoteDlg = null)} />
{/if}

<style>
  .app { display: flex; flex-direction: column; height: 100%; }
  .badge {
    position: absolute; top: -2px; right: -4px; min-width: 14px; padding: 0 3px; border-radius: 7px;
    background: var(--accent); color: var(--paper); font-size: 10px; line-height: 14px; text-align: center;
  }
  .dock-popups {
    position: fixed; left: 64px; bottom: 16px; z-index: 995;
    display: flex; flex-direction: column; gap: 10px; align-items: flex-start;
    max-height: calc(100vh - 32px); pointer-events: none;
  }
  .dock-popups > * { pointer-events: auto; }
  .daily {
    width: min(460px, calc(100vw - 80px));
    padding: 10px 14px; border-radius: 8px; background: var(--paper); border: 1px solid var(--accent);
    box-shadow: 0 6px 24px rgba(0, 0, 0, 0.22);
  }
  .daily .sentence { margin: 2px 0 6px; font-size: 17px; line-height: 1.75; }
  .daily .src { font-size: 12.5px; }
  .toast {
    position: fixed; right: 16px; bottom: 16px; z-index: 1000; max-width: min(520px, calc(100vw - 32px));
    display: flex; gap: 10px; align-items: flex-start; padding: 10px 14px; border-radius: 8px;
    background: var(--paper); border: 1px solid var(--line); box-shadow: 0 6px 24px rgba(0, 0, 0, 0.22);
    white-space: pre-wrap; overflow-wrap: anywhere;
  }
  .toast-body { display: flex; flex-direction: column; gap: 8px; min-width: 0; }
  .toast-actions { display: flex; flex-wrap: wrap; gap: 6px; }
  .toast-actions button { padding: 3px 10px; font-size: 12.5px; }
  .toast.error { background: var(--hl-bg); color: var(--hl); border-color: var(--hl); }
  .toast-close {
    flex: none; display: inline-flex; align-items: center; justify-content: center;
    width: 26px; height: 26px; padding: 0; margin: -2px -4px -2px 0;
    border: none; border-radius: 50%; background: transparent; color: var(--muted); cursor: pointer;
    transition: background-color 0.15s ease, color 0.15s ease;
  }
  .toast-close:hover { background: var(--accent-soft); color: var(--ink); }
  .toast.error .toast-close { color: var(--hl); }
  .toast.error .toast-close:hover { background: color-mix(in srgb, var(--hl) 14%, transparent); }
  .toast-close svg { display: block; }
  .toast-close .ring-track { fill: none; stroke: var(--line); stroke-width: 1.8; }
  .toast-close .ring-progress { fill: none; stroke: var(--accent); stroke-width: 1.8; stroke-linecap: round; }
  .toast.error .toast-close .ring-track { stroke: color-mix(in srgb, var(--hl) 25%, transparent); }
  .toast.error .toast-close .ring-progress { stroke: var(--hl); }
  .toast-close .close-x { fill: none; stroke: currentColor; stroke-width: 1.7; stroke-linecap: round; }
  .log {
    width: min(460px, calc(100vw - 80px)); max-height: 45vh;
    overflow: auto; padding: 10px 14px; border-radius: 8px; background: var(--paper);
    border: 1px solid var(--line); box-shadow: 0 6px 24px rgba(0, 0, 0, 0.22);
  }
  .log-head { display: flex; gap: 10px; align-items: center; margin-bottom: 6px; }
  .grow { flex: 1; }
  .log-item { padding: 4px 0; border-top: 1px solid var(--line); font-size: 13px; white-space: pre-wrap; overflow-wrap: anywhere; }
  .log-item.error { color: var(--hl); }
  .log-item time { color: var(--muted); margin-right: 6px; }
  .body { flex: 1; display: flex; min-height: 0; }
  .rail {
    flex: none; width: 54px; display: flex; flex-direction: column; justify-content: space-between;
    background: color-mix(in srgb, var(--panel) 72%, var(--bg));
    border-right: 1px solid var(--line); padding: 6px 4px; gap: 6px; min-height: 0;
  }
  .rail-top, .rail-mid, .rail-foot {
    display: flex; flex-direction: column; align-items: center; gap: 8px;
  }
  .rail-top { overflow-y: auto; overflow-x: hidden; scrollbar-width: none; }
  .rail-mid { flex: none; margin: auto 0; gap: 4px; }
  .rail-foot { flex: none; padding-top: 8px; border-top: 1px solid var(--line); }
  .rail-top > .rail-btn + .rail-btn::before,
  .rail-foot > .rail-btn + .rail-btn::before {
    content: ""; position: absolute; top: -5px; left: 50%; transform: translateX(-50%);
    width: 8px; height: 2px; border-radius: 999px;
    background: color-mix(in srgb, var(--line) 75%, var(--muted));
    opacity: 0.25; pointer-events: none;
  }
  .rail-nav-btn {
    display: inline-flex; align-items: center; justify-content: center; width: 46px; height: 30px;
    border: none; border-radius: 7px; background: transparent; color: var(--accent); padding: 0;
    opacity: 0.55; transition: opacity 0.15s ease, background 0.15s ease, transform 90ms var(--ease-out, ease-out);
  }
  .rail-nav-btn:hover { opacity: 1; background: var(--accent-soft); }
  .rail-nav-btn:active:not(.off) { transform: scale(0.92); }
  .rail-nav-btn.off, .rail-nav-btn.off:hover { color: var(--muted); opacity: 0.22; cursor: default; background: transparent; }
  .rail-btn {
    position: relative; width: 46px; padding: 5px 2px 4px;
    display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 2px;
    border: none; border-radius: 7px; background: transparent; color: var(--muted);
    font-size: 10.5px; line-height: 1.15; white-space: nowrap;
    transition: background-color var(--dur-fast, 120ms) var(--ease-out, ease-out),
      color var(--dur-fast, 120ms) var(--ease-out, ease-out),
      transform 90ms var(--ease-out, ease-out);
  }
  .rail-btn:hover { background: var(--accent-soft); color: var(--accent); }
  .rail-btn:active:not(:disabled) { transform: scale(0.94); }
  .rail-btn.on { background: var(--accent-soft); color: var(--accent); font-weight: 600; }
  .rail-btn.ai-rail { color: var(--accent); }
  .rail-btn.ai-rail.on { background: var(--accent); color: var(--paper); }
  .rail-btn.mcp-on { color: var(--note); }
  .rail-btn.task-rail { color: var(--accent); }
  .ring { transform: rotate(-90deg); display: block; }
  .ring.spin { animation: rail-spin 1.1s linear infinite; }
  @keyframes rail-spin { from { transform: rotate(-90deg); } to { transform: rotate(270deg); } }
  .ring-bg { fill: none; stroke: var(--line); stroke-width: 2.2; }
  .ring-fg { fill: none; stroke: currentColor; stroke-width: 2.2; stroke-linecap: round; transition: stroke-dashoffset 0.2s ease; }
  .task-pop {
    width: min(460px, calc(100vw - 80px));
    padding: 10px 14px; border-radius: 8px; background: var(--paper);
    border: 1px solid var(--accent); box-shadow: 0 6px 24px rgba(0, 0, 0, 0.22);
  }
  .task-list { display: flex; flex-direction: column; gap: 8px; }
  .task-item { display: flex; flex-direction: column; gap: 4px; font-size: 12.5px; }
  .task-row { display: flex; align-items: baseline; justify-content: space-between; gap: 8px; }
  .task-title { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-weight: 500; }
  .task-meta { flex: none; font-size: 11.5px; }
  .task-item progress { width: 100%; height: 6px; accent-color: var(--accent); }
  .rail-btn .badge { top: 1px; right: 2px; }
  .rail-dot {
    position: absolute; top: 5px; right: 7px; width: 6px; height: 6px; border-radius: 50%;
    background: var(--muted); opacity: 0.45;
    transition: background-color var(--dur-mid, 170ms) var(--ease-out, ease-out),
      opacity var(--dur-mid, 170ms) var(--ease-out, ease-out);
  }
  .rail-dot.ok { background: var(--note); opacity: 1; }
  .rail-dot.warn { background: var(--accent); opacity: 0.85; }
  .rail-btn.ai-rail.on .rail-dot.warn { background: var(--paper); }
  .side {
    flex: none; display: flex; flex-direction: column; gap: 0; padding: 0;
    background: var(--panel); min-height: 0;
  }
  .side.collapsed { display: none; }
  .splitter {
    flex: none; width: 5px; cursor: col-resize; background: var(--panel);
    border-right: 1px solid var(--line); touch-action: none;
    transition: background-color var(--dur-fast, 120ms) var(--ease-out, ease-out);
  }
  .splitter:hover, .splitter.dragging, .splitter:focus-visible { background: var(--accent-soft); outline: none; }
  .import-mask {
    position: fixed; inset: 0; z-index: 960; background: rgba(0, 0, 0, 0.35);
    display: flex; align-items: center; justify-content: center;
    animation: sl-fade-in var(--dur-fast, 120ms) var(--ease-out, ease-out);
  }
  .import-busy { width: min(380px, calc(100vw - 32px)); }
  .import-policy-list { display: flex; flex-direction: column; gap: 8px; }
  .import-policy-opt {
    display: flex; align-items: flex-start; gap: 8px;
    padding: 8px 10px; border: 1px solid var(--line); border-radius: 6px;
    background: var(--bg); cursor: pointer; font-size: 13px; line-height: 1.45;
  }
  .import-policy-opt input { margin-top: 3px; flex: none; }
  .body:has(.splitter.dragging) { user-select: none; cursor: col-resize; }
  .side-head {
    display: flex; align-items: center; justify-content: space-between; gap: 6px;
    padding: 6px 8px 6px 12px; border-bottom: 1px solid var(--line); font-size: 13px;
  }
  .side-title { font-weight: 600; color: var(--ink); white-space: nowrap; }
  .side-head-actions { display: flex; align-items: center; gap: 4px; }
  .side-nav { display: inline-flex; align-items: center; gap: 2px; }
  .icon {
    display: inline-flex; align-items: center; justify-content: center; width: 26px; height: 24px;
    border: none; background: none; padding: 0; color: var(--accent); border-radius: 6px;
    transition: background-color var(--dur-fast, 120ms) var(--ease-out, ease-out),
      color var(--dur-fast, 120ms) var(--ease-out, ease-out),
      opacity var(--dur-fast, 120ms) var(--ease-out, ease-out),
      transform 90ms var(--ease-out, ease-out);
  }
  .icon:hover { background: var(--accent-soft); }
  .icon:active:not(.off):not(:disabled) { transform: scale(0.93); }
  .icon.off, .icon:disabled { color: var(--muted); opacity: 0.4; cursor: default; background: none; }
  .add-btn {
    display: inline-flex; align-items: center; gap: 3px; padding: 2px 8px;
    border: 1px solid var(--line); border-radius: 6px; background: var(--paper);
    color: var(--accent); font-size: 12px; line-height: 1.3; white-space: nowrap;
    transition: background-color var(--dur-fast, 120ms) var(--ease-out, ease-out),
      border-color var(--dur-fast, 120ms) var(--ease-out, ease-out),
      transform 90ms var(--ease-out, ease-out);
  }
  .add-btn:hover { border-color: var(--accent); background: var(--accent-soft); }
  .add-btn:active:not(:disabled) { transform: scale(0.97); }
  .tree { flex: 1; overflow: auto; font-size: 15px; padding: 6px 8px; }
  .content { flex: 1; min-width: 0; min-height: 0; position: relative; }
  .ai-splitter { border-right: none; border-left: 1px solid var(--line); }
  .ai-dock { flex: none; height: 100%; min-height: 0; display: flex; flex-direction: column; }
  .ai-dock > :global(*) { flex: 1; min-height: 0; }
</style>

import { invoke } from "@tauri-apps/api/core";
import { check } from "@tauri-apps/plugin-updater";
import * as workspace from "./workspace.svelte.js";
import { kv } from "./kv.svelte.js";

const DISMISSED_VERSION_KEY = "updater.dismissedVersion";
const PERIODIC_CHECK_MS = 6 * 60 * 60 * 1000;

export const updateState = $state({ phase: "idle", visible: false, version: "", notes: "", error: "", downloaded: 0, total: 0 });
let update = null;
let checking = false;

export function compareVersions(a, b) {
  const parse = (v) => {
    const s = String(v || "").trim().replace(/^v/i, "");
    const [main, ...pre] = s.split("-");
    return {
      nums: main.split(".").map((n) => parseInt(n, 10) || 0),
      pre: pre.join("-"),
    };
  };
  const pa = parse(a);
  const pb = parse(b);
  const len = Math.max(pa.nums.length, pb.nums.length);
  for (let i = 0; i < len; i++) {
    const diff = (pa.nums[i] || 0) - (pb.nums[i] || 0);
    if (diff !== 0) return diff;
  }
  if (pa.pre === pb.pre) return 0;
  if (!pa.pre) return 1;
  if (!pb.pre) return -1;
  return pa.pre < pb.pre ? -1 : 1;
}

export function hasPendingUpdate() {
  return ["available", "downloading", "ready", "download-error", "install-error"].includes(updateState.phase);
}

export function openUpdateDialog() {
  updateState.visible = true;
}

export function dismissUpdate() {
  if (hasPendingUpdate() && updateState.version) {
    const prev = kv.get(DISMISSED_VERSION_KEY, "");
    if (!prev || compareVersions(updateState.version, prev) > 0) {
      kv.set(DISMISSED_VERSION_KEY, updateState.version);
    }
  }
  updateState.visible = false;
}

export function startPeriodicUpdateChecks(intervalMs = PERIODIC_CHECK_MS) {
  checkUpdates(false);
  const timer = setInterval(() => checkUpdates(false), intervalMs);
  return () => clearInterval(timer);
}

export async function checkUpdates(manual = false) {
  if (checking || ["checking", "downloading", "ready", "installing"].includes(updateState.phase)) {
    if (manual) updateState.visible = true;
    return;
  }
  checking = true;
  const keepPending = !manual && update && updateState.phase === "available";
  try {
    if (!keepPending) {
      if (update) { await update.close().catch(() => {}); update = null; }
      updateState.phase = "checking";
      updateState.error = "";
    }
    if (manual) updateState.visible = true;
    const next = await check({ timeout: 15000 });
    // User may have started downloading/installing a pending update while a background check was in flight.
    if (["downloading", "ready", "installing", "installed"].includes(updateState.phase)) {
      if (next && next !== update) { await next.close().catch(() => {}); }
      return;
    }
    if (next) {
      if (update && update !== next) { await update.close().catch(() => {}); }
      update = next;
      updateState.version = next.version;
      updateState.notes = next.body || "";
      updateState.phase = "available";
      updateState.error = "";
      const dismissed = kv.get(DISMISSED_VERSION_KEY, "");
      if (manual || !dismissed || compareVersions(next.version, dismissed) > 0) {
        updateState.visible = true;
      }
    } else {
      if (update) { await update.close().catch(() => {}); update = null; }
      updateState.version = "";
      updateState.notes = "";
      updateState.phase = "current";
    }
  } catch (e) {
    if (!keepPending && !["downloading", "ready", "installing", "installed"].includes(updateState.phase)) {
      updateState.phase = "error";
      updateState.error = String(e);
    }
  } finally {
    checking = false;
  }
}

export async function downloadUpdate(autoInstall = false) {
  if (!update || !["available", "download-error"].includes(updateState.phase)) return;
  updateState.phase = "downloading";
  updateState.error = "";
  updateState.downloaded = 0;
  updateState.total = 0;
  try {
    await update.download((event) => {
      if (event.event === "Started") updateState.total = event.data.contentLength || 0;
      if (event.event === "Progress") updateState.downloaded += event.data.chunkLength;
    });
    updateState.phase = "ready";
    if (autoInstall) await installUpdate();
  } catch (e) {
    updateState.error = String(e);
    updateState.phase = "download-error";
  }
}

export async function installUpdate() {
  if (!update || !["ready", "install-error"].includes(updateState.phase)) return;
  updateState.phase = "installing";
  updateState.error = "";
  try {
    await workspace.flushDrafts();
    await workspace.flush();
  } catch (e) {
    updateState.error = `安装前保存草稿失败，已取消重启：${e?.message || String(e)}`;
    updateState.phase = "install-error";
    return;
  }
  try { await update.install(); }
  catch (e) { updateState.error = String(e); updateState.phase = "install-error"; return; }
  updateState.phase = "installed";
  // Windows: the installer takes over and this process exits inside install().
  // macOS / Linux: install() only swaps the bundle under the running app, so
  // the new build starts only after this restart (a no-op on Windows).
  try { await invoke("relaunch_after_update"); }
  catch (e) {
    updateState.error = `更新已安装，请手动重新打开程序。（${e}）`;
  }
}

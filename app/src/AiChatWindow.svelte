<script>
  // A standalone AI chat window popped out from the workspace.
  import { onMount } from "svelte";
  import { emit } from "@tauri-apps/api/event";
  import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
  import AiPanel from "./lib/AiPanel.svelte";

  let { info } = $props();
  const win = getCurrentWebviewWindow();
  const start = (() => info || {})();

  let panelRef = $state(null);
  let currentSessionId = $state(start.sessionId || null);
  let currentTitle = $state(start.title || "AI 助手");
  let closeError = $state("");
  let closing = false;

  onMount(() => {
    const offClose = win.onCloseRequested(async (event) => {
      // Always prevent default first so repeated close clicks while a save is
      // already in flight cannot bypass flushBeforeClose and destroy the window.
      event.preventDefault();
      if (closing) return;
      closing = true;
      try {
        await panelRef?.flushBeforeClose?.();
        closeError = "";
        await win.destroy();
      } catch (e) {
        closeError = `保存当前对话失败，已取消关闭：${e?.message || e}`;
        closing = false;
      }
    });
    const handledCheckIds = new Set();
    const offCheck = win.listen("aichat-check-draft", async ({ payload }) => {
      const checkId = payload?.id;
      await emit("aichat-check-ack", { id: checkId, label: win.label }).catch(() => {});
      if (checkId != null) {
        if (handledCheckIds.has(checkId)) return;
        handledCheckIds.add(checkId);
      }
      let errMsg = null;
      try {
        await panelRef?.flushBeforeClose?.();
        closeError = "";
      } catch (e) {
        errMsg = `独立 AI 窗口「${currentTitle}」保存失败：${e?.message || e}`;
        closeError = errMsg;
      }
      await emit("aichat-draft-checked", {
        id: checkId,
        label: win.label,
        error: errMsg,
      }).catch(() => {});
    });
    return () => {
      offClose.then((f) => f());
      offCheck.then((f) => f());
    };
  });

  async function dock() {
    if (closing) return;
    closing = true;
    try {
      const saved = await panelRef?.flushBeforeClose?.();
      if (saved?.sessionId) currentSessionId = saved.sessionId;
      closeError = "";
    } catch (e) {
      closeError = `保存当前对话失败，已取消停靠：${e?.message || e}`;
      closing = false;
      return;
    }
    await emit("aichat-dock", {
      sessionId: currentSessionId,
      title: currentTitle,
    });
    await win.destroy();
  }
</script>

<div class="win">
  <div class="bar">
    <span class="title">{currentTitle}</span>
    <button onclick={dock} title="把这个 AI 会话放回主窗口的标签页">停靠回主窗口</button>
  </div>
  {#if closeError}
    <div class="close-err">{closeError}</div>
  {/if}
  <div class="body">
    <AiPanel
      bind:this={panelRef}
      scopeKind="chat"
      initialSessionId={start.sessionId || null}
      onOpenDoc={(req) => emit("popout-open", req)}
      onSessionChange={({ sessionId, title }) => {
        currentSessionId = sessionId;
        if (title) {
          currentTitle = `AI：${title.slice(0, 16)}`;
          win.setTitle(`${currentTitle} — Smart Library`).catch(() => {});
        }
      }} />
  </div>
</div>

<style>
  .win { display: flex; flex-direction: column; height: 100%; }
  .bar {
    display: flex; justify-content: space-between; align-items: center; gap: 12px;
    padding: 6px 12px; background: var(--panel); border-bottom: 1px solid var(--line); font-size: 14px;
  }
  .title { font-weight: 600; color: var(--accent); }
  .close-err {
    padding: 6px 12px; font-size: 12px; color: var(--danger, #b42318);
    background: color-mix(in srgb, var(--danger, #b42318) 10%, var(--paper));
    border-bottom: 1px solid var(--line);
  }
  .body { flex: 1; min-height: 0; display: flex; flex-direction: column; }
  .body > :global(*) { flex: 1; min-height: 0; }
</style>

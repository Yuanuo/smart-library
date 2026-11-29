<script>
  import { onMount } from "svelte";
  import * as api from "./api.js";
  import DialogHeader from "./DialogHeader.svelte";
  import { isAiReady, toBackendAiConfig } from "./settings.svelte.js";

  let { library, onpulled = null, onnotice = null, onclose } = $props();

  let status = $state(null);
  let loading = $state(true);
  let busy = $state(""); // "", "pull", "commit", "push", "ai"
  let message = $state("");
  let statusError = $state("");
  let actionError = $state("");
  let info = $state("");

  const aiAvailable = $derived(isAiReady());
  const changes = $derived(status?.changes ?? []);
  const ahead = $derived(status?.ahead ?? 0);
  const behind = $derived(status?.behind ?? 0);
  const fetchError = $derived(status?.fetch_error ?? "");
  const hasConflicts = $derived(!!status?.has_conflicts);
  const trashCount = $derived(changes.filter((c) => isTrashPath(c.path)).length);
  const canCommit = $derived(!loading && !busy && !hasConflicts && changes.length > 0 && !!message.trim());
  const canPushOnly = $derived(!loading && !busy && !hasConflicts && changes.length === 0 && ahead > 0 && !!status?.upstream);

  function isTrashPath(p) {
    const norm = String(p || "").replace(/\\/g, "/").replace(/^"+|"+$/g, "");
    return norm === ".smart-library/trash.json" || norm.startsWith(".smart-library/trash/");
  }

  function codeLabel(code) {
    if (code === "UU") return { text: "冲突", cls: "conflict" };
    if (code === "??" || code.includes("A")) return { text: "新增", cls: "add" };
    if (code.includes("D")) return { text: "删除", cls: "del" };
    if (code.includes("R")) return { text: "重命名", cls: "mod" };
    return { text: "修改", cls: "mod" };
  }

  async function refresh(fetchRemote = false, { keepActionFeedback = false } = {}) {
    loading = true;
    statusError = "";
    if (!keepActionFeedback) {
      actionError = "";
      info = "";
    }
    try {
      status = await api.gitLocalStatus(library.id, fetchRemote);
    } catch (e) {
      statusError = String(e);
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    refresh(true);
  });

  async function pull() {
    if (busy) return;
    busy = "pull";
    actionError = "";
    info = "";
    try {
      const res = await api.gitLocalPull(library.id);
      info = res.message;
      if (res.updated || res.id_changed || res.title_changed) onpulled?.(library, res);
      if (res.id_changed) {
        onclose();
        return;
      }
      await refresh(false, { keepActionFeedback: true });
    } catch (e) {
      actionError = String(e);
      await refresh(false, { keepActionFeedback: true });
    } finally {
      busy = "";
    }
  }

  async function commitOrPush(push) {
    if (busy) return;
    busy = push ? "push" : "commit";
    actionError = "";
    info = "";
    try {
      const res = await api.gitLocalCommitPush(library.id, message, push);
      if (res.committed) message = "";
      info = res.message;
      onnotice?.(`${library.title}：${res.message}`);
      await refresh(false, { keepActionFeedback: true });
    } catch (e) {
      actionError = String(e);
      await refresh(false, { keepActionFeedback: true });
    } finally {
      busy = "";
    }
  }

  async function openFolder() {
    try {
      await api.openInFileManager(library.id, null);
    } catch (e) {
      actionError = String(e);
    }
  }

  async function generateMessage() {
    if (busy || !changes.length || !aiAvailable) return;
    busy = "ai";
    actionError = "";
    try {
      const summary = changes
        .slice(0, 60)
        .map((c) => `${codeLabel(c.code).text}: ${c.path}`)
        .join("\n");
      const more = changes.length > 60 ? `\n…等共 ${changes.length} 项变更` : "";
      const prompt = `请根据以下知识库文件变更，生成一条简洁准确的中文 Git 提交说明（不超过 40 字，不要加引号、前缀或多余解释）：\n\n${summary}${more}`;
      let out = "";
      for await (const chunk of api.aiStreamGenerator(
        toBackendAiConfig(),
        "你是精炼的中文 Git 提交说明助手，只输出一行提交说明本身。",
        [{ role: "user", content: prompt }],
      )) {
        out += chunk;
      }
      const cleaned = out.trim().replace(/^["'`]+|["'`]+$/g, "").split(/\r?\n/)[0]?.trim() ?? "";
      if (cleaned) message = cleaned;
    } catch (e) {
      actionError = `AI 生成提交说明失败：${e}`;
    } finally {
      busy = "";
    }
  }
</script>

<div class="backdrop" role="presentation" onmousedown={(e) => e.target === e.currentTarget && !busy && onclose()}>
  <div
    class="dialog dialog-shell"
    role="dialog"
    aria-modal="true"
    aria-label={`Git 同步：${library.title}`}
    tabindex="-1"
    onkeydown={(e) => e.key === "Escape" && !busy && onclose()}
  >
    <DialogHeader title={`Git 同步：${library.title}`} path={library.source} />
    <div class="dialog-content">
      <div class="meta-bar">
        <div class="meta-tags">
          {#if status}
            <span class="pill">分支：{status.branch}</span>
            {#if ahead > 0}<span class="pill accent">待推送 {ahead}</span>{/if}
            {#if behind > 0}<span class="pill warn">远程有更新 {behind}</span>{/if}
            {#if !status.upstream}<span class="pill muted-pill">未关联远程分支</span>{/if}
          {:else if loading}
            <span class="muted">正在读取 Git 状态…</span>
          {/if}
        </div>
        <div class="meta-ops">
          <button type="button" class="link" onclick={openFolder} disabled={!!busy}>打开文件夹</button>
          <button type="button" class="link" onclick={() => refresh(true)} disabled={loading || !!busy}>刷新</button>
        </div>
      </div>

      {#if fetchError}
        <p class="warn-box" role="status">检查远程更新失败（以下领先/落后数可能不是最新）：{fetchError}</p>
      {/if}

      {#if hasConflicts}
        <p class="error">检测到未解决的合并冲突，请点击上方「打开文件夹」使用 Git 工具处理冲突后再提交。</p>
      {/if}

      {#if status}
        <div class="section-head">
          <span>本地变更（{changes.length}）</span>
          {#if changes.length > 0}
            <span class="scope-hint">提交将纳入以下整个仓库的全部变更</span>
          {/if}
        </div>
        {#if trashCount > 0}
          <p class="warn-box">
            变更中包含 {trashCount} 项回收站文件（<code>.smart-library/trash</code>），提交将一并纳入仓库；如不想提交回收站，可在 <code>.gitignore</code> 中忽略 <code>.smart-library/trash*</code>。
          </p>
        {/if}
        {#if changes.length}
          <ul class="change-list">
            {#each changes as item}
              {@const badge = codeLabel(item.code)}
              {@const trash = isTrashPath(item.path)}
              <li class:is-trash={trash}>
                <span class="code {badge.cls}">{badge.text}</span>
                {#if trash}<span class="trash-tag">回收站</span>{/if}
                <span class="path" title={item.path}>{item.path}</span>
              </li>
            {/each}
          </ul>
          <div class="msg-box">
            <div class="msg-head">
              <label for="local-git-msg">提交说明</label>
              {#if aiAvailable}
                <button type="button" class="link" onclick={generateMessage} disabled={!!busy}>
                  {busy === "ai" ? "生成中…" : "AI 生成提交说明"}
                </button>
              {/if}
            </div>
            <textarea
              id="local-git-msg"
              rows="2"
              bind:value={message}
              placeholder="简要说明本次修改（例如：更新元信息与新增笔记）"
              disabled={!!busy}
            ></textarea>
          </div>
        {:else}
          <p class="muted empty-tip">工作区干净，没有未提交的修改。</p>
        {/if}
      {/if}

      {#if info}<p class="info">{info}</p>{/if}
      {#if actionError}<p class="error" role="alert">{actionError}</p>{/if}
      {#if statusError}<p class="error" role="alert">{statusError}</p>{/if}
    </div>

    <div class="actions">
      <button type="button" onclick={onclose} disabled={!!busy}>关闭</button>
      {#if status?.upstream}
        <button type="button" onclick={pull} disabled={loading || !!busy || changes.length > 0} title={changes.length > 0 ? "请先提交本地修改再拉取" : "拉取远程最新提交"}>
          {busy === "pull" ? "拉取中…" : "拉取更新"}
        </button>
      {/if}
      {#if changes.length > 0}
        <button type="button" onclick={() => commitOrPush(false)} disabled={!canCommit}>
          {busy === "commit" ? "提交中…" : `仅提交全部 ${changes.length} 项`}
        </button>
      {/if}
      {#if changes.length > 0 && status?.upstream}
        <button type="button" class="primary" onclick={() => commitOrPush(true)} disabled={!canCommit}>
          {busy === "push" ? "推送中…" : `提交并推送全部 ${changes.length} 项`}
        </button>
      {:else if canPushOnly}
        <button type="button" class="primary" onclick={() => commitOrPush(true)} disabled={!!busy}>
          {busy === "push" ? "推送中…" : `推送到远程（${ahead}）`}
        </button>
      {/if}
    </div>
  </div>
</div>

<style>
  .backdrop { position: fixed; inset: 0; z-index: 950; background: #0005; display: grid; place-items: center; }
  .dialog { width: min(600px, calc(100vw - 32px)); max-height: calc(100vh - 48px); }
  .meta-bar { display: flex; align-items: center; justify-content: space-between; gap: 10px; margin-bottom: 12px; flex-wrap: wrap; }
  .meta-tags { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
  .meta-ops { display: flex; align-items: center; gap: 10px; }
  .pill { font-size: 12px; padding: 2px 8px; border-radius: 999px; background: var(--panel); border: 1px solid var(--line); }
  .pill.accent { color: var(--accent); border-color: color-mix(in srgb, var(--accent) 45%, transparent); background: var(--accent-soft); }
  .pill.warn { color: var(--hl); border-color: color-mix(in srgb, var(--hl) 45%, transparent); }
  .pill.muted-pill { color: var(--muted); }
  .section-head { display: flex; align-items: baseline; justify-content: space-between; gap: 8px; font-size: 13px; font-weight: 600; margin-bottom: 6px; }
  .scope-hint { font-size: 12px; font-weight: 400; color: var(--muted); }
  .warn-box {
    margin: 0 0 10px; padding: 7px 10px; border-radius: 6px; font-size: 12px; line-height: 1.5;
    color: var(--hl); border: 1px solid color-mix(in srgb, var(--hl) 35%, transparent);
    background: color-mix(in srgb, var(--hl) 8%, transparent); white-space: pre-wrap;
  }
  .change-list {
    margin: 0 0 12px; padding: 4px 0; list-style: none;
    max-height: 200px; overflow: auto;
    border: 1px solid var(--line); border-radius: 6px; background: var(--paper);
  }
  .change-list li { display: flex; align-items: center; gap: 8px; padding: 4px 10px; font-size: 13px; }
  .change-list li + li { border-top: 1px dashed var(--line); }
  .change-list li.is-trash { background: color-mix(in srgb, var(--hl) 5%, transparent); }
  .code { flex: none; font-size: 11px; padding: 1px 6px; border-radius: 4px; font-weight: 600; }
  .code.add { color: var(--note); background: color-mix(in srgb, var(--note) 14%, transparent); }
  .code.mod { color: var(--accent); background: var(--accent-soft); }
  .code.del, .code.conflict { color: var(--hl); background: color-mix(in srgb, var(--hl) 14%, transparent); }
  .trash-tag {
    flex: none; font-size: 11px; padding: 1px 5px; border-radius: 4px;
    color: var(--hl); border: 1px solid color-mix(in srgb, var(--hl) 40%, transparent);
  }
  .path { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; font-size: 12px; }
  .msg-box { display: grid; gap: 6px; margin-bottom: 10px; }
  .msg-head { display: flex; align-items: center; justify-content: space-between; font-size: 13px; }
  textarea { width: 100%; resize: vertical; font: inherit; padding: 8px 10px; border: 1px solid var(--line); border-radius: 6px; background: var(--paper); color: var(--ink); box-sizing: border-box; }
  .empty-tip { margin: 8px 0 12px; }
  .info { color: var(--note); margin: 8px 0 0; font-size: 13px; }
  .error { color: var(--hl); margin: 8px 0 0; font-size: 13px; white-space: pre-wrap; }
</style>

<script>
  import { open } from "@tauri-apps/plugin-dialog";
  import { untrack } from "svelte";
  import DialogHeader from "./DialogHeader.svelte";
  import { autofocus } from "./autofocus.js";

  let { library, siblings = [], onapply, onclose } = $props();
  let path = $state(untrack(() => library.source || ""));
  let relinkSiblings = $state(true);
  let busy = $state(false);
  let error = $state("");
  const isPackage = $derived(library.kind === "cbeta" || library.kind === "html" || library.kind === "zim");
  const title = $derived(`${isPackage ? "重新定位 / 升级数据包" : "重新定位资料源"}：${library.title}`);

  async function pick(directory) {
    try {
      const filters = directory ? undefined : [{ name: library.kind === "zim" ? "ZIM" : "CBETA 数据包", extensions: library.kind === "zim" ? ["zim"] : ["zip"] }];
      const result = await open({ directory, filters });
      if (typeof result === "string") path = result;
    } catch (e) {
      error = String(e);
    }
  }

  async function apply(event) {
    event.preventDefault();
    if (!path.trim() || busy) return;
    busy = true;
    error = "";
    try {
      await onapply(library, path, siblings.length > 0 && relinkSiblings);
      onclose();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }
</script>

<div class="backdrop" role="presentation" onmousedown={(event) => event.target === event.currentTarget && !busy && onclose()}>
  <div class="dialog dialog-shell" role="dialog" aria-modal="true" aria-label={title} tabindex="-1" onkeydown={(event) => event.key === "Escape" && !busy && onclose()}>
    <DialogHeader {title} path={library.source} />
    <form id="relink-form" class="dialog-content" onsubmit={apply}>
      <p>
        {#if library.remote}
          选择同一个 Git 仓库在本机的新位置。
        {:else if isPackage}
          选择新路径或新版数据包（若已在原路径直接覆盖新包，也可保持路径不变并点确认重载）。
        {:else}
          选择同一份资料的新位置。
        {/if}
        知识库 ID 以及书签、标签、阅读记录、AI 对话均会保留，全文索引将重新建立。
      </p>
      <label>路径
        <div class="path-row">
          <input type="text" use:autofocus={{ select: true }} bind:value={path} required disabled={busy} />
          {#if library.kind !== "zim"}<button type="button" onclick={() => pick(true)} disabled={busy}>选择文件夹…</button>{/if}
          {#if library.kind !== "folder"}<button type="button" onclick={() => pick(false)} disabled={busy}>选择数据包…</button>{/if}
        </div>
      </label>
      {#if siblings.length > 0}
        <label class="sibling-opt">
          <input type="checkbox" bind:checked={relinkSiblings} disabled={busy} />
          <span>同时更新同一数据包下的其他知识库（{siblings.map((s) => s.title).join("、")}）</span>
        </label>
      {/if}
      {#if error}<p class="error" role="alert">{error}</p>{/if}
    </form>
    <div class="actions">
      <button type="button" onclick={onclose} disabled={busy}>取消</button>
      <button type="submit" form="relink-form" class="primary" disabled={busy || !path.trim()}>
        {busy ? "正在验证资料源…" : isPackage ? "应用并重载" : "使用新位置"}
      </button>
    </div>
  </div>
</div>

<style>
  .backdrop { position: fixed; inset: 0; z-index: 950; background: #0005; display: grid; place-items: center; }
  .dialog { width: min(590px, calc(100vw - 24px)); }
  p { margin: 0 0 10px; }
  label { display: grid; gap: 6px; }
  .path-row { display: flex; align-items: center; gap: 8px; }
  .path-row input { flex: 1; min-width: 0; }
  .path-row button { flex: none; white-space: nowrap; }
  .sibling-opt { display: flex; align-items: center; gap: 8px; margin-top: 12px; font-size: 13px; cursor: pointer; }
  .sibling-opt input { flex: none; margin: 0; }
  .error { margin-top: 10px; color: var(--hl); }
</style>

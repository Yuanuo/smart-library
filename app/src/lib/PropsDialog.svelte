<script module>
  // Remember property values the user recently entered and applied per library/dimension,
  // so newly introduced filter values (e.g. "大学") appear immediately in autocomplete
  // before the deferred full-text index rebuild runs.
  const recentAppliedProps = new Map(); // lib id -> Map<dim, string[]>

  function recordAppliedProps(lib, dims) {
    if (!lib || !dims) return;
    let byDim = recentAppliedProps.get(lib);
    if (!byDim) {
      byDim = new Map();
      recentAppliedProps.set(lib, byDim);
    }
    for (const [dim, values] of Object.entries(dims)) {
      if (!Array.isArray(values) || !values.length) continue;
      const prev = byDim.get(dim) ?? [];
      const next = [];
      const seen = new Set();
      for (const raw of [...values, ...prev]) {
        const v = String(raw || "").trim();
        if (v && !seen.has(v)) {
          seen.add(v);
          next.push(v);
        }
      }
      byDim.set(dim, next);
    }
  }
</script>

<script>
  // Properties of a node or library: basic metadata (ID, Tags, aliases),
  // search/indexing settings (body indexing, search filter dimensions,
  // library index rebuild & folder rules), and source management (relink).
  // Supports both TabPane and single-page List layouts.
  import { onMount, tick } from "svelte";
  import * as api from "./api.js";
  import { kv } from "./kv.svelte.js";
  import ChipInput from "./ChipInput.svelte";
  import DialogHeader from "./DialogHeader.svelte";

  let {
    lib,
    libTitle = "",
    library = null,
    isRoot = false,
    bookId = null,
    path = "",
    title = "",
    nodePath = "",
    building = false,
    gitUpdating = false,
    onindex = null,
    onrules = null,
    onrelink = null,
    onsaved,
    onclose,
  } = $props();

  const FILTER_DIMS = [
    ["bulei", "部类", "用 / 分层，如 文学/现代诗"],
    ["period", "时域", "朝代或时期，如 现代、唐"],
    ["person", "人物", "作者、译者，可多个"],
    ["canon", "文集", "如 丛书或文集名称"],
    ["kind", "典类", "用 / 分层，如 论文/综述"],
  ];
  const TAGS_DIM = ["tags", "标签", "文档分类标签（用于全文搜索筛选，可多个）"];
  const ALL_DIMS = [...FILTER_DIMS, TAGS_DIM];

  // common values to pick with a click (names only: what is chosen is what the index gets)
  const PRESETS = {
    period: "新罗 东汉 曹魏 吴 西晋 东晋 符秦 前秦 姚秦 后秦 元魏 后魏 北凉 刘宋 南北朝 萧齐 梁 东魏 胡 陈 隋 唐 高丽 后晋 宋 金 元 明 清 民国 现代 日本 古印度 其他".split(" "),
    kind: ["经", "律", "论", "论/经释", "论/律释", "论/论释", "仪轨、念诵法", "传记", "史", "记录、纪事", "山志、寺志", "语录", "序", "目录", "文献", "音译", "其他"],
  };

  const viewMode = $derived(kv.get("props.viewMode", "tab") === "list" ? "list" : "tab");
  let activeTab = $state("basic");

  function setViewMode(mode) {
    kv.set("props.viewMode", mode === "list" ? "list" : "tab");
  }

  const showOther = $derived(isRoot && !!library && library.kind !== "notes");
  const tabs = $derived([
    { id: "basic", label: "基本" },
    { id: "search", label: "搜索" },
    ...(showOther ? [{ id: "other", label: "其他" }] : []),
  ]);
  // a folder library node's own ID (from `.meta.json`); other libraries have none
  let nodeId = $state(null);
  const nodeIdText = $derived(isRoot ? (library?.id || lib) : (nodeId || bookId || path || ""));
  const nodePathText = $derived(nodeId && !isRoot ? (bookId || path || "") : "");
  const indexStatusText = $derived.by(() => {
    if (!library) return "";
    if (building) return "正在建立全文索引…";
    if (library.error) return "资料源不可用";
    if (!library.index_ready) return library.index_outdated ? "索引需重建" : "未建立全文索引";
    if (library.index_data_version && library.data_version && library.index_data_version !== library.data_version) return "索引已过期";
    return "索引已就绪";
  });

  let rows = $state(Object.fromEntries(ALL_DIMS.map(([d]) => [d, { values: [], own: false }])));
  let derived = $state({});
  let suggestions = $state({});
  let aliases = $state([]);
  let aliases0 = "";
  let indexContent = $state("inherit");
  let isChapter = $state("inherit");
  let loading = $state(true);
  let busy = $state(false);
  let error = $state("");
  let contentEl = $state();

  const norm = (list) => [...new Set(list.map((v) => v.trim()).filter(Boolean))].sort().join("\u0001");

  onMount(async () => {
    try {
      const r = await api.propsGet(lib, bookId, path);
      nodeId = r.node_id ?? null;
      derived = r.derived;
      indexContent = r.own.index_content?.[0] ?? "inherit";
      isChapter = r.own.is_chapter?.[0] ?? "inherit";
      for (const [d] of ALL_DIMS) {
        const own = r.own[d];
        rows[d] = own ? { values: [...own], own: true } : { values: [...(r.derived[d] ?? [])], own: false };
      }
      aliases = [...(r.aliases ?? [])];
      aliases0 = (r.aliases ?? []).join("\u0001"); // the order is kept
    } catch (e) {
      error = String(e);
    } finally {
      loading = false;
      tick().then(() => contentEl?.querySelector('input:not([type="hidden"]):not([disabled]):not([readonly])')?.focus());
    }
  });

  // Optional values are read only when one of the search fields is actually
  // used: opening the dialog to edit an alias must not scan the index or every
  // `.meta.json`. The index facets give the data's own values (部类、时域、
  // 人物…); props.db and `.meta.json` add values the user has just set.
  const suggestionCache = new Map(); // lib id -> { dim: values }
  let suggestionsLoaded = false;
  let suggestionsLoading = $state(false);
  async function loadSuggestions() {
    if (suggestionsLoaded || suggestionsLoading) return;
    const cached = suggestionCache.get(lib);
    if (cached) {
      suggestions = cached;
      suggestionsLoaded = true;
      return;
    }
    suggestionsLoading = true;
    try {
      const [found, own] = await Promise.allSettled([
        api.search({ query: "", phrase: false, lib, limit: 1, skipDirtySync: true }),
        api.propsValues(lib),
      ]);
      const merged = {};
      const add = (dim, list) => {
        if (!dim || !list?.length) return;
        const set = merged[dim] ?? (merged[dim] = new Set());
        for (const v of list) if (v) set.add(v);
      };
      const recent = recentAppliedProps.get(lib);
      if (recent) {
        for (const [dim, list] of recent.entries()) add(dim, list);
      }
      if (found.status === "fulfilled") {
        for (const f of found.value.facets) add(f.root.slice(1), f.values.map((v) => v.name));
      }
      if (own.status === "fulfilled") {
        for (const [dim, list] of Object.entries(own.value)) add(dim, list);
      }
      const out = Object.fromEntries(Object.entries(merged).map(([dim, set]) => [dim, [...set]]));
      suggestionCache.set(lib, out);
      suggestions = out;
      suggestionsLoaded = true;
    } catch {}
    suggestionsLoading = false;
  }

  function touched(d) {
    rows[d].own = true;
  }
  function restore(d) {
    rows[d] = { values: [...(derived[d] ?? [])], own: false };
  }

  async function save() {
    if (busy) return;
    busy = true;
    error = "";
    try {
      const dims = {};
      for (const [d] of ALL_DIMS) {
        const r = rows[d];
        // only what differs from the data is kept as the user's own
        if (r.own && norm(r.values) !== norm(derived[d] ?? [])) dims[d] = r.values;
      }
      if (indexContent !== "inherit") dims.index_content = [indexContent];
      if (isChapter !== "inherit") dims.is_chapter = [isChapter];
      const res = await api.propsSet(lib, bookId, path, dims, aliases.join("\u0001") !== aliases0 ? aliases : null);
      recordAppliedProps(lib, dims);
      suggestionCache.delete(lib);
      onsaved?.(res);
      onclose();
    } catch (e) {
      error = String(e);
      busy = false;
    }
  }
</script>

<div class="backdrop" role="presentation" onmousedown={(e) => e.target === e.currentTarget && onclose()}>
  <div class="dialog dialog-shell" role="dialog" aria-modal="true" aria-label="属性" tabindex="-1"
    onkeydown={(e) => e.key === "Escape" && onclose()}>
    <form style="display:contents" onsubmit={(e) => (e.preventDefault(), save())}>
    <DialogHeader title={`属性：${title}`} path={nodePath || libTitle} />

    <div class="props-bar">
      {#if viewMode === "tab"}
        <div class="tabs" role="tablist" aria-label="属性分组">
          {#each tabs as t (t.id)}
            <button
              type="button"
              role="tab"
              class="tab-btn"
              class:on={activeTab === t.id}
              aria-selected={activeTab === t.id}
              onclick={() => {
                activeTab = t.id;
                if (t.id === "search") loadSuggestions();
              }}
            >{t.label}</button>
          {/each}
        </div>
      {:else}
        <span class="muted bar-label">全部属性</span>
      {/if}
      <div class="mode-switch" role="group" aria-label="视图模式">
        <button type="button" class:on={viewMode === "tab"} onclick={() => setViewMode("tab")} title="分页视图">Tab</button>
        <button type="button" class:on={viewMode === "list"} onclick={() => setViewMode("list")} title="单页列表视图">列表</button>
      </div>
    </div>

    <div class="dialog-content" bind:this={contentEl}>
    {#if loading}
      <p class="muted">载入中…</p>
    {:else}
      {#if viewMode === "list" || activeTab === "basic"}
        <fieldset>
          <legend>基本信息</legend>
          {#if nodeIdText}
            <div class="row">
              <span class="lab">ID</span>
              <div class="field">
                <input
                  type="text"
                  class="ro-input"
                  readonly
                  value={nodeIdText}
                  title={nodeIdText}
                  onclick={(e) => e.currentTarget.select()}
                />
              </div>
            </div>
          {/if}
          {#if nodePathText}
            <div class="row">
              <span class="lab">路径</span>
              <div class="field">
                <input
                  type="text"
                  class="ro-input"
                  readonly
                  value={nodePathText}
                  title={nodePathText}
                  onclick={(e) => e.currentTarget.select()}
                />
              </div>
            </div>
          {/if}
          <div class="row">
            <span class="lab">别名</span>
            <div class="field">
              <ChipInput bind:values={aliases} placeholder="这个节点的其他名字，可多个，如 简称、旧称" />
              <p class="muted hint">标题快搜和全文搜索里输入别名都能找到这个节点（在全文搜索中也会作用于子节点）。</p>
            </div>
          </div>
          <div class="row" onfocusin={loadSuggestions}>
            <span class="lab">{TAGS_DIM[1]}</span>
            <div class="field">
              <ChipInput
                bind:values={rows.tags.values}
                suggestions={suggestions.tags ?? []}
                placeholder={TAGS_DIM[2]}
                onchange={() => touched("tags")}
              />
              {#if suggestionsLoading}<p class="muted hint">正在读取可选值…</p>{/if}
              {#if rows.tags.own || rows.tags.values.length}
                <div class="state muted">
                  {#if rows.tags.own}
                    已修改{#if (derived.tags ?? []).length}（默认：{derived.tags.join("、")}）{:else}（默认：无）{/if}
                    <button type="button" class="link" onclick={() => restore("tags")}>恢复默认</button>
                  {:else}
                    来自上级或数据
                  {/if}
                </div>
              {/if}
            </div>
          </div>
          <div class="row">
            <span class="lab">章节</span>
            <div class="field">
              <select bind:value={isChapter}>
                <option value="inherit">{#if derived.is_chapter?.[0] === "on"}继承上级（当前：标签页附带父节点名）{:else if derived.is_chapter?.[0] === "off"}继承上级（当前：仅显示自身名）{:else}继承上级（默认：仅显示自身名）{/if}</option>
                <option value="on">标签页附带父节点名（如：序 所属书名）</option>
                <option value="off">仅显示自身名</option>
              </select>
              <p class="muted hint">开启后，工作区标签页会以浅色副标题显示父节点名称；设在文件夹上时，其下子节点自动继承。</p>
            </div>
          </div>
        </fieldset>
      {/if}

      {#if viewMode === "list" || activeTab === "search"}
        <fieldset>
          <legend>正文索引</legend>
          <label>正文是否加入全文索引
            <select bind:value={indexContent}>
              <option value="inherit">{#if derived.index_content?.[0] === "off"}继承上级/数据（当前：不索引正文）{:else if derived.index_content?.[0] === "on"}继承上级/数据（当前：索引正文）{:else}继承上级（根节点默认索引）{/if}</option>
              <option value="on">索引正文</option>
              <option value="off">不索引正文</option>
            </select>
          </label>
          <p class="muted hint">标题和搜索过滤属性仍会索引；下级节点可以覆盖此设置。</p>
        </fieldset>

        <fieldset onfocusin={loadSuggestions}>
          <legend>搜索过滤</legend>
          {#if suggestionsLoading}<p class="muted hint">正在读取可选值…</p>{/if}
          {#each FILTER_DIMS as [d, label, hint]}
            <div class="row">
              <span class="lab">{label}</span>
              <div class="field">
                <ChipInput bind:values={rows[d].values} suggestions={suggestions[d] ?? []} presets={PRESETS[d] ?? []} placeholder={hint} onchange={() => touched(d)} />
                {#if rows[d].own || rows[d].values.length}
                  <div class="state muted">
                    {#if rows[d].own}
                      已修改{#if (derived[d] ?? []).length}（默认：{derived[d].join("、")}）{:else}（默认：无）{/if}
                      <button type="button" class="link" onclick={() => restore(d)}>恢复默认</button>
                    {:else}
                      来自上级或数据
                    {/if}
                  </div>
                {/if}
              </div>
            </div>
          {/each}
          <p class="muted hint">
            这些值用在全文搜索的过滤里（改动后会更新索引），不会改动原文件。对文件夹或笔记设置时，它下面的内容都适用；下层另有设置时以下层为准。
          </p>
        </fieldset>

        {#if isRoot && library}
          <fieldset>
            <legend>索引管理</legend>
            <div class="action-row">
              <div class="action-info">
                <strong>全文索引</strong>
                <span class="muted">{indexStatusText}</span>
              </div>
              {#if onindex}
                <button type="button" onclick={onindex} disabled={building || !!library.error}>
                  {building ? "建索引中…" : library.index_ready ? "重建索引" : "建立索引"}
                </button>
              {/if}
            </div>
            {#if library.kind === "folder" && onrules}
              <div class="action-row">
                <div class="action-info">
                  <strong>收录规则</strong>
                  <span class="muted">
                    后缀：{(library.exts ?? []).join(", ") || "默认"} · 单文件上限：{library.max_mb ? `${library.max_mb} MB` : "不限"}
                  </span>
                </div>
                <button type="button" onclick={onrules} disabled={building || !!library.error}>收录规则…</button>
              </div>
            {/if}
          </fieldset>
        {/if}
      {/if}

      {#if showOther && (viewMode === "list" || activeTab === "other")}
        <fieldset>
          <legend>资料源</legend>
          <div class="row">
            <span class="lab">位置</span>
            <div class="field">
              <input
                type="text"
                class="ro-input"
                readonly
                value={library.source || ""}
                title={library.source || ""}
                onclick={(e) => e.currentTarget.select()}
              />
            </div>
          </div>
          {#if onrelink}
            {@const isPackage = library.kind === "cbeta" || library.kind === "html" || library.kind === "zim"}
            <div class="action-row">
              <div class="action-info">
                <strong>{isPackage ? "重新定位 / 升级数据包" : "重新定位资料源"}</strong>
                <span class="muted">
                  {isPackage
                    ? "数据包移动位置或升级新版后，重新指向新路径（或原地重载），保留知识库 ID、书签、标签与阅读记录。"
                    : "资料移动位置后，重新指向新路径并保留知识库 ID 与关联记录。"}
                </span>
              </div>
              <button type="button" onclick={onrelink} disabled={building || gitUpdating}>
                {isPackage ? "重新定位 / 升级…" : "重新定位资料源…"}
              </button>
            </div>
          {/if}
        </fieldset>
      {/if}
    {/if}

    {#if error}<p class="err">{error}</p>{/if}
    </div>
    <div class="actions">
      <button type="button" onclick={onclose}>取消</button>
      <button class="primary" disabled={busy || loading}>{busy ? "保存中…" : "保存"}</button>
    </div>
    </form>
  </div>
</div>

<style>
  .backdrop {
    position: fixed; inset: 0; z-index: 950; background: rgba(0, 0, 0, 0.3);
    display: flex; align-items: center; justify-content: center;
  }
  .dialog { width: min(640px, calc(100vw - 32px)); max-height: calc(100vh - 48px); }
  .props-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 20px 0;
    border-bottom: 1px solid var(--line);
    flex: none;
  }
  .tabs { display: flex; gap: 4px; }
  .tab-btn {
    border: none;
    background: transparent;
    padding: 6px 12px 8px;
    border-radius: 0;
    border-bottom: 2px solid transparent;
    color: var(--muted);
    font-weight: 500;
    margin-bottom: -1px;
  }
  .tab-btn:hover { color: var(--ink); background: transparent; }
  .tab-btn.on { color: var(--accent); border-bottom-color: var(--accent); }
  .bar-label { font-size: 13px; padding: 6px 0 8px; }
  .mode-switch {
    display: inline-flex;
    border: 1px solid var(--line);
    border-radius: 6px;
    overflow: hidden;
    margin-bottom: 6px;
  }
  .mode-switch button {
    border: none;
    border-radius: 0;
    padding: 2px 9px;
    font-size: 12px;
    background: transparent;
    color: var(--muted);
  }
  .mode-switch button + button { border-left: 1px solid var(--line); }
  .mode-switch button.on { background: var(--accent); color: var(--paper); }
  fieldset { border: 1px solid var(--line); border-radius: 8px; margin: 10px 0; padding: 6px 14px 12px; }
  legend { padding: 0 6px; font-weight: 600; }
  .row { display: flex; gap: 12px; align-items: flex-start; margin: 12px 0; }
  .row:first-of-type { margin-top: 6px; }
  .row:last-of-type { margin-bottom: 4px; }
  .lab { width: 44px; flex: none; padding-top: 7px; font-size: 14px; line-height: 1.4; }
  .field { flex: 1; min-width: 0; }
  .field select { width: 100%; box-sizing: border-box; }
  .ro-input {
    width: 100%;
    box-sizing: border-box;
    padding: 6px 8px;
    border: 1px solid var(--line);
    border-radius: 6px;
    font-family: ui-monospace, SFMono-Regular, Consolas, monospace;
    font-size: 13px;
    line-height: 1.4;
    color: var(--muted);
    background: var(--bg);
  }
  .action-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 0;
  }
  .action-row + .action-row { border-top: 1px solid var(--line); }
  .action-info { display: flex; flex-direction: column; gap: 2px; min-width: 0; font-size: 13px; }
  .action-info strong { font-weight: 600; }
  .action-row button { flex: none; }
  .state { font-size: 12px; line-height: 1.4; margin-top: 4px; padding: 0 2px; }
  .hint { font-size: 12.5px; line-height: 1.5; margin: 6px 0 0; }
  .err { color: var(--hl); white-space: pre-wrap; }
  .actions { display: flex; justify-content: flex-end; gap: 8px; margin-top: 8px; }
</style>

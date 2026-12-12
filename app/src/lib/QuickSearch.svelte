<script module>
  // kept between openings, like IDEA's Search Everywhere
  let lastQuery = "";
  let lastLib = null;
  let lastQuote = null;

  // `#` commands (CBETA): shown when the query is `#` or not a valid command
  const COMMANDS = [
    ["#T01n0001_p0001a01", "转到 T0001 的 0001a01 行"],
    ["#T0001_p0001a01", "转到 T0001 的 0001a01 行"],
    ["#T01, no. 1, p. 1a1", "转到 T0001 的 0001a01 行（CBETA 引用格式）"],
    ["#T01n0001_1、#T01n0001_001", "转到 T0001 的第 1 卷"],
    ["#T0001_1、#T0001_001", "转到 T0001 的第 1 卷"],
    ["#T0001", "转到 T0001"],
  ];
</script>

<script>
  // Title quick search (design-spec 8.7): a popup opened by pressing Shift
  // twice. Searches the titles of books, chapters, juan and articles as you
  // type; the tabs limit it to one knowledge library.
  import { onMount, tick } from "svelte";
  import * as api from "./api.js";
  import { settings } from "./settings.svelte.js";

  // `scope`: { lib, label, within } when started from a node of the tree
  let { libraries, onopen, onclose, scope = null, initialQuery = null } = $props();

  const KIND = { book: "经", chapter: "目", juan: "卷", article: "文", folder: "夹", cite: "引", cite_missing: "引" };
  const KIND_TITLE = {
    book: "经",
    chapter: "目次（序、品、分、经…）",
    juan: "卷",
    article: "文章",
    folder: "文件夹（在目录树中定位）",
    cite: "CBETA 引用",
    cite_missing: "CBETA 引用",
  };

  // svelte-ignore state_referenced_locally
  let query = $state(initialQuery ?? lastQuery);
  let quote = $state(lastQuote); // quote of a pasted citation, highlighted when opened
  // svelte-ignore state_referenced_locally
  let lib = $state(scope ? scope.lib : libraries.some((l) => l.id === lastLib) ? lastLib : null);
  let result = $state(null);
  let error = $state("");
  let loading = $state(false);
  let selected = $state(0);
  let input = $state();
  let list = $state();
  let titlesProgress = $state({});
  let titlesError = $state({});
  let seq = 0;

  const isCommand = $derived(query.trim().startsWith("#"));
  const tabs = $derived(scope ? [] : [{ id: null, title: "全部" }, ...libraries.map((l) => ({ id: l.id, title: l.title }))]);
  const libTitle = $derived(Object.fromEntries(libraries.map((l) => [l.id, l.title])));
  const counts = $derived(Object.fromEntries((result?.libraries ?? []).map((c) => [c.id, c.count])));
  const allCount = $derived((result?.libraries ?? []).reduce((n, c) => n + c.count, 0));
  const buildingIds = $derived(result?.building ?? []);
  const relevantBuilding = $derived(
    buildingIds.filter((id) => !titlesError[id] && (lib === null || lib === id))
  );
  const relevantBuildErrors = $derived(
    Object.entries(titlesError).filter(([id]) => lib === null || lib === id)
  );

  function formatBuildingNotice(ids) {
    return ids
      .map((id) => {
        const name = libTitle[id] || id;
        const p = titlesProgress[id];
        if (p && p.total > 0) {
          const pct = Math.min(100, Math.floor((p.done * 100) / p.total));
          return `《${name}》（${pct}%）`;
        }
        return `《${name}》`;
      })
      .join("、");
  }

  onMount(() => {
    input.focus();
    input.select();
    let alive = true;
    const un1 = api.onTitlesProgress((p) => {
      if (!alive) return;
      titlesProgress = { ...titlesProgress, [p.lib]: p };
    });
    const un2 = api.onTitlesDone((d) => {
      if (!alive) return;
      const nextProg = { ...titlesProgress };
      delete nextProg[d.lib];
      titlesProgress = nextProg;
      if (d.error) {
        titlesError = { ...titlesError, [d.lib]: d.error };
      } else {
        if (titlesError[d.lib]) {
          const nextErr = { ...titlesError };
          delete nextErr[d.lib];
          titlesError = nextErr;
        }
        if (result?.building?.includes(d.lib)) {
          run();
        }
      }
    });
    run();
    return () => {
      alive = false;
      un1.then((f) => f()).catch(() => {});
      un2.then((f) => f()).catch(() => {});
    };
  });

  // `more`: the next batch is added to the list (the same search, a larger limit)
  async function run(more = false) {
    const my = ++seq;
    if (!query.trim().startsWith("#")) quote = null;
    if (!scope) {
      lastQuery = query;
      lastLib = lib;
      lastQuote = quote;
    }
    loading = true;
    try {
      const limit = more && result ? result.items.length + settings.quickLimit : settings.quickLimit;
      const r = await api.quickSearch(query, lib, limit, quote, scope?.within ?? null, settings.quickPinyin);
      if (my !== seq) return;
      result = r;
      error = "";
      if (r.building?.some((id) => !titlesError[id])) {
        api.prepareTitles().catch(() => {});
      }
      if (!more) {
        selected = 0;
        list?.scrollTo(0, 0);
      }
    } catch (e) {
      if (my === seq) error = String(e);
    } finally {
      if (my === seq) loading = false;
    }
  }

  // pasted CBETA citation text -> its `#` command (the quote is kept apart)
  async function paste(e) {
    const text = e.clipboardData?.getData("text") ?? "";
    if (!text) return;
    try {
      const c = await api.citationCommand(text);
      if (c && query.includes(text.trim())) {
        query = c.command;
        quote = c.quote;
        run();
      }
    } catch {}
  }

  function setLib(id) {
    lib = id;
    run();
    input.focus();
  }

  const hitCap = $derived(
    !!result && result.total > result.items.length && result.items.length >= (result.max_limit || 5000)
  );

  /** The end of the list is near: add the next batch. */
  function loadMore() {
    if (!result || loading || hitCap || result.items.length >= result.total) return;
    run(true);
  }

  function onListScroll() {
    if (list && list.scrollTop + list.clientHeight >= list.scrollHeight - 120) loadMore();
  }

  async function move(delta) {
    const n = result?.items.length ?? 0;
    if (!n) return;
    selected = Math.max(0, Math.min(n - 1, selected + delta));
    if (selected >= n - 3) loadMore();
    await tick();
    list?.querySelector(`[data-i="${selected}"]`)?.scrollIntoView({ block: "nearest" });
  }

  function choose(item) {
    if (!item || item.kind === "cite_missing") return;
    onclose();
    onopen(item);
  }

  function keydown(e) {
    switch (e.key) {
      case "ArrowDown":
        e.preventDefault();
        move(1);
        break;
      case "ArrowUp":
        e.preventDefault();
        move(-1);
        break;
      case "PageDown":
        e.preventDefault();
        move(10);
        break;
      case "PageUp":
        e.preventDefault();
        move(-10);
        break;
      case "Enter":
        e.preventDefault();
        choose(result?.items[selected]);
        break;
      case "Escape":
        e.preventDefault();
        onclose();
        break;
      case "Tab": {
        // next / previous knowledge library
        e.preventDefault();
        if (!tabs.length) break;
        const i = tabs.findIndex((t) => t.id === lib);
        const next = tabs[(i + (e.shiftKey ? tabs.length - 1 : 1)) % tabs.length];
        setLib(next.id);
        break;
      }
    }
  }

  function onTabsWheel(e) {
    const el = e.currentTarget;
    if (el.scrollWidth <= el.clientWidth) return;
    const delta = Math.abs(e.deltaX) > Math.abs(e.deltaY) ? e.deltaX : e.deltaY;
    if (!delta) return;
    e.preventDefault();
    el.scrollLeft += delta;
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events -->
<div class="backdrop" onmousedown={(e) => e.target === e.currentTarget && onclose()}>
  <div class="dialog" role="dialog" aria-label="标题快搜" aria-modal="true">
    <div class="tabs" role="tablist" aria-label="知识库" onwheel={onTabsWheel}>
      {#if scope}<span class="scopechip" title="从目录树的这个节点搜索">范围：<b>{scope.label}</b></span>{/if}
      {#each tabs as t (t.id)}
        <button role="tab" class:active={t.id === lib} aria-selected={t.id === lib} tabindex="-1"
          onclick={() => setLib(t.id)}>
          {t.title}
          {#if result}<span class="count">{t.id === null ? allCount : buildingIds.includes(t.id) ? "…" : (counts[t.id] ?? 0)}</span>{/if}
        </button>
      {/each}
    </div>
    <div class="field">
      <input bind:this={input} bind:value={query} oninput={() => run()} onpaste={paste} onkeydown={keydown}
        placeholder="标题、编号、作者或译者（空格分隔关键词）" aria-label="快搜" spellcheck="false" />
      <span class="stat">
        {#if loading && !result}准备标题…
        {:else if result}{result.total > result.items.length ? `显示 ${result.items.length} / ${result.total} 项${hitCap ? "（已达浏览上限）" : ""}` : `${result.total} 项`}，{result.millis.toFixed(0)} ms
        {/if}
      </span>
      <span class="help" title={"输入标题、编号、作者或译者；空格分隔多个关键词，简繁通用。\n输入 # 转到 CBETA 的经、卷或行（如 #T0001_001、#T01n0001_p0001a01），也可以直接粘贴 CBETA 的引用文字。\n↑↓ 选择，Enter 打开，Tab 切换知识库，Esc 关闭。"}>?</span>
    </div>
    {#if error}
      <p class="note error">{error}</p>
    {:else if !libraries.length}
      <p class="note">还没有绑定知识库。</p>
    {:else if isCommand && !result?.items.length}
      <div class="note">
        <p>转到 CBETA 的经、卷或行，请使用以下格式（也可以直接粘贴 CBETA 的引用文字）：</p>
        <table class="cmds">
          <tbody>{#each COMMANDS as [c, d]}<tr><td><code>{c}</code></td><td>{d}</td></tr>{/each}</tbody>
        </table>
      </div>
    {:else if result && !result.items.length && !relevantBuilding.length && !relevantBuildErrors.length}
      <p class="note">没有找到。</p>
    {/if}
    {#if relevantBuilding.length}
      <p class="note">正在为 {formatBuildingNotice(relevantBuilding)} 建立标题索引，完成后将自动刷新结果…</p>
    {/if}
    {#each relevantBuildErrors as [id, msg] (id)}
      <p class="note error">《{libTitle[id] || id}》标题索引建立失败：{msg}</p>
    {/each}
    <ul class="list dialog-list" bind:this={list} role="listbox" aria-label="结果" onscroll={onListScroll}>
      {#each result?.items ?? [] as item, i (i)}
        <li data-i={i} role="option" aria-selected={i === selected} class:sel={i === selected}
          onmousemove={() => (selected = i)} onclick={() => choose(item)}>
          <span class="kind k-{item.kind}" title={KIND_TITLE[item.kind]}>{KIND[item.kind]}</span>
          <span class="main">
            {#if item.kind === "cite"}<span class="go">转到 »</span>{/if}
            <span class="title" class:missing={item.kind === "cite_missing"}>{item.title}</span>
            {#if item.parent_title}<span class="ctx">{item.parent_title}</span>{/if}
            {#if item.kind === "cite"}<span class="ctx">{item.lb}</span>{/if}
            {#if item.context && item.context !== item.parent_title}<span class="ctx">{item.context}</span>{/if}
            {#if item.author}<span class="ctx">{item.author}</span>{/if}
          </span>
          {#if lib === null && libraries.length > 1}<span class="lib">{libTitle[item.lib]}</span>{/if}
        </li>
      {/each}
      {#if hitCap}
        <li class="cap-note" role="presentation">
          已显示前 {result.items.length} 项（共 {result.total} 项），请输入更多关键词缩小范围。
        </li>
      {/if}
    </ul>
  </div>
</div>

<style>
  .backdrop {
    position: fixed; inset: 0; z-index: 1000; background: rgba(0, 0, 0, 0.18);
    display: flex; justify-content: center; align-items: flex-start; padding-top: var(--dialog-list-top);
  }
  @keyframes qs-in {
    from { opacity: 0; transform: translateY(-8px) scale(0.99); }
    to { opacity: 1; transform: none; }
  }
  .dialog {
    width: var(--dialog-list-w); max-height: var(--dialog-list-h); display: flex; flex-direction: column;
    background: var(--paper); border: 1px solid var(--line); border-radius: 8px;
    box-shadow: 0 12px 40px rgba(0, 0, 0, 0.25); overflow: hidden;
    animation: qs-in var(--dur-mid, 170ms) var(--ease-out, ease-out);
  }
  .tabs, .field { flex: none; }
  .tabs {
    display: flex; align-items: center; gap: 2px; padding: 6px 8px 0; background: var(--panel);
    border-bottom: 1px solid var(--line); overflow-x: auto;
  }
  .tabs button {
    border: none; background: none; padding: 6px 10px; border-radius: 6px 6px 0 0; white-space: nowrap;
    font-size: 13px; color: var(--muted); border-bottom: 2px solid transparent;
    transition: color var(--dur-fast, 120ms) var(--ease-out, ease-out),
      border-color var(--dur-fast, 120ms) var(--ease-out, ease-out);
  }
  .tabs button:hover { color: var(--ink); }
  .scopechip { padding: 6px 4px; color: var(--muted); }
  .scopechip b { color: var(--accent); }
  .tabs button.active { color: var(--accent); border-bottom-color: var(--accent); font-weight: 600; }
  .count { font-size: 11px; color: var(--muted); margin-left: 3px; font-weight: 400; }
  .help {
    width: 20px; height: 20px; flex: none; border-radius: 50%; border: 1px solid var(--muted);
    color: var(--muted); font-size: 12px; display: grid; place-items: center; cursor: help;
  }
  .field { display: flex; align-items: center; gap: 12px; padding: 8px 12px; border-bottom: 1px solid var(--line); }
  .field input { flex: 1; font-size: 16px; border: none; background: none; outline: none; padding: 4px 0; color: var(--ink); }
  .stat { font-size: 12px; color: var(--muted); white-space: nowrap; }
  .note { padding: 8px 14px; margin: 0; font-size: 14px; color: var(--muted); }
  .note.error { color: var(--hl); }
  .note p { margin: 0 0 6px; }
  .cmds { border-collapse: collapse; color: var(--ink); }
  .cmds td { padding: 3px 16px 3px 0; border-bottom: 1px dashed var(--line); }
  .cmds code { font-family: Consolas, monospace; font-size: 13px; }
  .list { list-style: none; margin: 0; padding: 4px 0; overflow-y: auto; flex: 1; min-height: 0; }
  .list li {
    display: flex; align-items: center; gap: 8px; padding: 4px 12px; cursor: pointer; min-height: 28px;
    transition: background-color 80ms var(--ease-out, ease-out);
  }
  .list li.sel { background: var(--accent-soft); }
  .kind {
    flex: none; width: 20px; height: 20px; border-radius: 4px; display: grid; place-items: center;
    font-size: 12px; color: var(--paper); background: var(--muted);
  }
  .k-book, .k-article, .k-folder, .k-cite { background: var(--accent); }
  .go { color: var(--accent); font-weight: 600; margin-right: 4px; }
  .missing { color: var(--hl); }
  .main { flex: 1; min-width: 0; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .title { color: var(--ink); }
  .ctx { color: var(--muted); font-size: 13px; }
  .ctx::before { content: " / "; }
  .lib { flex: none; font-size: 12px; color: var(--muted); max-width: 30%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .cap-note { justify-content: center; color: var(--muted); font-size: 12.5px; cursor: default; padding: 10px 14px; }
  .cap-note:hover { background: none; }
</style>

<script>
  import Icon from "./Icon.svelte";

  let { tab, onclose } = $props();
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  class="dv-default-tab sl-tab"
  onpointerdown={(e) => {
    if (e.button === 1) e.preventDefault();
  }}
  onauxclick={(e) => {
    if (e.button === 1) {
      e.preventDefault();
      e.stopPropagation();
      onclose();
    }
  }}
>
  <span class="sl-tab-icon" aria-hidden="true">
    <Icon name={tab.icon} size={14} />
  </span>
  <span class="dv-default-tab-content sl-tab-label">
    <span class="sl-tab-title">{tab.title}</span>
    {#if tab.subtitle}
      <span class="sl-tab-sub">{tab.subtitle}</span>
    {/if}
  </span>
  <!-- svelte-ignore a11y_click_events_have_key_events -->
  <div
    class="dv-default-tab-action"
    role="button"
    tabindex="-1"
    aria-label="关闭标签页"
    onpointerdown={(e) => e.preventDefault()}
    onclick={(e) => {
      e.stopPropagation();
      onclose();
    }}
  >
    <svg viewBox="0 0 12 12" width="10" height="10" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" aria-hidden="true">
      <path d="M2.5 2.5l7 7M9.5 2.5l-7 7" />
    </svg>
  </div>
</div>

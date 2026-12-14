<script lang="ts">
  import { app } from "./app.svelte";
  import { countText } from "./selection";
  import { isEditable } from "./shortcuts";

  /** Escape leaves select mode, unless the user is typing in a field (the search box has its own). */
  function keydown(event: KeyboardEvent) {
    if (event.key !== "Escape" || event.defaultPrevented || !app.selectMode) return;
    const element = event.target instanceof HTMLElement ? event.target : null;
    if (
      element &&
      isEditable({
        tagName: element.tagName,
        type: element instanceof HTMLInputElement ? element.type : undefined,
        isContentEditable: element.isContentEditable,
        isSearchBox: false,
      })
    ) {
      return;
    }
    event.preventDefault();
    app.clearSelection();
  }
</script>

<svelte:window onkeydown={keydown} />

{#if app.selectMode}
  <div class="bar" role="toolbar" aria-label="Selected messages">
    <span class="count" role="status" aria-live="polite">{countText(app.selected.size)}</span>
    {#each app.bulkActions as button (button.action)}
      <button type="button" onclick={() => app.actOnSelection(button.action)}>
        {button.label}
      </button>
    {/each}
    <span class="spacer"></span>
    <button type="button" onclick={() => app.selectAllLoaded()}>Select all loaded</button>
    <button type="button" onclick={() => app.clearSelection()}>Clear</button>
  </div>
  <p class="note small" role="status" aria-live="polite">{app.selectionNote}</p>
{/if}

<style>
  .bar {
    position: sticky;
    inset-block-start: 0;
    z-index: 1;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.4rem;
    padding: 0.4rem;
    background: #eef3fd;
    border-block-end: 1px solid #c5d5f5;
  }
  .bar button {
    min-block-size: 2.25rem;
  }
  .count {
    font-weight: 700;
    margin-inline-end: 0.4rem;
  }
  .spacer {
    flex: 1;
  }
  .note {
    margin: 0;
    padding-inline: 0.4rem;
    font-size: 0.8rem;
    color: #555;
  }
  .note:empty {
    display: none;
  }
</style>

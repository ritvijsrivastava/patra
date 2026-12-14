<script lang="ts">
  import { tick, untrack } from "svelte";
  import { app } from "./app.svelte";
  import MessageList from "./MessageList.svelte";
  import MessagePane from "./MessagePane.svelte";

  let listPanel = $state<HTMLElement>();
  let panePanel = $state<HTMLElement>();
  /** The message that was open before the last change, so Back can return focus to its row. */
  let previousId: number | null = null;

  // Keep keyboard focus where the layout puts the user. In the narrow layout opening a message
  // hides the list, so focus moves to the message; Back returns it to the message's row.
  $effect(() => {
    const id = app.selectedId;
    const before = previousId;
    previousId = id;
    if (id !== null) {
      void tick().then(() => {
        if (listPanel && getComputedStyle(listPanel).display === "none") panePanel?.focus();
      });
    } else if (before !== null && !untrack(() => app.selectMode)) {
      // Not when select mode closed the pane: focus stays on the checkbox that was ticked.
      void tick().then(() =>
        document.querySelector<HTMLElement>(`[data-message-id="${before}"]`)?.focus(),
      );
    }
  });
</script>

<div class="mailbox" data-open={app.selectedId !== null ? "true" : "false"}>
  <div class="layout">
    <div class="list" bind:this={listPanel}><MessageList /></div>
    <div class="pane" bind:this={panePanel} tabindex="-1"><MessagePane /></div>
  </div>
</div>

<style>
  /* The layout follows the width of this box, not of the window. */
  .mailbox {
    container-type: inline-size;
  }
  .layout {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    gap: 1rem;
  }
  /* Narrow: one column. The list, or the open message with its Back button. */
  .mailbox[data-open="true"] .list,
  .mailbox[data-open="false"] .pane {
    display: none;
  }
  .pane:focus {
    outline: none;
  }
  .pane:focus-visible {
    outline: 3px solid #0b57d0;
    outline-offset: 2px;
  }

  /* Wide: list on the left, message on the right. */
  @container (inline-size >= 56rem) {
    .layout {
      grid-template-columns: minmax(18rem, 24rem) minmax(0, 1fr);
      align-items: start;
    }
    .mailbox[data-open] .list,
    .mailbox[data-open] .pane {
      display: block;
    }
    .list {
      max-block-size: 80dvh;
      overflow-y: auto;
      overscroll-behavior: contain;
      scrollbar-gutter: stable;
    }
  }
</style>

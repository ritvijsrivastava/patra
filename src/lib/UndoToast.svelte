<script lang="ts">
  import { app } from "./app.svelte";
</script>

<!--
  The live region is always in the page, so a screen reader announces the text when it appears.
  Nothing here takes the focus: the user keeps typing or reading where they were.
-->
<div class="toast-region" role="status" aria-live="polite">
  {#if app.undoToast}
    <div class="toast">
      <span class="text">{app.undoToast.text}</span>
      <button type="button" class="undo" onclick={() => app.undo()}>Undo</button>
      <button type="button" class="dismiss" aria-label="Dismiss" onclick={() => app.dismissUndo()}>
        ×
      </button>
    </div>
  {/if}
</div>

<style>
  .toast-region {
    position: fixed;
    inset-block-end: 1.25rem;
    inset-inline: 0;
    display: flex;
    justify-content: center;
    pointer-events: none;
    z-index: 10;
  }
  .toast {
    pointer-events: auto;
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.35rem 0.4rem 0.35rem 1rem;
    background: #202124;
    color: #fff;
    border-radius: 0.5rem;
    box-shadow: 0 2px 10px rgb(0 0 0 / 0.3);
    font-family: system-ui, sans-serif;
  }
  button {
    min-block-size: 2.25rem;
    border: 0;
    border-radius: 0.35rem;
    background: none;
    font: inherit;
    cursor: pointer;
  }
  .undo {
    padding-inline: 0.75rem;
    color: #8ab4f8;
    font-weight: 700;
  }
  .dismiss {
    inline-size: 2.25rem;
    color: #fff;
    font-size: 1.25rem;
  }
  button:hover {
    background: rgb(255 255 255 / 0.12);
  }
  button:focus-visible {
    outline: 3px solid #8ab4f8;
    outline-offset: 1px;
  }
</style>

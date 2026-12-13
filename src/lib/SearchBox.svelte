<script lang="ts">
  import { onDestroy } from "svelte";
  import type { SearchOrder } from "./api";
  import { app } from "./app.svelte";
  import { debounce } from "./debounce";
  import { statusLines } from "./searchStatus";
  import { searchShortcut } from "./shortcuts";

  /** How long after the last key the search starts. */
  const WAIT_MS = 300;

  let input = $state<HTMLInputElement>();
  let text = $state("");

  const apply = debounce((value: string) => app.setQuery(value), WAIT_MS);
  onDestroy(() => apply.cancel());

  /** The user typed or cleared the box. Clearing ends the search at once; typing waits. */
  function typed() {
    if (text.trim() === "") {
      apply.cancel();
      app.setQuery("");
    } else {
      apply.call(text);
    }
  }

  /** Enter searches without waiting. */
  function submit(event: SubmitEvent) {
    event.preventDefault();
    apply.cancel();
    app.setQuery(text);
  }

  /** Escape empties the box and brings back the folder list. */
  function keydown(event: KeyboardEvent) {
    if (event.key !== "Escape" || text === "") return;
    event.preventDefault();
    text = "";
    apply.cancel();
    app.setQuery("");
  }

  /** `/` and Ctrl+K move the focus here, unless the user is typing in another field. */
  function shortcut(event: KeyboardEvent) {
    const element = event.target instanceof HTMLElement ? event.target : null;
    const action = searchShortcut(
      event,
      element && {
        tagName: element.tagName,
        type: element instanceof HTMLInputElement ? element.type : undefined,
        isContentEditable: element.isContentEditable,
        isSearchBox: element === input,
      },
    );
    if (action === null) return;
    event.preventDefault();
    input?.focus();
    input?.select();
  }

  const lines = $derived(
    app.searchActive && app.searchInfo
      ? statusLines({
          count: app.rows.length,
          partial: app.rows.filter((r) => r.partial).length,
          hasMore: app.hasMore,
          order: app.searchOrder,
          typed: app.query,
          ignored: app.searchInfo.ignored,
          coverage: app.searchInfo.coverage,
        })
      : [],
  );
</script>

<svelte:window onkeydown={shortcut} />

<form role="search" onsubmit={submit}>
  <div class="row">
    <label class="grow">
      <span class="label">Search mail</span>
      <input
        bind:this={input}
        bind:value={text}
        oninput={typed}
        onkeydown={keydown}
        type="search"
        placeholder="Search all mail (press / or Ctrl+K)"
        autocomplete="off"
        spellcheck="false"
        enterkeyhint="search"
        aria-keyshortcuts="/ Control+K"
      />
    </label>
    <label>
      <span class="label">Sort by</span>
      <select
        value={app.searchOrder}
        onchange={(e) => app.setSearchOrder(e.currentTarget.value as SearchOrder)}
      >
        <option value="best">Best match</option>
        <option value="newest">Newest first</option>
        <option value="oldest">Oldest first</option>
      </select>
    </label>
  </div>

  <div class="status small" aria-live="polite">
    {#each lines as line (line)}
      <p>{line}</p>
    {/each}
  </div>
</form>

<style>
  form {
    margin-block: 0.75rem;
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    gap: 0.75rem;
    align-items: end;
  }
  .grow {
    flex: 1 1 16rem;
  }
  label {
    display: flex;
    flex-direction: column;
    gap: 0.15rem;
  }
  .label {
    font-size: 0.8rem;
    color: #555;
  }
  input,
  select {
    min-block-size: 2.25rem;
    font: inherit;
  }
  input:focus-visible,
  select:focus-visible {
    outline: 3px solid #0b57d0;
    outline-offset: 1px;
  }
  .status {
    min-block-size: 1.2rem;
  }
  .status p {
    margin: 0.15rem 0 0;
  }
  .small {
    font-size: 0.85rem;
    color: #555;
  }
</style>

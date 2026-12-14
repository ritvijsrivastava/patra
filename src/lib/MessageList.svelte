<script lang="ts">
  import { app, STARRED_SHOWN } from "./app.svelte";
  import { splitExcerpt } from "./excerpt";
  import { everythingIgnored } from "./searchStatus";
  import SelectionBar from "./SelectionBar.svelte";

  /** Time for today's mail, date for older mail. `ms` is milliseconds since the epoch. */
  function when(ms: number): string {
    const date = new Date(ms);
    const sameDay = date.toDateString() === new Date().toDateString();
    return sameDay
      ? date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
      : date.toLocaleDateString();
  }

  /** The row last focused with the keyboard. */
  let focusedId = $state<number | null>(null);

  /**
   * The one row Tab reaches (a roving tab stop, so Tab does not walk through every message):
   * the focused row, else the open message, else the first row. Arrow keys move between rows.
   */
  const tabStopId = $derived.by(() => {
    const has = (id: number | null) => id !== null && app.navRows.some((r) => r.id === id);
    if (has(focusedId)) return focusedId;
    if (has(app.selectedId)) return app.selectedId;
    return app.navRows[0]?.id ?? null;
  });

  /** A click on a row opens it; in select mode it ticks or unticks the row instead. */
  function clickRow(id: number) {
    if (app.selectMode) app.toggleSelected(id);
    else void app.openMessage(id);
  }

  /** The checkbox of a row. Shift+click ticks the range from the last ticked row. */
  function tick(event: MouseEvent, id: number) {
    const box = event.currentTarget as HTMLInputElement;
    app.toggleSelected(id, event.shiftKey);
    box.checked = app.selected.has(id); // the limit may have refused the tick
  }

  function moveFocus(event: KeyboardEvent) {
    const keys = ["ArrowDown", "ArrowUp", "Home", "End"];
    if (!keys.includes(event.key)) return;
    const rows = app.navRows;
    const here = rows.findIndex((r) => r.id === focusedId);
    if (here < 0) return;
    const target =
      event.key === "Home"
        ? 0
        : event.key === "End"
          ? rows.length - 1
          : Math.min(rows.length - 1, Math.max(0, here + (event.key === "ArrowDown" ? 1 : -1)));
    event.preventDefault();
    document.querySelector<HTMLElement>(`[data-message-id="${rows[target].id}"]`)?.focus();
  }
</script>

{#snippet item(row: (typeof app.rows)[number], index: number)}
  {@const selected = row.id === app.selectedId}
  {@const ticked = app.selected.has(row.id)}
  {#if app.searchActive && row.partial && index > 0 && !app.rows[index - 1].partial}
    <li class="group">Only some of the words match</li>
  {/if}
  <li class:unread={!row.is_read} class:selected class:ticked>
    <input
      type="checkbox"
      class="pick"
      checked={ticked}
      aria-label={`Select ${row.subject ?? "(no subject)"}`}
      tabindex={row.id === tabStopId ? 0 : -1}
      onclick={(e) => tick(e, row.id)}
    />
    <button
      type="button"
      class="star-toggle"
      class:on={row.is_starred}
      aria-pressed={row.is_starred}
      aria-label={row.is_starred ? "Unstar" : "Star"}
      tabindex={row.id === tabStopId ? 0 : -1}
      onclick={() => app.act(row.id, row.is_starred ? "unstar" : "star")}
    >
      {row.is_starred ? "★" : "☆"}
    </button>
    <button
      type="button"
      class="row"
      data-message-id={row.id}
      aria-current={selected ? "true" : undefined}
      tabindex={row.id === tabStopId ? 0 : -1}
      onclick={() => clickRow(row.id)}
      onfocus={() => (focusedId = row.id)}
      onkeydown={moveFocus}
    >
      <span class="top">
        <span class="from">{row.from_name ?? row.from_addr ?? "(unknown sender)"}</span>
        <span class="date">{when(row.date)}</span>
      </span>
      <span class="subject">{row.subject ?? "(no subject)"}</span>
      {#if app.searchActive && row.excerpt}
        <!-- prettier-ignore -->
        <span class="snippet excerpt">{#each splitExcerpt(row.excerpt) as piece}{#if piece.match}<mark>{piece.text}</mark>{:else}{piece.text}{/if}{/each}</span>
      {:else}
        <span class="snippet">{row.snippet}</span>
      {/if}
      {#if app.scope === "all"}<span class="account">{row.account_email}</span>{/if}
    </button>
  </li>
{/snippet}

<section>
  <SelectionBar />
  {#if app.rows.length === 0 && app.starred.length === 0 && !app.listLoading}
    <p class="empty">
      {#if app.searchActive}
        {app.searchInfo && everythingIgnored(app.query, app.searchInfo.ignored)
          ? "Type at least 3 characters to search."
          : "No matches."}
      {:else if app.summary.unsynced > 0}
        No {app.folderName} mail stored yet. Press Sync.
      {:else}
        No messages in {app.folderName}.
      {/if}
    </p>
  {:else}
    {#if app.starredTotal > 0}
      <section class="starred" aria-label="Starred">
        <h2>
          <button
            type="button"
            class="fold"
            aria-expanded={!app.starredCollapsed}
            onclick={() => (app.starredCollapsed = !app.starredCollapsed)}
          >
            <span aria-hidden="true">{app.starredCollapsed ? "▸" : "▾"}</span>
            Starred ({app.starredTotal})
          </button>
        </h2>
        {#if !app.starredCollapsed}
          <ul class="messages">
            {#each app.starred as row (row.id)}
              {@render item(row, -1)}
            {/each}
          </ul>
          {#if app.starredTotal > Math.min(app.starred.length, STARRED_SHOWN)}
            <p class="more-starred">
              Showing {app.starred.length} of {app.starredTotal} starred. Search to find others.
            </p>
          {/if}
        {/if}
      </section>
    {/if}
    <ul class="messages">
      {#each app.rows as row, index (row.id)}
        {@render item(row, index)}
      {/each}
    </ul>
    {#if app.hasMore}
      <button onclick={() => app.loadMore()} disabled={app.listLoading}>
        {app.listLoading ? "Loading…" : "Load more"}
      </button>
    {/if}
  {/if}
</section>

<style>
  .messages {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  li {
    display: flex;
    align-items: stretch;
    border-bottom: 1px solid #ddd;
  }
  li.selected,
  li.ticked {
    background: #eef3fd;
  }
  .pick {
    flex: none;
    align-self: center;
    inline-size: 1.15rem;
    block-size: 1.15rem;
    margin: 0 0.45rem 0 0.6rem;
    cursor: pointer;
  }
  .pick:focus-visible {
    outline: 3px solid #0b57d0;
    outline-offset: 2px;
  }
  .row {
    display: block;
    flex: 1;
    min-inline-size: 0;
    min-block-size: 2.75rem;
    padding: 0.5rem 0.4rem;
    border: 0;
    background: none;
    font: inherit;
    color: inherit;
    text-align: start;
    cursor: pointer;
  }
  .row:hover {
    background: #f5f5f5;
  }
  .row:focus-visible {
    outline: 3px solid #0b57d0;
    outline-offset: -3px;
  }
  .top {
    display: flex;
    justify-content: space-between;
    gap: 1rem;
  }
  .subject,
  .snippet,
  .account {
    display: block;
  }
  .unread .from,
  .unread .subject {
    font-weight: 700;
  }
  .date,
  .snippet,
  .account {
    font-size: 0.8rem;
    color: #666;
  }
  .snippet {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .group {
    padding: 0.35rem 0.4rem;
    font-size: 0.8rem;
    color: #555;
    background: #f3f3f3;
    border-bottom: 1px solid #ddd;
  }
  /* A search excerpt may show two windows of text: let it use two lines. */
  .excerpt {
    white-space: normal;
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
  }
  mark {
    background: #fff3a3;
    color: inherit;
    border-radius: 2px;
  }
  .star-toggle {
    flex: none;
    inline-size: 2.5rem;
    min-block-size: 2.75rem;
    border: 0;
    background: none;
    font-size: 1.1rem;
    color: #777;
    cursor: pointer;
  }
  .star-toggle.on {
    color: #d9a400;
  }
  .star-toggle:hover {
    background: #f5f5f5;
  }
  .star-toggle:focus-visible {
    outline: 3px solid #0b57d0;
    outline-offset: -3px;
  }
  .starred {
    margin-block-end: 0.75rem;
    border-block-end: 2px solid #ddd;
  }
  .starred h2 {
    margin: 0;
    font-size: 0.9rem;
  }
  .fold {
    inline-size: 100%;
    min-block-size: 2.25rem;
    padding: 0.3rem 0.4rem;
    border: 0;
    background: #fff9e0;
    font: inherit;
    font-weight: 700;
    text-align: start;
    cursor: pointer;
  }
  .fold:focus-visible {
    outline: 3px solid #0b57d0;
    outline-offset: -3px;
  }
  .more-starred {
    margin: 0;
    padding: 0.35rem 0.4rem;
    font-size: 0.8rem;
    color: #555;
  }
  .empty {
    color: #666;
  }
</style>

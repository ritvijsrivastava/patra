<script lang="ts">
  import { app } from "./app.svelte";
  import { splitExcerpt } from "./excerpt";
  import { everythingIgnored } from "./searchStatus";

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
    const has = (id: number | null) => id !== null && app.rows.some((r) => r.id === id);
    if (has(focusedId)) return focusedId;
    if (has(app.selectedId)) return app.selectedId;
    return app.rows[0]?.id ?? null;
  });

  function moveFocus(event: KeyboardEvent) {
    const keys = ["ArrowDown", "ArrowUp", "Home", "End"];
    if (!keys.includes(event.key)) return;
    const rows = app.rows;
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

<section>
  {#if app.rows.length === 0 && !app.listLoading}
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
    <ul class="messages">
      {#each app.rows as row, index (row.id)}
        {@const selected = row.id === app.selectedId}
        {#if app.searchActive && row.partial && index > 0 && !app.rows[index - 1].partial}
          <li class="group">Only some of the words match</li>
        {/if}
        <li class:unread={!row.is_read} class:selected>
          <button
            type="button"
            class="row"
            data-message-id={row.id}
            aria-current={selected ? "true" : undefined}
            tabindex={row.id === tabStopId ? 0 : -1}
            onclick={() => app.openMessage(row.id)}
            onfocus={() => (focusedId = row.id)}
            onkeydown={moveFocus}
          >
            <span class="top">
              <span class="from">{row.from_name ?? row.from_addr ?? "(unknown sender)"}</span>
              <span class="date">{when(row.date)}</span>
            </span>
            <span class="subject">
              {#if row.is_starred}<span class="star" aria-label="starred">★</span>{/if}
              {row.subject ?? "(no subject)"}
            </span>
            {#if app.searchActive && row.excerpt}
              <!-- prettier-ignore -->
              <span class="snippet excerpt">{#each splitExcerpt(row.excerpt) as piece}{#if piece.match}<mark>{piece.text}</mark>{:else}{piece.text}{/if}{/each}</span>
            {:else}
              <span class="snippet">{row.snippet}</span>
            {/if}
            {#if app.scope === "all"}<span class="account">{row.account_email}</span>{/if}
          </button>
        </li>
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
    border-bottom: 1px solid #ddd;
  }
  li.selected {
    background: #eef3fd;
  }
  .row {
    display: block;
    inline-size: 100%;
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
  .star {
    color: #d9a400;
  }
  .empty {
    color: #666;
  }
</style>

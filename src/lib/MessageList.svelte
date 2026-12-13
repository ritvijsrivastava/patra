<script lang="ts">
  import { app } from "./app.svelte";

  /** Time for today's mail, date for older mail. `ms` is milliseconds since the epoch. */
  function when(ms: number): string {
    const date = new Date(ms);
    const sameDay = date.toDateString() === new Date().toDateString();
    return sameDay
      ? date.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
      : date.toLocaleDateString();
  }
</script>

<section>
  {#if app.rows.length === 0 && !app.listLoading}
    <p class="empty">
      {#if app.summary.unsynced > 0}
        No {app.folderName} mail stored yet. Press Sync.
      {:else}
        No messages in {app.folderName}.
      {/if}
    </p>
  {:else}
    <ul class="messages">
      {#each app.rows as row (row.id)}
        <li class:unread={!row.is_read}>
          <div class="top">
            <span class="from">{row.from_name ?? row.from_addr ?? "(unknown sender)"}</span>
            <span class="date">{when(row.date)}</span>
          </div>
          <div class="subject">
            {#if row.is_starred}<span class="star" aria-label="starred">★</span>{/if}
            {row.subject ?? "(no subject)"}
          </div>
          <div class="snippet">{row.snippet}</div>
          {#if app.scope === "all"}<div class="account">{row.account_email}</div>{/if}
        </li>
      {/each}
    </ul>
    {#if app.next}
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
    padding: 0.5rem 0.2rem;
  }
  .top {
    display: flex;
    justify-content: space-between;
    gap: 1rem;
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
  .star {
    color: #d9a400;
  }
  .empty {
    color: #666;
  }
</style>

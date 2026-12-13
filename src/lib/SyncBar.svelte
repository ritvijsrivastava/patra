<script lang="ts">
  import { app } from "./app.svelte";
  import { droppedText, signInText, waitingText } from "./outbox";

  const label = $derived(
    app.scope === "all"
      ? `Sync ${app.folderName} (all accounts)`
      : `Sync ${app.folderName} (${app.inScope[0]?.email ?? ""})`,
  );

  const emailOf = (id: number) => app.accounts.find((a) => a.id === id)?.email ?? `account ${id}`;
  const asOf = (seconds: number) => new Date(seconds * 1000).toLocaleString();
</script>

<section>
  <p>
    <select
      value={app.folderId}
      onchange={(e) => app.setFolder(e.currentTarget.value)}
      disabled={app.busy !== "" || app.searchActive}
      aria-label="Folder"
    >
      {#each app.folders as folder (folder.id)}
        <option value={folder.id}>{folder.name}</option>
      {/each}
    </select>
    <button onclick={() => app.sync()} disabled={app.busy !== ""}>
      {app.busy === "sync" ? "Syncing…" : label}
    </button>
    {#if app.searchActive}
      <span class="small">Searching all mail except Spam and Trash</span>
    {/if}
  </p>

  <p class="small">
    {#if app.summary.unsynced > 0}
      {app.summary.unsynced === app.inScope.length
        ? "Not synced yet."
        : "Some accounts are not synced yet."}
    {/if}
    Stored on this device: {app.summary.stored.toLocaleString()}
    {#if app.summary.total !== null}
      of {app.summary.total.toLocaleString()} in Gmail
      {#if app.showOffline && app.summary.totalAt !== null}(as of {asOf(app.summary.totalAt)}){/if}
    {/if}
  </p>

  <div role="status" class="small outbox">
    {#if app.outboxSummary.sending}
      <p>Sending…</p>
    {:else if app.outboxSummary.waiting > 0}
      <p>
        {waitingText(app.outboxSummary.waiting)}
        <button type="button" onclick={() => app.sendNow()}>Send now</button>
      </p>
    {/if}
  </div>
  {#each app.outboxSummary.signIn as item (item.accountId)}
    <p class="small">
      {signInText(item.pending)}
      {#if app.scope === "all"}({emailOf(item.accountId)}){/if}
      <button
        type="button"
        onclick={() => app.signInAgain(item.accountId)}
        disabled={app.busy !== ""}
      >
        Sign in again
      </button>
    </p>
  {/each}
  {#if app.outboxSummary.dropped.length > 0}
    <p class="error">{droppedText(app.outboxSummary.dropped)}</p>
  {/if}

  {#if app.busy === "sync"}
    <ul class="small">
      {#each app.inScope as account (account.id)}
        {#if app.progress[account.id] !== undefined}
          <li>{account.email}: {app.progress[account.id].toLocaleString()} messages stored</li>
        {/if}
      {/each}
    </ul>
  {/if}

  {#if app.needLogin.length > 0 && app.scope === "all"}
    <p class="small">
      Skipped (sign-in needed): {app.needLogin.map((a) => a.email).join(", ")}
    </p>
  {/if}

  {#each app.reports.filter((r) => !r.ok && r.error?.kind !== "offline") as report (report.account_id)}
    <p class="error">{emailOf(report.account_id)}: {report.error?.message}</p>
  {/each}
</section>

<style>
  .small {
    font-size: 0.85rem;
  }
  .error {
    color: #b00020;
  }
  ul {
    margin: 0;
    padding-inline-start: 1.2rem;
  }
</style>

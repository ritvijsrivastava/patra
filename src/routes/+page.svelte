<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { onMount } from "svelte";

  type Folder = { id: string; name: string; synced: boolean; stored: number };
  type Status =
    | { state: "signed_out" }
    | { state: "needs_login"; email: string }
    | { state: "signed_in"; email: string; inbox_total: number; folders: Folder[] };

  let status = $state<Status | null>(null);
  let busy = $state<"" | "status" | "login" | "sync" | "logout">("");
  let error = $state("");
  let authUrl = $state("");
  let selectedId = $state("INBOX");
  /** Messages stored on this device, live while a sync runs. */
  let stored = $state<number | null>(null);

  const selected = $derived(
    status?.state === "signed_in" ? status.folders.find((f) => f.id === selectedId) : undefined,
  );

  async function run(task: typeof busy, action: () => Promise<void>) {
    busy = task;
    error = "";
    try {
      await action();
    } catch (e) {
      error = String(e);
    } finally {
      busy = "";
      authUrl = "";
      stored = null;
    }
  }

  const refresh = () =>
    run("status", async () => {
      status = await invoke<Status>("gmail_status");
    });
  const login = () =>
    run("login", async () => {
      status = await invoke<Status>("gmail_login");
    });
  const sync = () =>
    run("sync", async () => {
      const folders = await invoke<Folder[]>("gmail_sync", { folder: selectedId });
      if (status?.state === "signed_in") status.folders = folders;
    });
  const logout = () =>
    run("logout", async () => {
      await invoke("gmail_logout");
      status = { state: "signed_out" };
    });

  onMount(() => {
    refresh();
    const unlistenUrl = listen<string>("gmail-auth-url", (e) => (authUrl = e.payload));
    const unlistenSync = listen<number>("gmail-sync-progress", (e) => (stored = e.payload));
    return () => {
      unlistenUrl.then((f) => f());
      unlistenSync.then((f) => f());
    };
  });
</script>

<main>
  <h1>Patra</h1>

  <section>
    <h2>Gmail</h2>
    {#if status === null}
      <p>Checking…</p>
    {:else if status.state === "signed_in"}
      <p>Signed in as <strong>{status.email}</strong></p>
      <p>
        <select bind:value={selectedId} disabled={busy !== ""}>
          {#each status.folders as folder (folder.id)}
            <option value={folder.id}>{folder.name}</option>
          {/each}
        </select>
        <button onclick={sync} disabled={busy !== ""}>
          {busy === "sync" ? "Syncing…" : `Sync ${selected?.name ?? ""}`}
        </button>
      </p>
      {#if selected}
        <p>
          {#if !selected.synced}
            Not synced yet.
          {/if}
          Stored on this device: {selected.stored.toLocaleString()}
          {#if selected.id === "INBOX"}
            of {status.inbox_total.toLocaleString()} in Gmail
          {/if}
        </p>
      {/if}
      {#if stored !== null}<p class="small">{stored.toLocaleString()} messages stored in total</p>{/if}
      <button onclick={logout} disabled={busy !== ""}>Sign out</button>
    {:else}
      {#if status.state === "needs_login"}
        <p>Google no longer accepts the saved sign-in for {status.email}.</p>
      {/if}
      <button onclick={login} disabled={busy !== ""}>
        {busy === "login" ? "Waiting for browser…" : "Sign in with Google"}
      </button>
    {/if}
    {#if authUrl}
      <p class="small">If the browser did not open, copy this link into it:</p>
      <textarea readonly rows="4" value={authUrl}></textarea>
    {/if}
    {#if error}<p class="error">{error}</p>{/if}
  </section>
</main>

<style>
  main {
    font-family: system-ui, sans-serif;
    padding: 2rem;
    max-width: 40rem;
  }
  section {
    margin-block: 1.5rem;
  }
  p,
  textarea {
    word-break: break-word;
  }
  textarea {
    width: 100%;
    font-size: 0.75rem;
  }
  .small {
    font-size: 0.85rem;
  }
  .error {
    color: #b00020;
  }
</style>

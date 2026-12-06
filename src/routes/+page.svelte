<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { onMount } from "svelte";

  type Status =
    | { state: "signed_out" }
    | { state: "needs_login"; email: string }
    | { state: "signed_in"; email: string; messages_total: number; messages_synced: number };

  let status = $state<Status | null>(null);
  let busy = $state<"" | "status" | "login" | "sync" | "logout">("");
  let error = $state("");
  let authUrl = $state("");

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
      const stored = await invoke<number>("gmail_sync");
      if (status?.state === "signed_in") status.messages_synced = stored;
    });
  const logout = () =>
    run("logout", async () => {
      await invoke("gmail_logout");
      status = { state: "signed_out" };
    });

  onMount(() => {
    refresh();
    const unlistenUrl = listen<string>("gmail-auth-url", (e) => (authUrl = e.payload));
    const unlistenSync = listen<number>("gmail-sync-progress", (e) => {
      if (status?.state === "signed_in") status.messages_synced = e.payload;
    });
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
      <p>
        Signed in as <strong>{status.email}</strong>
        ({status.messages_total.toLocaleString()} messages)
      </p>
      <p>Stored on this device: {status.messages_synced.toLocaleString()}</p>
      <button onclick={sync} disabled={busy !== ""}>
        {busy === "sync" ? "Syncing…" : "Sync now"}
      </button>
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

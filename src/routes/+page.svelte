<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { listen } from "@tauri-apps/api/event";
  import { onMount } from "svelte";

  type Status = {
    state: "signed_out" | "signed_in" | "needs_login";
    email: string | null;
    messages_total: number | null;
  };

  let ftsResult = $state("");
  let status = $state<Status | null>(null);
  let busy = $state(false);
  let error = $state("");
  let authUrl = $state("");

  async function checkFts() {
    try {
      ftsResult = await invoke<string>("fts_check");
    } catch (e) {
      ftsResult = `ERROR: ${e}`;
    }
  }

  async function run(action: () => Promise<void>) {
    busy = true;
    error = "";
    try {
      await action();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
      authUrl = "";
    }
  }

  const refresh = () =>
    run(async () => {
      status = await invoke<Status>("gmail_status");
    });
  const login = () =>
    run(async () => {
      status = await invoke<Status>("gmail_login");
    });
  const logout = () =>
    run(async () => {
      await invoke("gmail_logout");
      status = { state: "signed_out", email: null, messages_total: null };
    });

  onMount(() => {
    refresh();
    const unlisten = listen<string>("gmail-auth-url", (e) => (authUrl = e.payload));
    return () => {
      unlisten.then((f) => f());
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
        ({status.messages_total?.toLocaleString()} messages)
      </p>
      <button onclick={logout} disabled={busy}>Sign out</button>
    {:else}
      {#if status.state === "needs_login"}
        <p>Google no longer accepts the saved sign-in for {status.email}.</p>
      {/if}
      <button onclick={login} disabled={busy}>
        {busy ? "Waiting for browser…" : "Sign in with Google"}
      </button>
    {/if}
    {#if authUrl}
      <p class="small">If the browser did not open, copy this link into it:</p>
      <textarea readonly rows="4" value={authUrl}></textarea>
    {/if}
    {#if error}<p class="error">{error}</p>{/if}
  </section>

  <section>
    <h2>SQLite check</h2>
    <button onclick={checkFts}>Run FTS5 check</button>
    <p>{ftsResult}</p>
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

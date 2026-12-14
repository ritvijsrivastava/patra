<script lang="ts">
  import { onMount } from "svelte";
  import { app } from "../lib/app.svelte";
  import AccountBar from "../lib/AccountBar.svelte";
  import Mailbox from "../lib/Mailbox.svelte";
  import OfflineBanner from "../lib/OfflineBanner.svelte";
  import SearchBox from "../lib/SearchBox.svelte";
  import SyncBar from "../lib/SyncBar.svelte";
  import UndoToast from "../lib/UndoToast.svelte";

  onMount(() => {
    // `start` is async, but onMount needs a plain cleanup function back.
    let stop = () => {};
    let cancelled = false;
    app.start().then((cleanup) => {
      if (cancelled) cleanup();
      else stop = cleanup;
    });
    return () => {
      cancelled = true;
      stop();
    };
  });
</script>

<main>
  <h1>Patra</h1>

  <OfflineBanner />

  {#if !app.ready}
    <p>Loading…</p>
  {:else if app.accounts.length === 0}
    <section>
      <h2>Gmail</h2>
      <p>No account yet.</p>
      <button onclick={() => app.addAccount()} disabled={app.busy !== ""}>
        {app.busy === "login" ? "Waiting for browser…" : "Sign in with Google"}
      </button>
    </section>
  {:else}
    <AccountBar />
    <SyncBar />
    <SearchBox />
    <Mailbox />
  {/if}

  {#if app.authUrl}
    <p class="small">If the browser did not open, copy this link into it:</p>
    <textarea readonly rows="4" value={app.authUrl}></textarea>
  {/if}
  {#if app.error}<p class="error">{app.error.message}</p>{/if}
</main>

<UndoToast />

<style>
  main {
    font-family: system-ui, sans-serif;
    padding: 2rem;
    max-width: 90rem;
  }
  textarea {
    width: 100%;
    font-size: 0.75rem;
    word-break: break-word;
  }
  .small {
    font-size: 0.85rem;
  }
  .error {
    color: #b00020;
    word-break: break-word;
  }
</style>

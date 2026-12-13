<script lang="ts">
  import { app } from "./app.svelte";
</script>

{#if app.showOffline}
  <div class="offline" role="status">
    <strong>You're offline.</strong>
    Mail stored on this device is still available. Syncing and signing in need an internet connection.
    <button onclick={() => app.refreshAll()} disabled={app.busy !== ""}>Try again</button>
  </div>
{/if}

<style>
  .offline {
    background: #fff4d6;
    border: 1px solid #e0b64a;
    color: #4a3a00;
    border-radius: 6px;
    padding: 0.6rem 0.8rem;
    margin-block: 1rem;
  }
  button {
    margin-inline-start: 0.5rem;
  }
</style>

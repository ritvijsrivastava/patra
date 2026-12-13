<script lang="ts">
  import { app } from "./app.svelte";

  /** The account the user is about to sign out. Needs a second click to confirm. */
  let confirming = $state<number | null>(null);
</script>

<nav aria-label="Accounts">
  <div class="tabs">
    <button
      class:active={app.scope === "all"}
      aria-pressed={app.scope === "all"}
      onclick={() => app.setScope("all")}
    >
      All accounts
    </button>
    {#each app.accounts as account (account.id)}
      <button
        class:active={app.scope === account.id}
        aria-pressed={app.scope === account.id}
        onclick={() => app.setScope(account.id)}
      >
        {account.email}
        {#if account.auth === "needs_login"}<span class="badge">sign in needed</span>{/if}
      </button>
    {/each}
    <button class="add" onclick={() => app.addAccount()} disabled={app.busy !== ""}>
      {app.busy === "login" ? "Waiting for browser…" : "+ Add account"}
    </button>
  </div>

  {#each app.inScope as account (account.id)}
    {#if account.auth === "needs_login"}
      <p class="note">
        Google no longer accepts the saved sign-in for <strong>{account.email}</strong>. Its stored
        mail is still shown.
        <button onclick={() => app.signInAgain(account.id)} disabled={app.busy !== ""}>
          {app.busy === "login" ? "Waiting for browser…" : "Sign in again"}
        </button>
      </p>
    {:else if account.auth === "keystore_unavailable"}
      <p class="note">
        The system keystore cannot be read for <strong>{account.email}</strong>. Stored mail is
        still shown, but syncing will fail.
      </p>
    {/if}
  {/each}

  {#if app.scope !== "all"}
    {#each app.inScope as account (account.id)}
      <p class="small">
        {#if confirming === account.id}
          Sign out <strong>{account.email}</strong> and delete its mail from this device?
          <button
            onclick={() => {
              confirming = null;
              void app.removeAccount(account.id);
            }}
            disabled={app.busy !== ""}
          >
            Yes, sign out
          </button>
          <button onclick={() => (confirming = null)}>Cancel</button>
        {:else}
          <button onclick={() => (confirming = account.id)} disabled={app.busy !== ""}>
            Sign out {account.email}
          </button>
        {/if}
      </p>
    {/each}
  {/if}
</nav>

<style>
  .tabs {
    display: flex;
    flex-wrap: wrap;
    gap: 0.4rem;
  }
  .tabs button.active {
    font-weight: 600;
    outline: 2px solid #3b6fd4;
  }
  .badge {
    font-size: 0.7rem;
    background: #fde7e9;
    color: #b00020;
    border-radius: 4px;
    padding: 0 0.3rem;
    margin-inline-start: 0.25rem;
  }
  .note {
    background: #fde7e9;
    border-radius: 6px;
    padding: 0.5rem 0.7rem;
    font-size: 0.9rem;
  }
  .small {
    font-size: 0.85rem;
  }
</style>

<script lang="ts">
  import { buttonsFor } from "./actions";
  import { app } from "./app.svelte";
  import { saveAllLabel, savedText, showSaveAll } from "./attachments";
  import { formatSize } from "./format";
  import { buildDocument, parseLinkMessage } from "./messageDocument";
  import PlainText from "./PlainText.svelte";

  let frame = $state<HTMLIFrameElement>();

  const view = $derived(app.current);
  /** The actions that fit the folders the open message is in. */
  const buttons = $derived(view ? buttonsFor(view.folders, view.header) : []);
  /** The page inside the iframe. Rebuilt when the message or the images choice changes. */
  const srcdoc = $derived(view?.body.html ? buildDocument(view.body.html, app.loadImages) : "");

  /** The iframe page reports a clicked link. Only the iframe's own window is believed. */
  function onmessage(event: MessageEvent) {
    if (!frame || event.source !== frame.contentWindow) return;
    const url = parseLinkMessage(event.data);
    if (url) void app.openLink(url);
  }

  function senderOf(header: { from_name: string | null; from_addr: string | null }): string {
    const { from_name: name, from_addr: address } = header;
    if (name && address) return `${name} <${address}>`;
    return name ?? address ?? "(unknown sender)";
  }

  /** Why the message cannot be shown, in words that say what to do. */
  function problemText(error: { kind: string; message: string }): string {
    if (error.kind === "offline") {
      return "This message has not been opened on this device yet, so it needs an internet connection. Open it once while online to read it offline.";
    }
    if (error.kind === "needs_login") {
      return "Sign in again to read this message. Messages you opened before stay available.";
    }
    return error.message;
  }
</script>

<svelte:window {onmessage} />

<div class="reader">
  <button type="button" class="back" onclick={() => app.closeMessage()}>← Back to list</button>

  {#if app.selectedId === null}
    <p class="empty">Select a message to read it.</p>
  {:else if app.messageLoading}
    <p class="empty" aria-busy="true">Loading message…</p>
  {:else if app.messageError}
    <div class="problem" role="alert">
      <p>{problemText(app.messageError)}</p>
      <button type="button" onclick={() => app.openMessage(app.selectedId!)}>Try again</button>
    </div>
  {:else if view}
    <article class="message" aria-labelledby="message-subject">
      <header>
        <h2 id="message-subject">{view.header.subject ?? "(no subject)"}</h2>
        <dl class="meta">
          <dt>From</dt>
          <dd>{senderOf(view.header)}</dd>
          {#if view.header.to_addrs}
            <dt>To</dt>
            <dd>{view.header.to_addrs}</dd>
          {/if}
          {#if view.header.cc_addrs}
            <dt>Cc</dt>
            <dd>{view.header.cc_addrs}</dd>
          {/if}
          <dt>Date</dt>
          <dd>
            <time datetime={new Date(view.header.date).toISOString()}>
              {new Date(view.header.date).toLocaleString()}
            </time>
          </dd>
          {#if app.scope === "all"}
            <dt>Account</dt>
            <dd>{view.header.account_email}</dd>
          {/if}
        </dl>
      </header>

      {#if buttons.length > 0}
        <div class="actions" role="toolbar" aria-label="Message actions">
          {#each buttons as button (button.action)}
            <button type="button" onclick={() => app.act(view.header.id, button.action)}>
              {button.label}
            </button>
          {/each}
        </div>
      {/if}

      {#if view.body.attachments.length > 0}
        <div class="attachments-head">
          <h3 class="attachments-title">Attachments</h3>
          {#if showSaveAll(view.body.attachments)}
            <button
              type="button"
              onclick={() => app.saveAllAttachments()}
              disabled={app.saveAllState?.kind === "saving"}
            >
              {app.saveAllState?.kind === "saving"
                ? "Saving…"
                : saveAllLabel(view.body.attachments)}
            </button>
          {/if}
        </div>
        <div class="save-all-status" role="status">
          {#if app.saveAllState?.kind === "done"}
            {app.saveAllState.text}
            {#if app.saveAllState.folder}
              {@const folder = app.saveAllState.folder}
              <span class="where">{folder}</span>
              <button type="button" onclick={() => app.showFolder(folder)}>Show folder</button>
            {/if}
          {:else if app.saveAllState?.kind === "failed"}
            <span class="failed">{app.saveAllState.message}</span>
          {/if}
        </div>
        <ul class="attachments">
          {#each view.body.attachments as file (file.id)}
            {@const save = app.saves[file.id]}
            <li>
              <span class="file-name">{file.filename}</span>
              <span class="size">{formatSize(file.size)}{file.is_inline ? ", inline" : ""}</span>
              <button
                type="button"
                aria-label={`Save ${file.filename}`}
                onclick={() => app.saveAttachment(file.id)}
                disabled={save?.kind === "saving"}
              >
                {save?.kind === "saving" ? "Saving…" : "Save"}
              </button>
              <span class="save-status" role="status">
                {#if save?.kind === "saved"}
                  {savedText(save.file)}
                  <button type="button" onclick={() => app.showFolder(save.file.path)}>
                    Show folder
                  </button>
                {:else if save?.kind === "failed"}
                  <span class="failed">{save.message}</span>
                {/if}
              </span>
            </li>
          {/each}
        </ul>
      {/if}

      {#if view.body.html && view.body.had_remote_content}
        <div class="images">
          {#if app.loadImages}
            <p>Images loaded. The sender can see that you opened this message.</p>
          {:else}
            <p>
              Remote images are blocked.
              {#if app.showOffline}
                Images need a connection.
              {:else}
                Loading them tells the sender you opened this message.
              {/if}
            </p>
            <button
              type="button"
              onclick={() => (app.loadImages = true)}
              disabled={app.showOffline}
            >
              Load images
            </button>
          {/if}
        </div>
      {/if}

      {#if view.body.html}
        <iframe
          bind:this={frame}
          title="Message body"
          sandbox="allow-scripts"
          referrerpolicy="no-referrer"
          {srcdoc}
        ></iframe>
      {:else if view.body.text}
        <PlainText text={view.body.text} />
      {:else}
        <p class="empty">This message has no readable text.</p>
        {#if view.header.snippet}<p class="snippet">{view.header.snippet}</p>{/if}
      {/if}

      {#if view.body.truncated}
        <p class="note">This message is very large or complex, so part of it is not shown.</p>
      {/if}
    </article>
  {/if}
</div>

<style>
  .reader {
    display: flex;
    flex-direction: column;
    gap: 0.75rem;
    block-size: 80dvh;
    min-block-size: 20rem;
    border: 1px solid #ddd;
    border-radius: 6px;
    padding: 0.75rem;
  }
  .message {
    display: flex;
    flex-direction: column;
    gap: 0.5rem;
    flex: 1;
    min-block-size: 0;
  }
  .back {
    align-self: flex-start;
    min-block-size: 2rem;
  }
  h2 {
    margin: 0 0 0.25rem;
    font-size: 1.15rem;
    overflow-wrap: anywhere;
  }
  .meta {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: 0.1rem 0.75rem;
    margin: 0;
    font-size: 0.85rem;
  }
  .meta dt {
    color: #666;
  }
  .meta dd {
    margin: 0;
    overflow-wrap: anywhere;
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 0.4rem;
  }
  .actions button {
    min-block-size: 2rem;
  }
  .attachments-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.5rem;
  }
  .attachments-title {
    margin: 0;
    font-size: 0.9rem;
  }
  .attachments {
    margin: 0;
    padding-inline-start: 1.2rem;
    font-size: 0.85rem;
  }
  .attachments li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.25rem 0.4rem;
    margin-block-end: 0.25rem;
  }
  .attachments button,
  .save-all-status button,
  .attachments-head button {
    min-block-size: 1.75rem;
  }
  .file-name {
    overflow-wrap: anywhere;
  }
  .save-all-status,
  .save-status {
    font-size: 0.8rem;
  }
  .save-all-status:empty {
    display: none;
  }
  .where {
    color: #555;
    overflow-wrap: anywhere;
  }
  .failed {
    color: #b00020;
  }
  .size {
    color: #666;
    margin-inline-start: 0.4rem;
  }
  .images {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.5rem;
    background: #fff4d6;
    border: 1px solid #e0b64a;
    color: #4a3a00;
    border-radius: 6px;
    padding: 0.4rem 0.6rem;
    font-size: 0.85rem;
  }
  .images p {
    margin: 0;
  }
  iframe {
    flex: 1;
    min-block-size: 12rem;
    inline-size: 100%;
    border: 1px solid #ddd;
    background: #fff;
  }
  .problem {
    background: #fdecea;
    border: 1px solid #e3a8a0;
    color: #6a1b12;
    border-radius: 6px;
    padding: 0.6rem 0.8rem;
  }
  .problem p {
    margin: 0 0 0.5rem;
  }
  .empty,
  .note,
  .snippet {
    color: #666;
    margin: 0;
  }
  .note {
    font-size: 0.85rem;
  }

  /* Two panes side by side: the Back button is not needed. */
  @container (inline-size >= 56rem) {
    .back {
      display: none;
    }
  }
</style>

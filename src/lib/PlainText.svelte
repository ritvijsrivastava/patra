<script lang="ts">
  import { app } from "./app.svelte";
  import { linkify } from "./linkify";

  let { text }: { text: string } = $props();

  const segments = $derived(linkify(text));

  /** A click opens the link in the system browser. The app page itself must never navigate. */
  function open(event: MouseEvent, url: string) {
    event.preventDefault();
    void app.openLink(url);
  }
</script>

<!-- prettier-ignore -->
<pre class="text">{#each segments as part}{#if part.url}<a href={part.url} rel="noopener noreferrer" onclick={(e) => open(e, part.url!)} onauxclick={(e) => open(e, part.url!)}>{part.text}</a>{:else}{part.text}{/if}{/each}</pre>

<style>
  .text {
    flex: 1;
    min-block-size: 0;
    overflow: auto;
    margin: 0;
    font: inherit;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  a {
    color: #0b57d0;
  }
</style>

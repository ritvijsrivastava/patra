<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";

  let result = $state("");

  async function check() {
    try {
      result = await invoke<string>("fts_check");
    } catch (e) {
      result = `ERROR: ${e}`;
    }
  }
</script>

<main>
  <h1>Patra: phase 0</h1>
  <button onclick={check}>Run FTS5 check</button>
  <p>{result}</p>
</main>

<style>
  main {
    font-family: system-ui, sans-serif;
    padding: 2rem;
  }
  p {
    word-break: break-word;
  }
</style>

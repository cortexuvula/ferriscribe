<script lang="ts">
  import AiRemoteSection from './AiRemoteSection.svelte';
</script>

<section class="settings-section">
  <h3 class="section-title">AI Models</h3>
  <AiRemoteSection />
</section>

<style>
  .settings-section :global(.form-hint),
  .settings-section :global(.subsection-hint) {
    color: var(--text-secondary);
  }
</style>

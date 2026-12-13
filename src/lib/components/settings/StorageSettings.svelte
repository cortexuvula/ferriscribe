<script lang="ts">
  import Backup from './Backup.svelte';
  import RecordingStorage from './sections/RecordingStorage.svelte';
  import RecordingRetention from './sections/RecordingRetention.svelte';
  import DatabaseSecurity from './sections/DatabaseSecurity.svelte';
</script>

<section class="settings-section settings-composition">
  <h3 class="section-title">Backups &amp; Storage</h3>
  <Backup />
  <div class="section-divider"></div>
  <RecordingStorage />
  <DatabaseSecurity />
  <RecordingRetention />
</section>

<style>
  .section-divider {
    border-top: 1px solid var(--border);
    margin: 20px 0 16px;
  }
</style>

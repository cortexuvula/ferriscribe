<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { settings } from '../../../stores/settings.svelte';
  import { syncConditionChips } from '../../../api/conditions';

  type Props = {
    visible: boolean;
  };
  let { visible }: Props = $props();

  async function onChange(e: Event) {
    const target = e.target as HTMLInputElement;
    const checked = target.checked;
    try {
      // Await persistence so SQLite commits `sync_condition_chips` before the
      // backend checks it inside `sync_condition_chips`.
      await settings.updateField('sync_condition_chips', checked);
    } catch (err) {
      target.checked = !checked;
      console.error('Failed to update condition chip sync setting:', err);
      return;
    }
    if (checked) {
      try {
        await syncConditionChips();
      } catch (err) {
        console.error('Initial condition chip sync failed:', err);
      }
      try {
        await invoke('subscribe_condition_chips');
      } catch (err) {
        console.error('Failed to subscribe to condition chip events:', err);
      }
    } else {
      try {
        await invoke('subscribe_condition_chips');
      } catch (err) {
        console.error('Failed to unsubscribe from condition chip events:', err);
      }
    }
  }
</script>

{#if visible}
  <label class="form-row" style="margin-top: 1rem;">
    <input
      type="checkbox"
      checked={settings.state.sync_condition_chips ?? false}
      onchange={onChange}
    />
    <span>
      Sync known condition chips with the server
      <p class="hint">
        When enabled, your condition chip presets sync two-way between this
        machine and the server. Other clients' changes appear on reconnect.
        Off by default — each machine keeps its own list.
      </p>
    </span>
  </label>
{/if}

<style>
  .form-row { display: flex; gap: 10px; align-items: flex-start; }
  .hint { color: var(--text-secondary); font-size: 0.8rem; margin: 4px 0 0 0; }
</style>

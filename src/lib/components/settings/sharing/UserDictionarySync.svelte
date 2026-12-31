<script lang="ts">
  import { settings } from '../../../stores/settings.svelte';
  import {
    syncUserDictionary,
    subscribeUserDictionary,
  } from '../../../api/userDictionary';
  import { toasts } from '../../../stores/toasts.svelte';
  import { formatError } from '../../../types/errors';

  type Props = {
    visible: boolean;
  };
  let { visible }: Props = $props();

  async function onChange(e: Event) {
    const target = e.target as HTMLInputElement;
    const checked = target.checked;
    if (checked) {
      try {
        // Persist opt-in FIRST so backend `paired_dict_target()` sees
        // `config.sync_user_dictionary === true` before initial sync and SSE subscribe.
        await settings.updateField('sync_user_dictionary', true);
        await syncUserDictionary();
        await subscribeUserDictionary();
      } catch (err) {
        target.checked = false;
        if (settings.state.sync_user_dictionary) {
          await settings.updateField('sync_user_dictionary', false).catch(() => {});
        }
        await subscribeUserDictionary().catch(() => {});
        console.error('Failed to enable user dictionary sync:', err);
        toasts.error(
          `Could not enable user dictionary sync: ${formatError(err)}`,
        );
      }
    } else {
      try {
        await settings.updateField('sync_user_dictionary', false);
        await subscribeUserDictionary().catch(() => {});
      } catch (err) {
        target.checked = true;
        console.error('Failed to disable user dictionary sync:', err);
        toasts.error(
          `Could not disable user dictionary sync: ${formatError(err)}`,
        );
      }
    }
  }
</script>

{#if visible}
  <label class="form-row" style="margin-top: 1rem;">
    <input
      type="checkbox"
      checked={settings.state.sync_user_dictionary ?? false}
      onchange={onChange}
    />
    <span>
      Sync custom spellcheck dictionary with the server
      <p class="hint">
        When enabled, words added to or removed from your custom dictionary sync
        two-way between this machine and the server in real time. Off by default
        — each machine keeps its own dictionary.
      </p>
    </span>
  </label>
{/if}

<style>
  .form-row { display: flex; gap: 10px; align-items: flex-start; }
  .hint { color: var(--text-secondary); font-size: 0.8rem; margin: 4px 0 0 0; }
</style>

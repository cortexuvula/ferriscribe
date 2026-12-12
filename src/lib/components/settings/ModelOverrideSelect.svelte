<script lang="ts">
  /**
   * A per-feature model-override select ("(use generation model)" sentinel
   * + the active provider's models). Backed by the settings store: the
   * chosen id persists to `field`, the sentinel persists as null.
   */
  import { settings } from '../../stores/settings.svelte';
  import type { FeatureModelField } from '../../utils/modelOverrides';
  import Callout from './Callout.svelte';

  let {
    id,
    label,
    field,
    hint,
    models,
    sentinelLabel = '(use generation model)',
    unavailableWarning = '',
  }: {
    /** DOM id — the <label for> target (must be unique in the pane). */
    id: string;
    label: string;
    field: FeatureModelField;
    /** Explanatory copy under the select. */
    hint: string;
    models: Array<{ id: string; name: string }>;
    /** Label for the empty-value (`null`) inherit sentinel option. */
    sentinelLabel?: string;
    /** Optional warning shown when the saved model is no longer offered. */
    unavailableWarning?: string;
  } = $props();

  const currentValue = $derived(settings.state[field] ?? '');
  const missingSavedOption = $derived(
    currentValue !== '' && models.length > 0 && !models.some((m) => m.id === currentValue),
  );

  async function handleChange(e: Event) {
    const val = (e.currentTarget as HTMLSelectElement).value;
    try { await settings.updateField(field, val || null); }
    catch { /* SettingsContent shows saveError; value follows rollback. */ }
  }
</script>

<div class="form-group">
  <label for={id} class="form-label">{label}</label>
  <div class="model-select-row">
    <select id={id} value={currentValue} onchange={handleChange}>
      <option value="">{sentinelLabel}</option>
      {#if missingSavedOption}
        <option value={currentValue} disabled>{currentValue} (unavailable)</option>
      {/if}
      {#each models as m (m.id)}
        <option value={m.id}>{m.name}</option>
      {/each}
    </select>
  </div>
  <p class="form-hint">{hint}</p>
  {#if unavailableWarning}
    <Callout kind="warning">{unavailableWarning}</Callout>
  {/if}
</div>

<!-- Scoped copies of the Models.svelte select styles this markup used to
     live under — Svelte scopes per component, so sharing isn't possible
     without going global. Keep them in sync with Models.svelte. -->
<style>
  .model-select-row {
    display: flex;
    gap: 8px;
    align-items: center;
  }

  .model-select-row select {
    flex: 1;
  }

  .form-hint {
    font-size: 11px;
    color: var(--text-secondary);
    margin: 4px 0 0;
    line-height: 1.5;
  }
</style>

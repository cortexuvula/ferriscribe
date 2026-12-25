<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { listen } from '@tauri-apps/api/event';
  import { invoke } from '@tauri-apps/api/core';
  import {
    addConditionChip,
    listConditionChips,
    removeConditionChip,
    incrementConditionChipUse,
  } from '../api/conditions';
  import type { ConditionChip } from '../api/conditions';
  import { settings } from '../stores/settings.svelte';
  import { toasts } from '../stores/toasts.svelte';

  let {
    onAdd,
    selectedConditions = '',
    onRemove = () => {},
  }: {
    onAdd: (condition: string) => void;
    /** Contents of the "Known conditions" textarea. A chip is rendered as
     *  active (✓ + filled style) when its text exactly matches a line here
     *  (case-insensitive, trimmed), and clicking it then removes that line
     *  via `onRemove` instead of adding it. Empty by default → no chip is
     *  active, preserving the original add-only behavior for callers that
     *  don't opt in. */
    selectedConditions?: string;
    onRemove?: (condition: string) => void;
  } = $props();

  // Active-set derivation: one pass over the textarea lines, lowercased +
  // trimmed, into a Set for O(1) chip lookups. Recomputed reactively as the
  // textarea changes (Svelte 5 runes re-run on `selectedConditions` reads).
  const activeSet = $derived(
    new Set(
      selectedConditions
        .split('\n')
        .map((l) => l.trim().toLowerCase())
        .filter((l) => l.length > 0),
    ),
  );

  // Collapsible tray: show only the first COLLAPSED_COUNT chips until the
  // user expands. Chips are ordered by use_count descending (most-used first)
  // by the backend, so the collapsed view surfaces the most relevant chips.
  // Chips hidden behind the fold are still represented by their line in the
  // textarea below, so no selected state is silently lost.
  const COLLAPSED_COUNT = 8;
  let expanded = $state(false);

  // The default list shown while the backend list is loading or when it's
  // empty (fresh install / backend default). Once the backend returns a
  // non-empty list, those values take precedence.
  const DEFAULT_CONDITIONS = [
    'Hypertension',
    'Type 2 diabetes',
    'Hyperlipidemia',
    'Asthma',
    'COPD',
    'Hypothyroidism',
    'Atrial fibrillation',
    'Coronary artery disease',
    'CKD (chronic kidney disease)',
    'GERD',
    'Anxiety',
    'Depression',
    'Osteoarthritis',
    'Obesity',
    'Sleep apnea',
  ];

  // Build default chip objects for display fallback (when not loaded or empty).
  const DEFAULT_CHIPS: ConditionChip[] = DEFAULT_CONDITIONS.map((text, i) => ({
    id: '',
    text,
    updated_at: '',
    deleted_at: null,
    sort_order: i,
    use_count: 0,
  }));

  let chips = $state<ConditionChip[]>([]);
  let loaded = $state(false);
  let adding = $state(false);
  let newCondition = $state('');

  // Display defaults until the backend list loads (or if it's empty).
  let displayChips = $derived(loaded && chips.length > 0 ? chips : DEFAULT_CHIPS);

  // Chips actually rendered given the collapsed/expanded state. When
  // collapsed, only the first COLLAPSED_COUNT show; the rest reveal on expand.
  let visibleChips = $derived(
    expanded || displayChips.length <= COLLAPSED_COUNT
      ? displayChips
      : displayChips.slice(0, COLLAPSED_COUNT),
  );
  let hiddenCount = $derived(
    displayChips.length > COLLAPSED_COUNT ? displayChips.length - COLLAPSED_COUNT : 0,
  );

  // Poll handle for periodic chip refresh (cleared on destroy).
  let pollHandle: ReturnType<typeof setInterval> | null = null;

  // Unsubscribe function for the SSE event listener (set up in onMount,
  // invoked in onDestroy). Null until the listener attaches or if it failed.
  let unlistenSSE: (() => void) | null = null;

  // Tracks whether the user made a local mutation (add/remove/increment)
  // within the last 5s. If the 30s poll detects a remote change while
  // dirtySince is set, we surface a toast instead of silently clobbering
  // their edit.
  let dirtySince = $state<number | null>(null);
  let dirtyTimer: ReturnType<typeof setTimeout> | null = null;

  function markDirty() {
    dirtySince = Date.now();
    if (dirtyTimer) clearTimeout(dirtyTimer);
    dirtyTimer = setTimeout(() => { dirtySince = null; }, 5000);
  }

  onDestroy(() => {
    disposed = true;
    chipSeq += 1;
    if (pollHandle) clearInterval(pollHandle);
    if (dirtyTimer) clearTimeout(dirtyTimer);
    if (unlistenSSE) unlistenSSE();
  });

  // Race guard: this component mounts on the Record/Generate tabs — a fast
  // tab switch can unmount it before the async onMount's listen() resolves.
  // A late resolution unregisters itself instead of leaking.
  let disposed = false;
  // Monotonic sequence token shared across refreshes and local mutations so
  // an older slow refresh can never overwrite a newer local mutation or fire
  // a false "updated from another machine" toast.
  let chipSeq = 0;

  onMount(async () => {
    await refreshChips();
    if (disposed) return;

    // Listen for SSE push notifications (realtime sync). When the office
    // server broadcasts a chip change, the backend emits
    // `condition-chips-changed` and we refresh immediately instead of waiting
    // for the 30s poll.
    try {
      const un = await listen('condition-chips-changed', () => {
        if (!disposed) void refreshChips();
      });
      if (disposed) {
        un();
        return;
      }
      unlistenSSE = un;
      // Start the SSE subscription on the backend (long-lived task). Safe to
      // call when not paired — the command returns immediately in that case.
      await invoke('subscribe_condition_chips');
    } catch (e) {
      if (!disposed) {
        console.error('Failed to start chip sync subscription:', e);
      }
    }
  });

  // Only poll when sync is enabled — avoids pointless DB reads for users
  // who haven't opted into chip sync (the default).
  $effect(() => {
    if (settings.state.sync_condition_chips) {
      const handle = setInterval(() => {
        void refreshChips();
      }, 30_000);
      pollHandle = handle;
      return () => {
        clearInterval(handle);
        if (pollHandle === handle) pollHandle = null;
      };
    }
  });

  async function refreshChips() {
    if (disposed) return;
    const seq = ++chipSeq;
    try {
      const result = await listConditionChips();
      if (disposed || seq !== chipSeq) return;
      // Only update if the list actually changed (avoid unnecessary re-renders).
      // We compare id + use_count (use_count drives ordering, so a count
      // change means the display order may have shifted).
      if (
        result.length !== chips.length ||
        result.some((c, i) => c.id !== chips[i]?.id || c.use_count !== chips[i]?.use_count)
      ) {
        // If the user made a local change within the last 5s, the poll is
        // about to clobber it — surface a toast instead of silently
        // overwriting their edit.
        if (dirtySince !== null) {
          toasts.add({
            message: 'Condition chips updated from another machine',
            type: 'success',
            autoDismiss: true,
          });
        }
        chips = result;
      }
    } catch (e) {
      if (disposed || seq !== chipSeq) return;
      console.error('Failed to load condition chips:', e);
    }
    if (!disposed && seq === chipSeq) {
      loaded = true;
    }
  }

  async function addNewCondition() {
    const trimmed = newCondition.trim();
    if (!trimmed) return;
    // Dedup check (case-insensitive).
    if (displayChips.some((c) => c.text.toLowerCase() === trimmed.toLowerCase())) {
      newCondition = '';
      adding = false;
      return;
    }
    const seq = ++chipSeq;
    try {
      markDirty();
      const updated = await addConditionChip(trimmed);
      if (!disposed && seq === chipSeq) {
        chips = updated;
        loaded = true;
      }
    } catch (e) {
      if (!disposed) {
        console.error('Failed to add condition chip:', e);
      }
    }
    if (!disposed) {
      newCondition = '';
      adding = false;
    }
  }

  async function removeCondition(conditionText: string) {
    const seq = ++chipSeq;
    try {
      markDirty();
      const updated = await removeConditionChip(conditionText);
      if (!disposed && seq === chipSeq) {
        chips = updated;
        loaded = true;
      }
    } catch (e) {
      if (!disposed) {
        console.error('Failed to remove condition chip:', e);
      }
    }
  }

  // Record that a chip was used (added to a note): bump its use_count on the
  // backend. The returned list is already reordered by frequency, so assigning
  // it to `chips` updates the tray order live. Fire-and-forget on the click
  // path so the add UX stays snappy; markDirty so the poll/SSE won't clobber
  // the fresh order. Sync reconciles counts across machines via MAX merge.
  //
  // INVARIANT: `use_count` is a ranking signal, NOT an exact audit. A rapid
  // double-click can lose one increment to read-modify-write interleaving
  // (two round-trips race on the same row). This is acceptable for ordering
  // purposes — never couple the correctness of `onAdd` to this count; `onAdd`
  // runs first, synchronously, so the condition always lands in the textarea
  // even if this call fails or undercounts.
  async function recordUse(conditionText: string) {
    const seq = ++chipSeq;
    try {
      markDirty();
      const updated = await incrementConditionChipUse(conditionText);
      if (!disposed && seq === chipSeq) {
        chips = updated;
        loaded = true;
      }
    } catch (e) {
      if (!disposed) {
        console.error('Failed to increment condition chip use:', e);
      }
    }
  }

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === 'Enter') {
      e.preventDefault();
      addNewCondition();
    } else if (e.key === 'Escape') {
      adding = false;
      newCondition = '';
    }
  }
</script>

<div class="condition-chips" role="group" aria-label="Common conditions quick-add">
  {#each visibleChips as chip (chip.text)}
    {@const active = activeSet.has(chip.text.toLowerCase())}
    <div class="condition-chip-wrapper" class:selected={active} role="listitem">
      <button
        class="condition-chip"
        type="button"
        onclick={() => {
          if (active) onRemove(chip.text);
          else { onAdd(chip.text); recordUse(chip.text); }
        }}
        title={active ? `Remove "${chip.text}" from the list` : `Add "${chip.text}" to the list`}
        aria-pressed={active}
      >
        {#if active}<span class="chip-check" aria-hidden="true">✓</span>{/if}
        {chip.text}
      </button>
      <button
        class="chip-remove"
        type="button"
        onclick={() => removeCondition(chip.text)}
        title={`Remove "${chip.text}" preset`}
        aria-label="Remove {chip.text} preset"
      >
        ×
      </button>
    </div>
  {/each}
  {#if displayChips.length > COLLAPSED_COUNT}
    {#if expanded}
      <button
        class="chip-toggle"
        type="button"
        onclick={() => (expanded = false)}
        title="Show fewer condition chips"
      >
        Show less
      </button>
    {:else}
      <button
        class="chip-toggle"
        type="button"
        onclick={() => (expanded = true)}
        title="Show all condition chips"
      >
        +{hiddenCount} more
      </button>
    {/if}
  {/if}
  {#if adding}
    <input
      class="chip-input"
      type="text"
      bind:value={newCondition}
      onkeydown={handleKeydown}
      onblur={addNewCondition}
      placeholder="Condition name…"
      maxlength="60"
    />
  {:else}
    <button
      class="chip-add"
      type="button"
      onclick={() => { adding = true; newCondition = ''; }}
      title="Add a new condition chip"
    >
      +
    </button>
  {/if}
</div>

<style>
  .condition-chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-bottom: 6px;
    /* Guarantee the chip row can wrap fully without being clipped by a
       flex parent that has a fixed/min width. */
    width: 100%;
    box-sizing: border-box;
  }

  /* The pill background lives on the wrapper so the chip always looks like a
     complete capsule — even when the remove button's × is hidden. Previously
     the background was split across two buttons and the invisible remove
     button left a flat-edged gap, making every chip look "cut off". */
  .condition-chip-wrapper {
    display: inline-flex;
    align-items: center;
    max-width: 100%;
    border-radius: 12px;
    background-color: var(--success-bg);
    border: 1px solid color-mix(in srgb, var(--success) 30%, transparent);
    overflow: hidden;
    user-select: none;
    -webkit-user-select: none;
  }

  .condition-chip-wrapper:hover {
    background-color: color-mix(in srgb, var(--success) 18%, transparent);
    border-color: color-mix(in srgb, var(--success) 45%, transparent);
  }

  /* Selected (active) state: the condition is already in the list, so the
     chip fills solid green with a ✓ to make "it worked" obvious at the
     point of click — no need to scroll down to the textarea to confirm. */
  .condition-chip-wrapper.selected {
    background-color: var(--success-solid);
    border-color: var(--success-solid);
  }

  .condition-chip-wrapper.selected .condition-chip,
  .condition-chip-wrapper.selected .chip-remove,
  .condition-chip-wrapper.selected .chip-check {
    /* --text-inverse is #fff on light, #1a1b1e on dark — correct legible
       text color against the filled --success-solid background in both themes. */
    color: var(--text-inverse);
  }

  .condition-chip-wrapper.selected:hover {
    background-color: var(--success-solid-hover);
  }

  /* The ✓ that prefixes an active chip's label. Sits tightly before the
     text with a tiny right gap so it reads as a checkmark, not a bullet. */
  .chip-check {
    margin-right: 3px;
    font-weight: 700;
  }

  .condition-chip {
    /* Label fills the available width so long condition names wrap/truncate
       cleanly instead of pushing the × off the edge of the sidebar. */
    min-width: 0;
    padding: 4px 8px;
    font-size: 12px;
    font-weight: 500;
    line-height: 1.4;
    color: var(--success-text);
    background: none;
    border: none;
    cursor: pointer;
    transition: color 0.15s ease;
  }

  /* The × is the only thing that fades — the pill itself stays intact. It
    starts faintly visible so the chip reads as removable even without hover. */
  .chip-remove {
    flex: 0 0 auto;
    padding: 4px 7px 4px 4px;
    font-size: 13px;
    line-height: 1;
    color: var(--success-text);
    background: none;
    border: none;
    cursor: pointer;
    opacity: 0.65;
    transition: opacity 0.15s ease, color 0.15s ease;
  }

  .condition-chip-wrapper:hover .chip-remove {
    opacity: 1;
  }

  .chip-remove:hover {
    color: var(--danger-text);
  }

  .chip-add {
    padding: 3px 12px;
    font-size: 14px;
    font-weight: 600;
    color: var(--text-secondary);
    background: none;
    border: 1px dashed var(--border);
    border-radius: 12px;
    cursor: pointer;
    transition: color 0.15s ease, border-color 0.15s ease;
  }

  .chip-add:hover {
    color: var(--success-text);
    border-color: var(--success);
  }

  /* "+N more" / "Show less" toggle for the collapsible tray. Visually
     consistent with the chips (same radius/height) but muted so it reads as
     an affordance, not a condition. */
  .chip-toggle {
    padding: 4px 10px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
    background: none;
    border: 1px dashed var(--border);
    border-radius: 12px;
    cursor: pointer;
    transition: color 0.15s ease, border-color 0.15s ease;
  }

  .chip-toggle:hover {
    color: var(--accent-solid);
    border-color: var(--accent);
  }

  .chip-input {
    padding: 4px 9px;
    font-size: 12px;
    color: var(--text-primary);
    background-color: var(--bg-primary, #1a1a1a);
    border: 1px solid var(--success, #22c55e);
    border-radius: 12px;
    width: 140px;
    box-sizing: border-box;
  }

  .chip-input:focus {
    outline: none;
  }
</style>

<script lang="ts">
  import { rsvp } from '../stores/rsvp.svelte';
  import { settings } from '../stores/settings.svelte';
  import { pushOverlay, isTopmostOverlay, anyOverlayOpen, trapTabWithin } from '../stores/overlay';
  import { SvelteSet } from 'svelte/reactivity';
  import { tokenize, type Section } from '../rsvp/engine';

  const selected = new SvelteSet<string>();
  let rememberChoice = $state(false);
  let initialised = false;
  let backdropEl: HTMLDivElement | undefined = $state(undefined);
  let dialogEl: HTMLDivElement | undefined = $state(undefined);
  let restoreFocus: HTMLElement | null = null;
  let skipRestoreFocus = false;

  $effect(() => {
    if (rsvp.state.picker.open && backdropEl) {
      skipRestoreFocus = false;
      const unregister = pushOverlay(backdropEl);
      restoreFocus = (document.activeElement as HTMLElement) ?? null;
      dialogEl?.focus();
      return () => {
        unregister();
        const shouldRestore = !skipRestoreFocus && !anyOverlayOpen();
        skipRestoreFocus = false;
        if (shouldRestore && restoreFocus?.isConnected) {
          restoreFocus.focus();
        }
        restoreFocus = null;
      };
    }
  });

  $effect(() => {
    if (!rsvp.state.picker.open) {
      initialised = false;
      return;
    }
    if (initialised) return;
    initialised = true;

    rememberChoice = settings.state.rsvp_remember_sections;
    const remembered = new Set(settings.state.rsvp_remembered_sections);
    const useRemembered =
      settings.state.rsvp_remember_sections && remembered.size > 0;

    selected.clear();
    for (const s of rsvp.state.picker.sections) {
      if (useRemembered ? remembered.has(s.name) : true) {
        selected.add(s.name);
      }
    }
  });

  function toggle(name: string): void {
    if (selected.has(name)) selected.delete(name); else selected.add(name);
  }

  function start(): void {
    const picked = rsvp.state.picker.sections.filter((s) => selected.has(s.name));
    if (picked.length === 0) return;
    const pieces = picked.map((s) => sectionText(rsvp.state.picker.text, s));
    const joined = pieces.join('\n\n');

    if (rememberChoice) {
      settings.updateField('rsvp_remember_sections', true);
      settings.updateField('rsvp_remembered_sections', [...selected]);
    } else if (settings.state.rsvp_remember_sections) {
      settings.updateField('rsvp_remember_sections', false);
    }

    skipRestoreFocus = true;
    rsvp.startReading(joined, 'soap');
  }

  function sectionText(fullText: string, s: Section): string {
    // Reconstruct the section by word index from the original text.
    const tokens = tokenize(fullText);
    return tokens.slice(s.startWordIndex, s.endWordIndex).map((t) => t.word).join(' ');
  }

  function cancel(): void {
    rsvp.closeAll();
  }

  function handleKeydown(e: KeyboardEvent): void {
    if (!rsvp.state.picker.open || !backdropEl) return;
    if (e.key === 'Escape') {
      if (!isTopmostOverlay(backdropEl)) return;
      e.preventDefault();
      cancel();
      return;
    }
    if (dialogEl) {
      trapTabWithin(dialogEl, e);
    }
  }
</script>

<svelte:window onkeydown={handleKeydown} />

{#if rsvp.state.picker.open}
  <div
    class="backdrop"
    bind:this={backdropEl}
    onclick={(e) => {
      if (e.target === e.currentTarget) cancel();
    }}
    role="presentation"
    tabindex="-1"
  >
    <div
      class="dialog"
      bind:this={dialogEl}
      role="dialog"
      aria-modal="true"
      aria-labelledby="rsvp-section-picker-title"
      tabindex="-1"
    >
      <div class="header">
        <h2 id="rsvp-section-picker-title">Choose sections to read</h2>
        <button type="button" class="btn-close" aria-label="Close" onclick={cancel}>&times;</button>
      </div>

      <ul class="sections">
        {#each rsvp.state.picker.sections as section (section.name)}
          <li>
            <label>
              <input
                type="checkbox"
                checked={selected.has(section.name)}
                onchange={() => toggle(section.name)}
              />
              <span class="name">{section.name}</span>
              <span class="count">~{section.wordCount} words</span>
            </label>
          </li>
        {/each}
      </ul>

      <label class="remember">
        <input type="checkbox" bind:checked={rememberChoice} />
        Remember my selection
      </label>

      <div class="actions">
        <button type="button" class="btn-cancel" onclick={cancel}>Cancel</button>
        <button type="button" class="btn-start" onclick={start} disabled={selected.size === 0}>
          Start reading
        </button>
      </div>
    </div>
  </div>
{/if}

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    background: var(--scrim);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 1500;
  }
  .dialog {
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    padding: 20px 24px;
    width: min(480px, 90vw);
    max-height: 80vh;
    display: flex;
    flex-direction: column;
    gap: 14px;
    box-shadow: var(--shadow-lg);
  }
  .header {
    display: flex;
    justify-content: space-between;
    align-items: center;
  }
  .header h2 {
    margin: 0;
    font-size: 1.05rem;
  }
  .btn-close {
    background: none;
    border: none;
    color: var(--text-secondary);
    font-size: 1.4rem;
    line-height: 1;
    cursor: pointer;
    padding: 4px 8px;
    border-radius: 4px;
  }
  .btn-close:hover { background: var(--bg-hover); }

  /* Override the app's global `input { width: 100% }` so checkboxes don't
     stretch and push the label text outside the dialog. */
  .dialog input[type="checkbox"] {
    width: 14px !important;
    height: 14px;
    min-width: 14px;
    flex: 0 0 auto;
    margin: 0;
    padding: 0;
  }

  .sections {
    list-style: none;
    margin: 0;
    padding: 0;
    overflow-y: auto;
    border: 1px solid var(--border);
    border-radius: 6px;
  }
  .sections li + li { border-top: 1px solid var(--border); }
  .sections label {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 10px 12px;
    cursor: pointer;
  }
  .sections label:hover { background: var(--bg-hover); }
  .sections .name { flex: 1; font-weight: 500; }
  .sections .count { color: var(--text-secondary); font-size: 0.85rem; white-space: nowrap; }

  .remember {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 0.88rem;
    color: var(--text-secondary);
    cursor: pointer;
    white-space: nowrap;
  }

  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
  }
  .btn-cancel, .btn-start {
    padding: 8px 16px;
    border-radius: 6px;
    font-size: 0.9rem;
    cursor: pointer;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text-primary);
  }
  .btn-start {
    background: var(--accent-solid);
    color: var(--text-inverse);
    border-color: var(--accent-solid);
  }
  .btn-start:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }
  .btn-start:not(:disabled):hover {
    background: var(--accent-solid-hover);
    border-color: var(--accent-solid-hover);
  }
  .btn-cancel:hover { background: var(--bg-hover); }
</style>

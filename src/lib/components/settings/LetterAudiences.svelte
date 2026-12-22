<script lang="ts">
  import { onMount } from 'svelte';
  import { letterAudiences } from '../../stores/letterAudiences.svelte';
  import type { LetterAudience } from '../../types/letterAudience';
  import Callout from './Callout.svelte';
  import { confirmDialog } from '../../stores/confirm.svelte';
  import { formatError } from '../../types/errors';

  type EditingAudience = {
    id: string;
    name: string;
    system_prompt: string;
    user_template: string;
  };

  let editing = $state<EditingAudience | null>(null);
  let initialEditing = $state<EditingAudience | null>(null);
  let error = $state<string | null>(null);
  let saving = $state(false);

  const isDirty = $derived.by(() => {
    if (!editing || !initialEditing) return false;
    return (
      editing.name !== initialEditing.name ||
      editing.system_prompt !== initialEditing.system_prompt ||
      editing.user_template !== initialEditing.user_template
    );
  });

  /**
   * Guard for leaving Settings → Letter Audiences with unsaved edits.
   * Shared with SettingsContent.transition / SettingsDialog close path.
   */
  export async function confirmDiscard(): Promise<boolean> {
    if (isDirty && !saving) {
      return confirmDialog({
        title: 'Discard audience changes?',
        message: 'You have unsaved changes to this letter audience. Discard them?',
        confirmLabel: 'Discard',
        danger: true,
      });
    }
    return true;
  }

  onMount(() => {
    letterAudiences.list();
  });

  function startAdd() {
    const draft: EditingAudience = {
      id: '',
      name: '',
      system_prompt: '',
      user_template: '',
    };
    editing = { ...draft };
    initialEditing = { ...draft };
    error = null;
  }

  function startEdit(audience: LetterAudience) {
    if (audience.is_builtin) return;
    const draft: EditingAudience = {
      id: audience.id,
      name: audience.name,
      system_prompt: audience.system_prompt,
      user_template: audience.user_template ?? '',
    };
    editing = { ...draft };
    initialEditing = { ...draft };
    error = null;
  }

  function cancelEdit() {
    editing = null;
    initialEditing = null;
    error = null;
  }

  async function handleSave() {
    if (!editing) return;
    if (!editing.name.trim()) {
      error = 'Name is required.';
      return;
    }
    if (!editing.system_prompt.trim()) {
      error = 'System prompt is required.';
      return;
    }
    saving = true;
    error = null;
    try {
      const audience: LetterAudience = {
        id: editing.id || crypto.randomUUID(),
        name: editing.name.trim(),
        system_prompt: editing.system_prompt,
        user_template: editing.user_template.trim() || null,
        is_builtin: false,
        created_at: new Date().toISOString(),
        updated_at: new Date().toISOString(),
      };
      await letterAudiences.upsert(audience);
      editing = null;
      initialEditing = null;
    } catch (e) {
      error = formatError(e) || 'Failed to save audience';
    } finally {
      saving = false;
    }
  }

  async function handleDelete(audience: LetterAudience) {
    if (audience.is_builtin) return;
    if (editing && editing.id === audience.id) return;
    const ok = await confirmDialog({
      title: 'Delete audience?',
      message: `Delete "${audience.name}"? This cannot be undone.`,
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    error = null;
    try {
      await letterAudiences.delete(audience.id);
      if (editing && editing.id === audience.id) {
        editing = null;
        initialEditing = null;
      }
    } catch (e) {
      error = formatError(e) || 'Failed to delete audience';
    }
  }

  function viewPrompt(audience: LetterAudience) {
    // Informational styled dialog (replaces the old native alert(), which
    // couldn't scroll long prompts).
    void confirmDialog({
      title: `Prompt — ${audience.name}`,
      message: audience.system_prompt,
      confirmOnly: true,
    });
  }
</script>

<section class="settings-section">
  <header class="la-header">
    <h3 class="section-title">Letter Audiences</h3>
    <p class="section-desc">
      Configure audiences that determine how letters are addressed and formatted.
      Built-in audiences show their prompts; custom audiences can be edited or deleted.
    </p>
  </header>

  {#if letterAudiences.loading}
    <div class="la-loading">Loading audiences...</div>
  {:else}
    {#if editing}
      <div class="la-form">
        <h4 class="la-form-title">{editing.id ? 'Edit Audience' : 'Add Custom Audience'}</h4>

        {#if error}
          <Callout kind="danger">{error}</Callout>
        {/if}

        <div class="form-group">
          <label for="audience-name" class="form-label">Name</label>
          <input
            id="audience-name"
            type="text"
            bind:value={editing.name}
            placeholder="e.g. School Nurse, Insurance Company"
          />
        </div>

        <div class="form-group">
          <label for="audience-system-prompt" class="form-label">System Prompt</label>
          <textarea
            id="audience-system-prompt"
            bind:value={editing.system_prompt}
            rows="12"
            placeholder="Instructions for how the AI generates letters for this audience..."
          ></textarea>
        </div>

        <div class="form-group">
          <label for="audience-user-template" class="form-label">User Template <span class="optional">(optional)</span></label>
          <textarea
            id="audience-user-template"
            bind:value={editing.user_template}
            rows="6"
            placeholder="Optional custom LLM user prompt template sent with the SOAP note (leave blank for default)..."
          ></textarea>
        </div>

        <details class="la-placeholders">
          <summary>Available placeholders (LLM user prompt)</summary>
          <p class="la-placeholders-help">
            If provided, User Template replaces the user prompt sent to the LLM.
            Placeholder tokens are substituted at generation time:
          </p>
          <ul>
            <li><code>{'{'}letter_type}</code> — Type of letter being generated (e.g. results, instructions, follow-up)</li>
            <li><code>{'{'}soap_note}</code> — The full SOAP note text from the consultation</li>
            <li><code>{'{'}time_date}</code> — Current date and time of generation</li>
          </ul>
        </details>

        <div class="la-form-actions">
          <button
            class="btn btn-primary"
            onclick={handleSave}
            disabled={saving}
          >
            {saving ? 'Saving...' : 'Save'}
          </button>
          <button class="btn" onclick={cancelEdit}>
            Cancel
          </button>
        </div>
      </div>
    {/if}

    {#if !editing && (error || letterAudiences.error)}
      <Callout kind="danger">{error || letterAudiences.error}</Callout>
    {/if}

    <div class="la-list">
      {#each letterAudiences.audiences as audience (audience.id)}
        <div class="la-item">
          <span class="la-item-name">{audience.name}</span>
          <div class="la-item-actions">
            {#if audience.is_builtin}
              <span class="la-badge">Built-in</span>
              <button class="btn btn-sm" onclick={() => viewPrompt(audience)}>
                View Prompt
              </button>
            {:else}
              <button class="btn btn-sm" onclick={() => startEdit(audience)}>
                Edit
              </button>
              <button
                class="btn btn-sm btn-danger"
                onclick={() => handleDelete(audience)}
                disabled={editing?.id === audience.id}
                title={editing?.id === audience.id ? 'Finish editing before deleting' : undefined}
              >
                Delete
              </button>
            {/if}
          </div>
        </div>
      {:else}
        <p class="la-empty">No audiences found.</p>
      {/each}
    </div>

    {#if !editing}
      <button class="btn btn-primary la-add-btn" onclick={startAdd}>
        Add Custom Audience
      </button>
    {/if}
  {/if}
</section>

<style>
  .settings-section {
    display: flex;
    flex-direction: column;
    gap: 16px;
  }

  .section-title {
    font-size: 15px;
    font-weight: 600;
    color: var(--text-primary);
    padding-bottom: 8px;
    border-bottom: 1px solid var(--border-light);
    margin-bottom: 4px;
  }

  .section-desc {
    font-size: 12px;
    color: var(--text-secondary);
    margin-top: -8px;
  }

  .la-loading {
    padding: 2rem;
    text-align: center;
    color: var(--text-secondary);
  }

  .la-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .la-item {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 10px 14px;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 6px;
  }

  .la-item-name {
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
  }

  .la-item-actions {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .la-badge {
    font-size: 11px;
    font-weight: 500;
    padding: 2px 8px;
    border-radius: 4px;
    background: var(--bg-tertiary);
    color: var(--text-secondary);
    border: 1px solid var(--border);
  }

  .btn {
    padding: 6px 14px;
    font-size: 12px;
    font-weight: 500;
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease;
    border: 1px solid var(--border-input);
    background: var(--bg-tertiary);
    color: var(--text-primary);
  }

  .btn:hover:not(:disabled) {
    background: var(--bg-hover);
    color: var(--text-primary);
  }

  .btn:focus-visible,
  input[type='text']:focus-visible,
  textarea:focus-visible,
  .la-placeholders summary:focus-visible {
    outline: 2px solid var(--border-focus);
    outline-offset: 2px;
  }

  .btn-sm {
    padding: 4px 10px;
    font-size: 11px;
  }

  .btn-primary {
    background-color: var(--accent-solid);
    color: var(--text-inverse);
    border-color: transparent;
  }

  .btn-primary:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
    color: var(--text-inverse);
  }

  .btn:disabled,
  .btn-primary:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  .btn-danger {
    color: var(--danger-text);
    border-color: color-mix(in srgb, var(--danger) 45%, transparent);
    background: transparent;
  }

  .btn-danger:hover:not(:disabled) {
    background: var(--danger-bg);
    color: var(--danger-text);
  }

  .la-add-btn {
    align-self: flex-start;
    margin-top: 4px;
  }

  /* Edit / Add form */
  .la-form {
    display: flex;
    flex-direction: column;
    gap: 12px;
    padding: 16px;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 8px;
  }

  .la-form-title {
    margin: 0;
    font-size: 14px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .form-group {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .form-label {
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
  }

  .optional {
    font-weight: 400;
    color: var(--text-secondary);
  }

  input[type='text'],
  textarea {
    width: 100%;
    font-family: var(--font-mono, monospace);
    font-size: 0.85rem;
    line-height: 1.4;
    padding: 0.5rem 0.75rem;
    background: var(--bg-input);
    color: var(--text-primary);
    border: 1px solid var(--border-input);
    border-radius: 6px;
    resize: vertical;
  }

  input[type='text'] {
    font-family: inherit;
  }

  textarea {
    min-height: 80px;
  }

  .la-form-actions {
    display: flex;
    gap: 8px;
  }

  .la-placeholders {
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 6px;
    padding: 0.5rem 0.75rem;
  }

  .la-placeholders summary {
    cursor: pointer;
    font-weight: 500;
    font-size: 13px;
  }

  .la-placeholders-help {
    margin: 0.5rem 0 0;
    font-size: 12px;
    color: var(--text-secondary);
  }

  .la-placeholders ul {
    margin: 0.5rem 0 0;
    padding-left: 1.25rem;
  }

  .la-placeholders li {
    font-size: 12px;
    color: var(--text-secondary);
    margin-bottom: 4px;
  }

  .la-placeholders code {
    background: var(--bg-code);
    padding: 0.1rem 0.3rem;
    border-radius: 3px;
    font-size: 0.85rem;
  }

  .la-empty {
    text-align: center;
    color: var(--text-secondary);
    font-size: 13px;
    padding: 2rem;
  }
</style>

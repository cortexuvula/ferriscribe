<script lang="ts">
  import { onMount } from 'svelte';
  import { recordings } from '../stores/recordings.svelte';
  import { settings } from '../stores/settings.svelte';
  import { toasts } from '../stores/toasts.svelte';
  import SearchBar from './SearchBar.svelte';
  import TrashRecordingRow from './TrashRecordingRow.svelte';
  import ConfirmDialog from './ConfirmDialog.svelte';
  import RestoreByDateDialog from './RestoreByDateDialog.svelte';
  import { sanitizedErr } from '../utils/sanitizedErr';
  import type { TrashPurgePreview } from '../api/recordings';

  /// Trash view panel. Search state is LOCAL and separate from the Active
  /// view's — entering Trash always starts with an empty query. The search
  /// filters the loaded rows client-side (trashed rows are de-indexed from
  /// FTS, so there is no backend search); "N matches · M in Trash" keeps
  /// the authoritative total visible while filtered, and bulk actions
  /// always operate on ALL trashed records regardless of page or filter.

  let searchQuery = $state('');
  /// The visible input text, bound so "Clear search" empties BOTH the
  /// filter and the box (the debounced onSearch only flows one way).
  let searchInput = $state('');
  let showRestoreAll = $state(false);
  let showRestoreByDate = $state(false);
  const retentionDays = $derived(settings.trashRetentionDays);
  let now = $state(Date.now());
  let mounted = true;
  // The panel is mounted only while Trash is open. One shared clock keeps
  // every row current, and its teardown prevents timers leaking on exit.
  onMount(() => {
    const timer = setInterval(() => { now = Date.now(); }, 60_000);
    return () => {
      mounted = false;
      clearInterval(timer);
    };
  });

  /// Visible inline status/warning banner for trash-local results: per-row
  /// restore, zero-candidate preview, and purge outcomes land here visibly
  /// (never hidden behind .sr-only when non-empty). `cleanupBlocked` elevates
  /// to role="alert" with warning styling; everything else stays polite
  /// role="status". `statusSeq` forces a child DOM node replacement on every
  /// announcement so consecutive identical outcomes still re-announce to
  /// assistive tech.
  let statusMessage = $state('');
  let statusSeverity = $state<'polite' | 'warning'>('polite');
  let statusSeq = $state(0);

  const filtered = $derived.by(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return recordings.trashedList;
    return recordings.trashedList.filter(
      (r) =>
        r.filename.toLowerCase().includes(q) ||
        (r.patient_name ?? '').toLowerCase().includes(q),
    );
  });

  function announce(msg: string, severity: 'polite' | 'warning' = 'polite') {
    statusSeverity = severity;
    statusMessage = msg;
    statusSeq += 1;
  }

  function clearStatus() {
    statusMessage = '';
    statusSeverity = 'polite';
  }

  function dismissStatus() {
    clearStatus();
    restoreFocusAfterPurge(recordings.trashedTotal === 0);
  }

  function clearPoliteStatus() {
    if (statusSeverity !== 'warning') {
      statusMessage = '';
    }
  }

  async function retryLoad() {
    clearPoliteStatus();
    await recordings.loadTrashed();
  }

  function clearSearch() {
    searchQuery = '';
    searchInput = '';
  }

  /// Per-row restore with focus management (D9): the invoking row
  /// disappears when the refresh lands, so focus moves to the NEXT row's
  /// Restore button — or the Trash heading when it was the last row —
  /// never to document.body.
  async function restoreRow(id: string) {
    if (restoreRowDisabled) return;
    clearPoliteStatus();
    // Pick the fallback BEFORE the await: the row may leave `filtered`.
    const ids = filtered.map((r) => r.id);
    const nextId = ids[ids.indexOf(id) + 1];
    try {
      const count = await recordings.restoreTrashed([id]);
      if (!mounted) return;
      announce(
        count > 0
          ? 'Recording restored to Active.'
          : 'Recording was no longer in Trash.',
      );
      requestAnimationFrame(() => {
        if (!mounted) return;
        const next =
          (nextId !== undefined
            ? document.querySelector(`[data-restore-btn="${nextId}"]`)
            : null) ?? document.querySelector('[data-trash-heading]');
        (next as HTMLElement | null)?.focus();
      });
    } catch (err) {
      console.error('Failed to restore recording:', sanitizedErr(err));
      toasts.error(`Couldn't restore recording: ${sanitizedErr(err)}`);
    }
  }

  /// "Purge Now" (manual, exact-set permanent purge). The button first
  /// fetches the BACKEND preview — the authoritative all-DB candidate set,
  /// never the loaded page, the search filter, or the badge count — then
  /// shows a dangerous confirmation over the FROZEN preview. Records that
  /// land in Trash while the dialog is open are NOT in the reviewed set
  /// and require a new click; the backend re-verifies every tombstone
  /// identity inside the deletion transaction regardless.
  let showPurge = $state(false);
  let purgePreview = $state<TrashPurgePreview | null>(null);
  /// Destructive-phase busy flag (set only AFTER consent); the preview
  /// phase uses `previewing` so the label never implies deletion started.
  let purgeBusy = $state(false);
  /// True while the NON-destructive preview fetch is in flight.
  let previewing = $state(false);
  let purgeBtn = $state<HTMLButtonElement | undefined>(undefined);

  // Reset bulk-restore dialog flags if background retention/sync (or a
  // restore of the last Trash item) empties Trash while a dialog is open,
  // rather than hiding it behind a compound `{#if flag && trashedTotal > 0}`
  // guard that would spontaneously reopen the dialog if a recording later
  // enters Trash. Also move focus to the Trash heading so focus isn't
  // dropped to document.body when the dialog unmounts.
  $effect(() => {
    if (recordings.trashedTotal === 0 && !recordings.restoring) {
      const hadOpenDialog = showRestoreAll || showRestoreByDate;
      showRestoreAll = false;
      showRestoreByDate = false;
      if (hadOpenDialog) {
        restoreFocusAfterPurge(true);
      }
    }
  });

  const trashBusy = $derived(
    recordings.trashedLoading ||
      recordings.trashedError !== null ||
      recordings.restoring ||
      recordings.purging ||
      purgeBusy ||
      previewing,
  );

  const purgeDisabled = $derived(recordings.trashedTotal === 0 || trashBusy);
  const restoreBulkDisabled = $derived(recordings.trashedTotal === 0 || trashBusy);
  const restoreRowDisabled = $derived(trashBusy);
  const loadMoreDisabled = $derived(recordings.trashedLoadingMore || trashBusy);

  function restoreFocusAfterPurge(preferHeading = false) {
    requestAnimationFrame(() => {
      if (!mounted) return;
      const target =
        !preferHeading && purgeBtn && !purgeBtn.disabled
          ? purgeBtn
          : (document.querySelector('[data-trash-heading]') as HTMLElement | null);
      target?.focus();
    });
  }

  async function startPurge() {
    if (purgeDisabled || showPurge) return;
    clearPoliteStatus();
    previewing = true;
    let openedDialog = false;
    try {
      const preview = await recordings.previewTrashPurge();
      if (!mounted) return;
      if (preview.candidates.length === 0) {
        if (preview.protectedCount === 0) {
          // Backend says Trash is empty — refresh so stale rows/counts clear
          // instead of lingering beside "Trash is already empty.".
          const refresh = await recordings.loadTrashed();
          if (!mounted) return;
          // L6a: never announce "Trash is already empty." if the follow-up
          // reload failed (or was superseded) and left Trash in an error state.
          if (recordings.trashedError !== null || (refresh !== undefined && !refresh.applied)) {
            return;
          }
          announce('Trash is already empty.');
          return;
        }
        // Protected-only preview: refresh Trash when displayed counts are
        // stale relative to the authoritative protected count, and report the
        // exact count with retry guidance (Spec #4).
        if (preview.protectedCount !== recordings.trashedTotal) {
          await recordings.loadTrashed();
          if (!mounted) return;
        }
        const protNoun = preview.protectedCount === 1 ? 'recording' : 'recordings';
        const protVerb = preview.protectedCount === 1 ? 'was' : 'were';
        announce(
          `Nothing in Trash can be purged right now. ${preview.protectedCount} ${protNoun} still encrypting ${protVerb} kept — try again later.`,
        );
        return;
      }
      purgePreview = preview; // FROZEN — the dialog confirms exactly this set
      openedDialog = true;
      showPurge = true;
    } catch (err) {
      console.error('Failed to preview Trash purge:', sanitizedErr(err));
      toasts.error(`Couldn't load the purge preview: ${sanitizedErr(err)}`);
    } finally {
      previewing = false;
      if (!openedDialog && mounted) {
        restoreFocusAfterPurge(recordings.trashedTotal === 0);
      }
    }
  }

  async function confirmPurge() {
    if (purgeBusy || recordings.purging) return;
    const candidates = purgePreview?.candidates;
    const previewProtectedCount = purgePreview?.protectedCount ?? 0;
    // Close the dialog and clear the frozen preview BEFORE the await: a
    // double-activation hits the entry guard above instead of triggering a
    // spurious "already in progress" toast or resetting `purgeBusy`.
    showPurge = false;
    purgePreview = null;
    if (!candidates || candidates.length === 0) {
      return;
    }
    clearPoliteStatus();
    purgeBusy = true;
    let succeeded = false;
    try {
      const result = await recordings.purgeTrashNow(candidates);
      succeeded = true;
      const noun = (n: number) => (n === 1 ? 'recording' : 'recordings');
      const parts = [`${result.purged} ${noun(result.purged)} permanently deleted.`];

      // M5: Prefer the explicit post-purge refresh total returned by the store
      // (non-null ONLY when the post-commit loadTrashed() won the token and
      // applied cleanly), falling back only for mocks that omit the field.
      const remainingAfterRefresh =
        'remainingAfterRefresh' in result
          ? result.remainingAfterRefresh
          : recordings.trashedError === null && !recordings.trashedLoading
            ? recordings.trashedTotal
            : null;

      // M4: Report both rows that flipped mid-flight (`result.protected`) AND
      // already-encrypting rows excluded at preview time (`result.remainingProtected`,
      // falling back to `previewProtectedCount` ONLY when a fresh post-purge
      // reload confirmed rows still remain — never against stale trashedTotal).
      let effectiveProtected = result.protected;
      if (typeof result.remainingProtected === 'number') {
        effectiveProtected = Math.max(result.protected, result.remainingProtected);
      } else if (
        previewProtectedCount > 0 &&
        remainingAfterRefresh !== null &&
        remainingAfterRefresh > 0
      ) {
        effectiveProtected = Math.max(
          result.protected,
          Math.min(previewProtectedCount, remainingAfterRefresh),
        );
      }

      if (effectiveProtected > 0) {
        parts.push(
          `${effectiveProtected} ${noun(effectiveProtected)} still encrypting ${effectiveProtected === 1 ? 'was' : 'were'} kept — try again later.`,
        );
      }
      if (result.changed > 0) {
        parts.push(
          `${result.changed} ${noun(result.changed)} changed in Trash ${result.changed === 1 ? 'was' : 'were'} left alone.`,
        );
      }
      if (result.cleanupPending) {
        // Durable committed intent — the background drain WILL finish
        // these (unlink failures, ack failures, crashes all recover).
        parts.push('Some audio cleanup continues in the background.');
      }
      if (result.cleanupBlocked) {
        // Stage10 C2 honest category: these intents are NOT expected to
        // complete automatically (surviving owner / identity conflict /
        // legacy unbound work) — never promise automatic completion.
        parts.push('Some audio cleanup could not continue automatically and needs attention.');
      }
      // Remaining-count (Codie S1 / M5): ONLY from a post-purge refresh that
      // actually won the token and succeeded — a failed or superseded reload
      // must not announce a stale pre-purge count.
      if (remainingAfterRefresh !== null && remainingAfterRefresh > 0) {
        // T3: conjugate the verb with the count ("1 recording remains",
        // "2 recordings remain").
        parts.push(
          `${remainingAfterRefresh} ${noun(remainingAfterRefresh)} ${remainingAfterRefresh === 1 ? 'remains' : 'remain'} in Trash.`,
        );
      }
      const message = parts.join(' ');
      if (!mounted) {
        // If the clinician switched tabs mid-purge, never silently drop
        // outcomes: blocked cleanup stays a persistent error toast, and
        // non-blocked outcomes (purged/protected/changed/pending) surface
        // via toast so Spec #4 feedback is preserved across tab switches.
        if (result.cleanupBlocked) {
          toasts.error(message);
        } else {
          toasts.success(message);
        }
        return;
      }
      // Visible inline banner (role="alert" warning on cleanupBlocked; polite
      // role="status" otherwise) — never also a toast while mounted.
      announce(message, result.cleanupBlocked ? 'warning' : 'polite');
    } catch (err) {
      console.error('Failed to purge Trash:', sanitizedErr(err));
      toasts.error(`Couldn't purge Trash: ${sanitizedErr(err)}`);
    } finally {
      purgePreview = null;
      purgeBusy = false;
      if (mounted) {
        // On success, the purge button may now be disabled (Trash emptied) —
        // move focus to the heading; on failure, return focus to the enabled
        // Purge Now button so retry is one keypress away.
        restoreFocusAfterPurge(succeeded);
      }
    }
  }

  /// "Restore all" — operates on EVERY trashed recording (the dialog says
  /// so), not the loaded page or the active search filter. Duplicate
  /// submissions are one restore: the dialog closes before the await and
  /// the entry guard + store's in-flight guard reject any racing second call.
  async function confirmRestoreAll() {
    if (recordings.restoring || recordings.purging) return;
    showRestoreAll = false;
    clearPoliteStatus();
    try {
      const count = await recordings.restoreAllFromTrash();
      if (!mounted) return;
      const noun = count === 1 ? 'recording' : 'recordings';
      announce(`${count} ${noun} restored to Active.`);
    } catch (err) {
      console.error('Failed to restore all recordings:', sanitizedErr(err));
      toasts.error(`Couldn't restore recordings: ${sanitizedErr(err)}`);
    }
  }
</script>

<div class="trash-panel">
  <h3
    class="trash-heading"
    data-trash-heading
    tabindex="-1"
    id="trash-heading"
  >
    Trash
  </h3>
  <p class="trash-explain">
    Recordings can be restored for {retentionDays} days in Trash. After that, cleanup permanently deletes their audio, transcripts, SOAP notes and generated documents.
  </p>

  <div class="trash-toolbar">
    <span class="trash-count">
      {recordings.trashedTotal}
      {recordings.trashedTotal === 1 ? 'recording' : 'recordings'} in Trash
    </span>
    <div class="trash-actions">
      <button
        type="button"
        class="btn-restore-date"
        onclick={() => (showRestoreByDate = true)}
        disabled={restoreBulkDisabled}
      >
        Restore by deletion date…
      </button>
      <button
        type="button"
        class="btn-restore-all"
        onclick={() => (showRestoreAll = true)}
        disabled={restoreBulkDisabled}
      >
        Restore all…
      </button>
      <button
        type="button"
        class="btn-purge-now"
        bind:this={purgeBtn}
        onclick={startPurge}
        disabled={purgeDisabled}
      >
        {previewing ? 'Checking…' : purgeBusy || recordings.purging ? 'Purging…' : 'Purge Now'}
      </button>
    </div>
  </div>

  <SearchBar
    bind:value={searchInput}
    placeholder="Search Trash…"
    label="Search Trash"
    inputId="trash-search-input"
    onSearch={(q) => (searchQuery = q)}
  />

  {#if searchQuery.trim() !== '' && recordings.trashedTotal > 0}
    <!-- Static match count — deliberately NOT a live region (D9: one polite
         status region per view, reserved for previews/completions). -->
    <p class="match-line">
      {filtered.length} {filtered.length === 1 ? 'match' : 'matches'} ·
      {recordings.trashedTotal} in Trash
    </p>
  {/if}

  <div
    class="trash-status"
    class:sr-only={statusMessage === '' || statusSeverity === 'warning'}
    role="status"
    aria-live="polite"
  >{#if statusSeverity !== 'warning' && statusMessage !== ''}{#key statusSeq}<span>{statusMessage}</span>{/key}{/if}</div>
  <div
    class="trash-status-alert-wrap"
    class:sr-only={statusSeverity !== 'warning' || statusMessage === ''}
  >
    <div
      class="trash-status trash-status--warning"
      role={statusSeverity === 'warning' && statusMessage !== '' ? 'alert' : undefined}
      aria-live="assertive"
      aria-atomic="true"
    >{#if statusSeverity === 'warning' && statusMessage !== ''}{#key statusSeq}<span>{statusMessage}</span>{/key}{/if}</div>
    {#if statusSeverity === 'warning' && statusMessage !== ''}
      <button
        type="button"
        class="btn-dismiss-status"
        onclick={dismissStatus}
        aria-label="Dismiss warning"
      >
        Dismiss
      </button>
    {/if}
  </div>

  <div class="trash-list">
    {#if recordings.trashedLoading}
      <div class="state-msg">
        <span>Loading Trash…</span>
      </div>

    {:else if recordings.trashedError !== null}
      <!-- A load failure must NEVER render as an empty trash. -->
      <div class="state-msg">
        <p>Couldn't load Trash. Try again.</p>
        <button type="button" class="btn-retry" onclick={retryLoad}>Retry</button>
      </div>

    {:else if recordings.trashedTotal === 0}
      <div class="state-msg">
        <div class="state-icon" aria-hidden="true">🗑️</div>
        <p>Trash is empty.</p>
        <p class="hint">
          Recordings are eligible for permanent deletion after {retentionDays} days in Trash.
        </p>
      </div>

    {:else if filtered.length === 0}
      <div class="state-msg">
        <p>No recordings in Trash match your search.</p>
        <button class="btn-retry" onclick={clearSearch}>Clear search</button>
      </div>

    {:else}
      {#each filtered as item (item.id)}
        <TrashRecordingRow
          item={item}
          {retentionDays}
          {now}
          onRestore={() => restoreRow(item.id)}
          restoreDisabled={restoreRowDisabled}
        />
      {/each}
      {#if recordings.trashedHasMore || recordings.trashedLoadMoreError != null}
        <div class="load-more">
          {#if recordings.trashedLoadMoreError != null}
            <p class="load-more-error" role="alert">
              Couldn't load more recordings from Trash.
              <button
                type="button"
                class="btn-retry-inline"
                onclick={() => void recordings.loadMoreTrashed()}
                disabled={loadMoreDisabled}
              >
                Retry
              </button>
            </p>
          {/if}
          {#if recordings.trashedHasMore}
            <button
              class="btn-load-more"
              onclick={() => void recordings.loadMoreTrashed()}
              disabled={loadMoreDisabled}
            >
              {recordings.trashedLoadingMore ? 'Loading…' : 'Load more'}
            </button>
          {/if}
        </div>
      {/if}
    {/if}
  </div>
</div>

{#if showRestoreAll}
  {@const restoreAllN = recordings.trashedTotal}
  {@const restoreAllNoun = restoreAllN === 1 ? 'recording' : 'recordings'}
  <ConfirmDialog
    open={true}
    title={`Restore all ${restoreAllN} ${restoreAllNoun} from Trash?`}
    message="They will return to Active with their saved audio and documents. This restores every recording in Trash, not just the ones currently listed."
    confirmLabel={`Restore all ${restoreAllN}`}
    danger={false}
    onConfirm={confirmRestoreAll}
    onCancel={() => (showRestoreAll = false)}
  />
{/if}

{#if showRestoreByDate}
  <RestoreByDateDialog
    onClose={() => {
      showRestoreByDate = false;
      if (recordings.trashedTotal === 0) {
        restoreFocusAfterPurge(true);
      }
    }}
    onAnnounce={announce}
  />
{/if}

{#if showPurge && purgePreview && purgePreview.candidates.length > 0}
  {@const purgeN = purgePreview.candidates.length}
  {@const purgeNoun = purgeN === 1 ? 'recording' : 'recordings'}
  {@const protectedN = purgePreview.protectedCount}
  <ConfirmDialog
    open={true}
    title={`Permanently delete all ${purgeN} ${purgeNoun} in Trash?`}
    message={`This permanently deletes every recording in Trash — including any outside your current search and loaded pages — erasing their audio, transcripts, SOAP notes and generated documents forever. There is no undo.${protectedN > 0 ? ` ${protectedN} ${protectedN === 1 ? 'recording' : 'recordings'} still encrypting will be kept.` : ''}`}
    confirmLabel={`Purge ${purgeN} ${purgeNoun} now`}
    danger={true}
    restoreFocusTo={purgeBtn ?? null}
    onConfirm={confirmPurge}
    onCancel={() => {
      showPurge = false;
      purgePreview = null;
      restoreFocusAfterPurge(false);
    }}
  />
{/if}

<style>
  .trash-panel {
    flex: 1;
    display: flex;
    flex-direction: column;
    overflow: hidden;
    /* T4: let the panel shrink inside its flex column parent instead of
       forcing the parent's min-content width at 320px/200%. */
    min-width: 0;
  }

  .trash-heading {
    font-size: 15px;
    font-weight: 600;
    color: var(--text-primary);
    padding: 12px 12px 0;
  }

  .trash-heading:focus {
    outline: none;
  }

  .trash-explain {
    font-size: 12px;
    /* T2: the retention explanation is meaningful text (measured 3.321:1
       light / 2.693:1 dark as --text-muted). */
    color: var(--text-primary);
    padding: 4px 12px 8px;
    margin: 0;
    line-height: 1.5;
  }

  .trash-toolbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 4px 8px;
    padding: 6px 12px;
    border-bottom: 1px solid var(--border);
  }

  .trash-count {
    font-size: 12px;
    /* T2: meaningful count (was --text-muted, 3.321:1 light / 2.693:1 dark). */
    color: var(--text-primary);
  }

  .btn-restore-all,
  .btn-restore-date {
    padding: 4px 10px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
    background-color: transparent;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }

  .btn-purge-now {
    padding: 4px 10px;
    font-size: 12px;
    font-weight: 600;
    color: var(--danger, #ef4444);
    background-color: transparent;
    border: 1px solid var(--danger, #ef4444);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }

  .trash-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    /* T4: the three toolbar actions stacked off-viewport at 320px/200%
       because their combined min-content width forced the row wider than
       the panel. Wrap + min-width:0 keeps every action on screen. */
    min-width: 0;
  }

  .trash-actions button {
    max-width: 100%;
    /* T4: labels wrap inside the button instead of stretching it past the
       available inline size. */
    white-space: normal;
    overflow-wrap: anywhere;
  }

  .btn-restore-all:hover:not(:disabled),
  .btn-restore-date:hover:not(:disabled) {
    background-color: var(--bg-hover);
    color: var(--text-primary);
  }

  .btn-purge-now:hover:not(:disabled) {
    /* Contrast-preserving hover (N2): NO background tint — the tinted bg
       dropped the 12px/600 label to 3.88:1 on the light theme (below the
       4.5:1 AA bar for non-large text). Underline alone signals the hover
       without changing text/background colors. */
    text-decoration: underline;
  }

  .btn-restore-all:disabled,
  .btn-restore-date:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .btn-purge-now:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .match-line {
    font-size: 12px;
    /* T2: the filtered match/total line is meaningful (was --text-muted). */
    color: var(--text-primary);
    padding: 6px 12px;
    margin: 0;
    border-bottom: 1px solid var(--border);
  }

  .trash-status {
    font-size: 12px;
    line-height: 1.45;
    color: var(--text-primary);
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    margin: 8px 12px 0;
    padding: 8px 10px;
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .trash-status--warning {
    background: color-mix(in srgb, var(--warning) 12%, transparent);
    border-color: color-mix(in srgb, var(--warning) 45%, transparent);
  }

  .trash-status-alert-wrap {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
    gap: 8px;
    margin: 8px 12px 0;
    min-width: 0;
  }

  .trash-status-alert-wrap .trash-status {
    flex: 1 1 auto;
    margin: 0;
  }

  .btn-dismiss-status {
    padding: 4px 10px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    flex-shrink: 0;
    max-width: 100%;
  }

  .btn-dismiss-status:hover {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }

  .trash-list {
    flex: 1;
    overflow-y: auto;
  }

  .state-msg {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 6px;
    padding: 40px 20px;
    text-align: center;
    /* T2: "Trash is empty." / "Couldn't load Trash." and the eligibility
       hint are meaningful state text, not decoration (was --text-muted,
       measured 3.321:1 light / 2.693:1 dark). */
    color: var(--text-primary);
  }

  .state-icon {
    font-size: 40px;
    margin-bottom: 8px;
  }

  .state-msg p {
    font-size: 14px;
    margin: 0;
  }

  .hint {
    font-size: 12px;
  }

  .btn-retry {
    margin-top: 6px;
    padding: 6px 16px;
    font-size: 13px;
    font-weight: 500;
    /* T2: Retry is an enabled actionable label — --accent measured 4.324:1
       on the light surface. Border (and its hover accent) still signal the
       affordance; the label itself uses --text-primary. */
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    max-width: 100%;
  }

  .btn-retry:hover {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }

  .load-more {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 8px;
    padding: 16px 12px;
  }

  .load-more-error {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: center;
    gap: 8px;
    font-size: 12px;
    color: var(--text-primary);
    margin: 0;
  }

  .btn-retry-inline {
    padding: 2px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }

  .btn-retry-inline:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }

  .btn-retry-inline:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .btn-load-more {
    padding: 8px 24px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
    background-color: transparent;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
  }

  .btn-load-more:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
    color: var(--text-primary);
  }

  .btn-load-more:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }
</style>

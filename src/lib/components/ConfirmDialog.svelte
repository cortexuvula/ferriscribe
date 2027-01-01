<script module lang="ts">
  /// Shared per-instance counter for unique aria-describedby body ids
  /// (module scope: one counter across every ConfirmDialog instance, so
  /// stacked dialogs never cross-reference each other's bodies). The
  /// increment lives in this module-scope function on purpose: eslint's
  /// no-useless-assignment can't see reads of a module-script `let` from
  /// the instance script (Svelte compiles them as separate scopes) and
  /// flagged the initializer as a dead assignment.
  let confirmDialogInstanceCounter = 0;

  function nextConfirmDialogBodyId(): string {
    return `confirm-dialog-body-${++confirmDialogInstanceCounter}`;
  }
</script>

<script lang="ts">
  import { pushOverlay, isTopmostOverlay, trapTabWithin } from '../stores/overlay';

  interface Props {
    open: boolean;
    title?: string;
    message: string;
    confirmLabel?: string;
    cancelLabel?: string;
    danger?: boolean;
    /** Informational mode: hides the cancel button (replaces alert()). */
    confirmOnly?: boolean;
    /** Scrollable monospace body for long text (e.g. stored prompts). */
    tallBody?: boolean;
    /** Dialog ARIA role. Default 'alertdialog' (existing callers); use
     *  'dialog' for message-heavy prompts that don't demand immediate
     *  attention. */
    role?: 'alertdialog' | 'dialog';
    /** Optional explicit element to restore focus to when the dialog closes.
     *  Useful when an async pre-flight disabled the invoker (which causes
     *  browsers to blur it to document.body before the dialog mounts). */
    restoreFocusTo?: HTMLElement | null;
    onConfirm: () => void;
    onCancel: () => void;
  }

  const {
    open,
    title = 'Confirm',
    message,
    confirmLabel = 'Delete',
    cancelLabel = 'Cancel',
    danger = true,
    confirmOnly = false,
    tallBody = false,
    role = 'alertdialog',
    restoreFocusTo = null,
    onConfirm,
    onCancel,
  }: Props = $props();

  // Unique per-instance body id so aria-describedby survives two stacked
  // dialogs (e.g. a confirm over the Settings modal).
  const bodyId = nextConfirmDialogBodyId();

  let root: HTMLElement | undefined = $state();
  let unregister: (() => void) | null = null;
  let restoreFocus: HTMLElement | null = null;

  // Overlay-stack membership + focus management: only the topmost overlay
  // in the app may act on Escape, focus starts on the safe action, and the
  // invoker's focus is restored on close.
  $effect(() => {
    if (open && root) {
      unregister = pushOverlay(root);
      restoreFocus = restoreFocusTo ?? ((document.activeElement as HTMLElement) ?? null);
      const cancel = root.querySelector<HTMLButtonElement>('.btn-cancel');
      (cancel ?? root.querySelector<HTMLButtonElement>('.btn-confirm'))?.focus();
      return () => {
        unregister?.();
        unregister = null;
        restoreFocus?.focus();
        restoreFocus = null;
      };
    }
  });

  function handleKeydown(e: KeyboardEvent) {
    if (!open || !root) return;
    if (e.key === 'Escape') {
      if (!isTopmostOverlay(root)) return;
      onCancel();
      return;
    }
    trapTabWithin(root, e);
  }

  function handleBackdrop(e: MouseEvent) {
    if (e.target === e.currentTarget) onCancel();
  }
</script>

<svelte:window onkeydown={handleKeydown} />

{#if open}
  <div class="confirm-backdrop" bind:this={root} onclick={handleBackdrop} role="presentation" tabindex="-1">
    <div
      class="confirm-dialog"
      role={role}
      aria-modal="true"
      aria-label={title}
      aria-describedby={bodyId}
    >
      <div class="confirm-header">
        <span class="confirm-icon" class:danger aria-hidden="true">{danger ? '⚠' : '?'}</span>
        <span class="confirm-title">{title}</span>
      </div>
      <div class="confirm-body" class:tall={tallBody}>
        <p id={bodyId}>{message}</p>
      </div>
      <div class="confirm-actions">
        {#if !confirmOnly}
          <button type="button" class="btn-cancel" onclick={onCancel}>{cancelLabel}</button>
        {/if}
        <button
          type="button"
          class="btn-confirm"
          class:danger={!confirmOnly && danger}
          class:solo={confirmOnly}
          onclick={onConfirm}
        >
          {confirmOnly ? (confirmLabel === 'Delete' ? 'Close' : confirmLabel) : confirmLabel}
        </button>
      </div>
    </div>
  </div>
{/if}

<style>
  .confirm-backdrop {
    position: fixed;
    inset: 0;
    background-color: var(--scrim);
    display: flex;
    /* T1 (Stage11 sealed gate): a centered dialog taller than the viewport
       used to clip BOTH the header and the actions with no scroll path —
       at 320px/200% the destructive confirm sat ~78px below the fold and
       consent was unreachable. A scrollable backdrop plus margin:auto
       centering (below) keeps every part reachable: when the dialog fits,
       it is centered; when it does not, the top aligns and the backdrop
       scrolls instead of clipping. */
    overflow-y: auto;
    padding: 16px;
    z-index: 2000;
    animation: fadeIn 0.15s ease;
  }

  .confirm-backdrop:focus {
    outline: none;
  }

  @keyframes fadeIn {
    from { opacity: 0; }
    to { opacity: 1; }
  }

  .confirm-dialog {
    background-color: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
    width: 100%;
    max-width: 400px;
    /* T1: margin:auto (with the scrollable flex backdrop above) instead of
       align-items:center — auto margins collapse to zero once the dialog
       overflows, so nothing is ever pushed out of reach on either side.
       padding on the backdrop provides the 16px standoff. */
    margin: auto;
    /* T1: viewport-constrained column — the body becomes the scroll region
       so the warning header and both actions stay on screen at any zoom. */
    display: flex;
    flex-direction: column;
    /* T1: zoom-invariant viewport constraint. calc(100dvh - 32px) broke under
       ancestor CSS zoom (Stage13 probe: at #app zoom 2 the dialog's local
       100dvh budget rendered ~2x the visual viewport, the flex auto-margin
       centering then pushed the header ~566px above an unreachable scroll
       origin). A percentage of the fixed backdrop's content box is a ratio:
       identical to calc(100dvh - 32px) at zoom 1, correct at any zoom. */
    max-height: 100%;
    overflow: hidden;
    animation: slideUp 0.15s ease;
  }

  @keyframes slideUp {
    from { transform: translateY(10px); opacity: 0; }
    to { transform: translateY(0); opacity: 1; }
  }

  .confirm-header {
    display: flex;
    /* Fourth round (2026-11-07, CODIE-R2-BLOCK1): the header row must be
       able to STACK. With nowrap, a fixed 36px icon beside a long title in
       a ~86 CSS px header left the title a one-character column: the title
       wrapped to 11 one-char lines (header 560 device px tall), the warning
       collapsed to a slit and the destructive confirm was pushed 144px below
       the 800px viewport with no pointer scroll path. flex-wrap lets the
       title take its own FULL-WIDTH line whenever the row cannot host the
       icon plus the title's 10em basis (see .confirm-title), so the header
       stays compact at 320px/200% while remaining a single icon+title row
       on desktop. */
    flex-wrap: wrap;
    align-items: center;
    /* Fifth round (2026-11-08) allocation repair: the fourth-round paddings
       (16/20 header, 36px icon row, ~1.5 title pitch, 12/16 buttons at ~1.5
       pitch) priced an ordinary 4-line heading + complete long-label actions
       at 817 device px against a 736 px dialog budget, so the flex residual
       cut the FIRST title line mid-line at open (fullUI1950 blocking class).
       The reallocation below (tighter paddings, 20px icon, explicit 1.2/1.3
       line pitches) returns ~115 device px so the COMPLETE ordinary heading
       is readable on open with both actions complete in-viewport; long
       headings still degrade to the proven scrollable pinned header. */
    gap: 8px;
    padding: 8px 16px 0;
    /* T1: the header holds the dialog name — it must never scroll away when
       the BODY scrolls (the body is the scroll region; the header is pinned
       outside it). Fourth round refinement: with real caller titles the
       wrapped header is compact and never shrinks; only when a pathological
       heading would otherwise push the confirm action out of the viewport
       (the Stage11 T1 class, vertical form) does the dialog's flex
       distribution shrink the header — min-height:0 + overflow-y:auto then
       turn it into a scrollable pinned region, so the COMPLETE heading stays
       pointer-reachable while both actions remain in the viewport. The body
       carries flex-shrink:1000 (below) so it absorbs essentially ALL
       shrinkage first: the header only ever shrinks once the body has fully
       collapsed, which never happens for real caller content. */
    flex-shrink: 1;
    /* Extra round (2026-11-07): as a flex child of the dialog column the
       header's automatic minimum size is its content width; without min-width:0
       a long unbreakable title widens the header past the dialog box and
       overflow:hidden clips the heading at 320px/200%. */
    min-width: 0;
    /* Fourth round whole-dialog guard, paired with flex-shrink above. A
       percentage max-height was tried and does NOT resolve here (the dialog's
       height is auto — capped by its own max-height — so child percentages
       compute to none); the flex distribution is what actually bounds the
       header, zoom-invariantly, exactly like the dialog's own max-height:100%
       cap. overscroll-behavior keeps header wheel scrolls from chaining to
       the backdrop. */
    min-height: 0;
    overflow-y: auto;
    overscroll-behavior: contain;
  }

  .confirm-icon {
    font-size: 15px;
    width: 20px;
    height: 20px;
    display: flex;
    align-items: center;
    justify-content: center;
    border-radius: 50%;
    background-color: var(--bg-tertiary);
    flex-shrink: 0;
  }

  .confirm-icon.danger {
    background-color: var(--danger-bg);
    color: var(--danger-text);
  }

  .confirm-title {
    font-size: 16px;
    font-weight: 600;
    color: var(--text-primary);
    /* Extra round (2026-11-07): the title is a flex item; its automatic
       min-width (min-content = widest word) plus overflow-wrap:normal kept
       the header wider than the dialog, and overflow:hidden clipped the
       heading horizontally at 320px/200% (measured title right 358.2 vs
       dialog right 288, both themes, Trash and every shared caller mode).
       Same pattern as the warning body and action labels: let the item
       shrink and break anywhere, so the COMPLETE heading stays inside the
       dialog and readable. No ellipsis, no white-space constraint — the
       whole title must be readable, wrapping instead of clipping. */
    /* Fourth round (CODIE-R2-BLOCK1): flex-basis 10em instead of auto. With
       basis auto the wrapped title shared the row with the fixed 36px icon,
       leaving a one-character column (11 one-char lines, header 560 device
       px, confirm pushed below the viewport, no pointer scroll path). A 10em
       basis exceeds the icon's remainder in any narrow header, so with the
       header's flex-wrap:wrap the title moves to its own FULL-WIDTH line
       and wraps at the dialog's inner width instead of one character per
       line. On desktop the row still hosts icon + 10em, so the title stays
       beside the icon exactly as before. */
    flex: 1 1 10em;
    min-width: 0;
    overflow-wrap: anywhere;
    /* Fifth round (2026-11-08): explicit compact line pitch — the inherited
       ~1.5 pitch made a wrapped 4-line ordinary heading cost ~200 device px
       at 320px/200%; at 1.2 the complete heading fits the open header. */
    line-height: 1.2;
  }

  .confirm-body {
    padding: 8px 16px 10px;
    /* T1: the body is the dialog's scroll region (min-height:0 lets the
       flex child actually shrink below its content height). Fourth round:
       flex-shrink 1000 (vs the header's 1) makes the body absorb essentially
       all dialog-cap shrinkage before the header loses a single pixel, so
       normal dialogs keep a fully-visible pinned header while pathological
       overflow degrades to a scrollable header instead of unreachable
       actions. */
    flex: 1 1000 auto;
    min-height: 0;
    overflow-y: auto;
    overscroll-behavior: contain;
  }

  .confirm-body p {
    font-size: 13px;
    line-height: 1.6;
    /* T2 (Stage11 sealed gate): this is the irreversible-deletion warning —
       measured 3.321:1 light / 2.693:1 dark as --text-muted. Meaningful
       warning text uses --text-primary (15.4:1 / 9.7:1 on the dialog
       surface); muted is reserved for decorative/disabled chrome. */
    color: var(--text-primary);
    margin: 0;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }

  .confirm-body.tall {
    max-height: 50vh;
    overflow-y: auto;
  }

  .confirm-body.tall p {
    font-family: var(--font-mono, monospace);
    font-size: 12px;
    color: var(--text-primary);
    background: var(--bg-input);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 10px 12px;
  }

  .confirm-actions {
    display: flex;
    flex-wrap: wrap;
    border-top: 1px solid var(--border);
    /* T1: actions sit outside the scrollable body and never leave the
       viewport, whatever the zoom or message length. */
    flex-shrink: 0;
  }

  .confirm-actions button {
    flex: 1 1 auto;
    min-width: 0;
    max-width: 100%;
    padding: 6px 12px;
    font-size: 13px;
    line-height: 1.3;
    font-weight: 500;
    /* T4-sibling: long labels wrap instead of forcing the row wider than
       the 320px/200% viewport. */
    white-space: normal;
    overflow-wrap: anywhere;
    transition: background-color 0.15s ease;
  }

  .btn-cancel {
    color: var(--text-secondary);
    border-right: 1px solid var(--border);
  }

  .btn-cancel:hover {
    background-color: var(--bg-hover);
  }

  .btn-confirm {
    /* T2: the confirm action label measured 4.324:1 in the light theme as
       --accent on the dialog surface. Meaningful action text uses
       --text-primary; danger variants keep the danger color (4.5:1+ on the
       dialog surface in both themes) and 600 weight keeps the emphasis. */
    color: var(--text-primary);
    font-weight: 600;
  }

  .btn-confirm.danger {
    color: var(--danger-text);
  }

  .btn-confirm:hover {
    background-color: var(--bg-hover);
  }
</style>

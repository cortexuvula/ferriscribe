import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { useOcr } from '../composables/useOcr.svelte';
import {
  cancelLetterWriter,
  generateLetterFromDocument,
  type LetterWriterProgressPayload,
} from '../api/generation';
import { copyWithStatus } from '../utils/clipboard';
import { formatError, isTauriError } from '../types/errors';
import { OfflineCancelled } from '../api/invokeWithOfflineHandling';
import { toasts } from './toasts.svelte';

/**
 * Singleton store backing the Letter Writer tab.
 *
 * State lives here (not in the component) because the tab is conditionally
 * rendered with `{#if activeTab === 'letter_writer'}`, which unmounts the
 * component on every tab switch. Keeping the OCR'd source text, pasted text,
 * the structured fields, the writer's instructions, and the generated letter
 * here means a user can OCR a document, pop into another tab, and come back
 * without losing their work. The single `useOcr()` instance is owned here
 * too, so its batch token and any in-flight OCR (or generation) survive the
 * round trip.
 */
class LetterWriterStore {
  // Source document inputs + structured fields (persisted across tab switches).
  pastedText = $state('');
  recipient = $state('');
  letterType = $state('');
  tone = $state('Formal');
  reLine = $state('');
  userInstructions = $state('');

  // Generated letter (persisted so a tab switch mid-generation keeps the result
  // — the in-flight promise resolves into this field whenever it completes).
  output = $state('');

  // Transient generation/copy UI state.
  generating = $state(false);
  cancelling = $state(false);
  progress = $state<LetterWriterProgressPayload | null>(null);
  error = $state<string | null>(null);
  copyStatus = $state<'idle' | 'copying' | 'copied'>('idle');

  // Lifecycle handles for the active progress listener and copy reset timer.
  private progressUnlisten: UnlistenFn | null = null;
  private listenerEpoch = 0;
  private activeGenerationId = 0;
  private copyAbort: AbortController | null = null;

  // One OCR composable instance for the life of the app. Owned here so OCR'd
  // text and the batch token survive tab switches.
  readonly ocr = useOcr();

  // The source document sent to the backend: OCR'd text and pasted text are
  // both optional; when both are present they are joined into one document.
  documentText = $derived(
    [this.ocr.ocrTextDisplay.trim(), this.pastedText.trim()].filter(Boolean).join('\n\n'),
  );

  canGenerate = $derived(
    this.documentText.length > 0 && !this.generating && !this.ocr.ocrLoading,
  );

  progressText = $derived.by((): string | null => {
    if (!this.generating) return null;
    if (this.cancelling) return 'Cancelling…';
    const p = this.progress;
    if (!p) return 'Preparing…';
    if (p.phase === 'waiting') return p.statusMessage ?? 'Waiting for local AI server…';
    if (p.phase === 'thinking') {
      return p.thinkingTokens && p.thinkingTokens > 0
        ? `Thinking… ${p.thinkingTokens} tokens`
        : 'Thinking…';
    }
    if (p.phase === 'streaming') {
      if (p.tokensGenerated && p.tokensGenerated > 0) {
        if (p.elapsedMs && p.elapsedMs > 0) {
          const tps = (p.tokensGenerated / (p.elapsedMs / 1000)).toFixed(1);
          return `Writing… ${p.tokensGenerated} tokens · ${tps} tok/s`;
        }
        return `Writing… ${p.tokensGenerated} tokens`;
      }
      return 'Writing…';
    }
    if (p.phase === 'cancelled') return 'Cancelled';
    return 'Preparing…';
  });

  async attachProgressListener(): Promise<void> {
    this.detachProgressListener();
    const epoch = ++this.listenerEpoch;
    const genId = this.activeGenerationId;
    try {
      const unlisten = await listen<LetterWriterProgressPayload>(
        'letter-writer-progress',
        (event) => {
          if (epoch !== this.listenerEpoch || genId !== this.activeGenerationId) return;
          const payload = event.payload;
          if (
            payload.phase === 'completed' ||
            payload.phase === 'cancelled' ||
            payload.phase === 'error'
          ) {
            this.progress = null;
          } else {
            this.progress = payload;
          }
        },
      );
      if (epoch !== this.listenerEpoch || genId !== this.activeGenerationId || !this.generating) {
        unlisten();
      } else {
        this.progressUnlisten = unlisten;
      }
    } catch {
      // Event API may be unavailable in minimal test environments; generation still runs.
    }
  }

  detachProgressListener(): void {
    this.listenerEpoch++;
    const unlisten = this.progressUnlisten;
    this.progressUnlisten = null;
    unlisten?.();
  }

  async handleGenerate(): Promise<void> {
    if (!this.canGenerate) return;
    const genId = ++this.activeGenerationId;
    this.generating = true;
    this.cancelling = false;
    this.error = null;
    this.progress = null;
    await this.attachProgressListener();
    // NOTE: the previous letter is deliberately kept visible during
    // generation and only replaced on success — clearing it up-front
    // destroyed the user's letter (including manual edits) when the
    // request was cancelled (offline dialog) without producing anything.
    try {
      const letter = await generateLetterFromDocument(this.documentText, {
        recipient: this.recipient.trim() || undefined,
        letterType: this.letterType || undefined,
        tone: this.tone || undefined,
        reLine: this.reLine.trim() || undefined,
        userInstructions: this.userInstructions.trim() || undefined,
      });
      if (genId !== this.activeGenerationId) return;
      this.output = letter;
      toasts.success('Letter generated');
    } catch (e) {
      if (genId !== this.activeGenerationId) return;
      if (e instanceof OfflineCancelled) {
        // The offline dialog already informed the user; stay quiet (no banner).
        return;
      }
      if (isTauriError(e) && e.kind === 'Cancelled') {
        // User-initiated cancellation: no red error banner; previous output stays intact.
        return;
      }
      this.error = formatError(e) || 'Failed to generate letter';
    } finally {
      if (genId === this.activeGenerationId) {
        this.detachProgressListener();
        this.generating = false;
        this.cancelling = false;
        this.progress = null;
      }
    }
  }

  async handleCancel(): Promise<void> {
    if (!this.generating || this.cancelling) return;
    this.cancelling = true;
    try {
      await cancelLetterWriter();
    } catch (e) {
      this.cancelling = false;
      this.error = formatError(e) || 'Failed to cancel letter generation';
    }
  }

  async handleCopy(): Promise<void> {
    if (this.copyStatus !== 'idle' || !this.output) return;
    this.copyAbort?.abort();
    const controller = new AbortController();
    this.copyAbort = controller;
    await copyWithStatus({
      setStatus: (s) => (this.copyStatus = s),
      getText: () => this.output,
      signal: controller.signal,
    });
  }

  handleClearAll(): void {
    this.copyAbort?.abort();
    this.copyAbort = null;
    this.copyStatus = 'idle';
    this.ocr.clearOcr();
    this.pastedText = '';
    this.recipient = '';
    this.letterType = '';
    this.tone = 'Formal';
    this.reLine = '';
    this.userInstructions = '';
    this.output = '';
    this.error = null;
    this.progress = null;
  }
}

export const letterWriter = new LetterWriterStore();

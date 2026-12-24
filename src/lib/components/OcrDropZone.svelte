<script lang="ts">
  import { onDestroy } from 'svelte';
  import { open } from '@tauri-apps/plugin-dialog';
  import { sanitizedErr } from '../utils/sanitizedErr';
  import { anyOverlayOpen } from '../stores/overlay';

  /** Status of a single OCR-processed document chip. */
  export interface OcrFileStatus {
    id: string;
    filename: string;
    status: 'done' | 'loading' | 'error';
    pageCount: number;
    text?: string;
    path?: string;
    error?: string | null;
  }

  type Props = {
    ocrFiles: OcrFileStatus[];
    ocrText: string;
    ocrLoading: boolean;
    disabled?: boolean;
    onOcrFilesSelected: (paths: string[]) => void;
    onOcrTextChange: (text: string) => void;
    onRemoveOcrFile: (id: string) => void;
  };

  let {
    ocrFiles = [],
    ocrText = '',
    ocrLoading = false,
    disabled = false,
    onOcrFilesSelected = () => {},
    onOcrTextChange = () => {},
    onRemoveOcrFile = () => {},
  }: Props = $props();

  let isDragging = $state(false);
  let browsing = false;
  let destroyed = false;
  let unsupportedNotice = $state<string | null>(null);
  let noticeTimer: ReturnType<typeof setTimeout> | null = null;

  onDestroy(() => {
    destroyed = true;
    if (noticeTimer !== null) {
      clearTimeout(noticeTimer);
      noticeTimer = null;
    }
  });

  /// Allowed extensions for drop-path filtering (must match the browse dialog).
  const SUPPORTED_EXTENSIONS = new Set([
    'pdf',
    'png',
    'jpg',
    'jpeg',
    'bmp',
    'webp',
    'tiff',
    'tif',
    'txt',
    'md',
    'csv',
    'docx',
    'xlsx',
  ]);

  function getExtension(path: string): string {
    const base = path.split(/[/\\]/).pop() ?? path;
    const dot = base.lastIndexOf('.');
    if (dot <= 0 || dot === base.length - 1) return '';
    return base.slice(dot + 1).toLowerCase();
  }

  /// Partition dropped paths into supported and unsupported lists.
  function partitionSupported(paths: string[]): {
    supported: string[];
    unsupportedExts: string[];
  } {
    const supported: string[] = [];
    // eslint-disable-next-line svelte/prefer-svelte-reactivity -- transient dedup Set, not reactive state
    const unsupportedSet = new Set<string>();
    for (const p of paths) {
      const ext = getExtension(p);
      if (ext && SUPPORTED_EXTENSIONS.has(ext)) {
        supported.push(p);
      } else {
        unsupportedSet.add(ext ? `.${ext}` : 'no extension');
      }
    }
    return { supported, unsupportedExts: [...unsupportedSet] };
  }

  function showUnsupportedNotice(exts: string[], count: number) {
    if (noticeTimer !== null) {
      clearTimeout(noticeTimer);
      noticeTimer = null;
    }
    const label = count === 1 ? '1 unsupported file skipped' : `${count} unsupported files skipped`;
    unsupportedNotice = `${label} (${exts.join(', ')})`;
    noticeTimer = setTimeout(() => {
      unsupportedNotice = null;
      noticeTimer = null;
    }, 6000);
  }

  async function handleBrowse() {
    if (disabled || browsing) return;
    browsing = true;
    try {
      const selected = await open({
        multiple: true,
        filters: [
          {
            name: 'Documents',
            extensions: [...SUPPORTED_EXTENSIONS],
          },
        ],
      });
      if (!selected || disabled || destroyed) return;
      const paths = Array.isArray(selected) ? selected : [selected];
      onOcrFilesSelected(paths);
    } catch (e) {
      console.error('File picker failed:', sanitizedErr(e));
    } finally {
      browsing = false;
    }
  }

  $effect(() => {
    if (disabled) isDragging = false;
  });

  // Tauri v2 intercepts OS file drops at the window layer — HTML5 dragover/drop
  // events never receive real file paths. We use Tauri's native onDragDropEvent
  // instead, which delivers { paths } payloads directly.
  $effect(() => {
    let unlisten: (() => void) | undefined;
    let cleanup = false;

    (async () => {
      try {
        const { getCurrentWebview } = await import('@tauri-apps/api/webview');
        unlisten = await getCurrentWebview().onDragDropEvent((event) => {
          if (disabled || anyOverlayOpen()) {
            isDragging = false;
            return;
          }
          if (event.payload.type === 'over' || event.payload.type === 'enter') {
            isDragging = true;
          } else if (event.payload.type === 'leave') {
            isDragging = false;
          } else if (event.payload.type === 'drop') {
            isDragging = false;
            const paths = event.payload.paths;
            if (paths && paths.length > 0) {
              const { supported, unsupportedExts } = partitionSupported(paths);
              const skippedCount = paths.length - supported.length;
              if (skippedCount > 0) {
                showUnsupportedNotice(unsupportedExts, skippedCount);
              } else {
                unsupportedNotice = null;
              }
              if (supported.length > 0) {
                onOcrFilesSelected(supported);
              }
            }
          }
        });
        if (cleanup) unlisten?.();
      } catch (e) {
        if (!cleanup) {
          console.error('Drag-drop listener failed:', sanitizedErr(e));
        }
      }
    })();

    return () => {
      cleanup = true;
      unlisten?.();
    };
  });

  const errorFiles = $derived(ocrFiles.filter((f) => f.status === 'error' && f.error));
</script>

<div class="ocr-section">
  <div
    class="dropzone"
    class:dragging={isDragging && !disabled}
    class:disabled
    onclick={handleBrowse}
    role="button"
    tabindex={disabled ? -1 : 0}
    aria-disabled={disabled ? 'true' : undefined}
    onkeydown={(e) => {
      if (disabled) return;
      if (e.key === 'Enter' || e.key === ' ') {
        e.preventDefault();
        handleBrowse();
      }
    }}
  >
    <span class="dropzone-icon" aria-hidden="true">📎</span>
    <span class="dropzone-text">Drop documents here</span>
    <span class="dropzone-hint">
      or click to browse — PDF, PNG, JPG, DOCX, XLSX, TIFF, TXT — max 100 MB per file
    </span>
  </div>

  {#if unsupportedNotice}
    <div class="ocr-notice" role="status" aria-live="polite">{unsupportedNotice}</div>
  {/if}

  {#if ocrFiles.length > 0}
    <div class="ocr-files">
      {#each ocrFiles as file (file.id)}
        <span
          class="ocr-file-chip"
          class:chip-error={file.status === 'error'}
          title={file.status === 'error' ? (file.error ?? 'Extraction failed') : undefined}
        >
          <span class="chip-name">{file.filename}</span>
          {#if file.status === 'done'}
            <span class="chip-status" aria-hidden="true">✓ {file.pageCount}p</span>
          {:else if file.status === 'loading'}
            <span class="chip-status" aria-hidden="true">⏳</span>
          {:else}
            <span class="chip-status" aria-hidden="true">⚠</span>
          {/if}
          <button
            type="button"
            class="chip-remove"
            onclick={(e) => {
              e.stopPropagation();
              onRemoveOcrFile(file.id);
            }}
            {disabled}
            aria-label={`Remove ${file.filename}`}
          >
            ×
          </button>
        </span>
      {/each}
    </div>
  {/if}

  {#if errorFiles.length > 0}
    <div class="ocr-errors" role="alert">
      {#each errorFiles as ef (ef.id)}
        <div class="ocr-error-line">{ef.filename}: {ef.error}</div>
      {/each}
    </div>
  {/if}

  {#if ocrLoading}
    <div class="ocr-status" role="status" aria-live="polite">Extracting text…</div>
  {/if}

  {#if ocrText || ocrLoading}
    <details class="ocr-preview-details">
      <summary>Preview extracted text (editable)</summary>
      <textarea
        class="ocr-preview"
        aria-label="Extracted OCR text"
        placeholder="Extracted text will appear here…"
        value={ocrText}
        oninput={(e) => onOcrTextChange((e.currentTarget as HTMLTextAreaElement).value)}
        readonly={ocrLoading}
        {disabled}
        rows="6"></textarea>
    </details>
  {/if}
</div>

<style>
  .ocr-section {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding-top: 4px;
    border-top: 1px solid var(--border);
    margin-top: 4px;
  }

  .dropzone {
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 4px;
    padding: 20px;
    border: 2px dashed var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
    transition:
      border-color 0.15s ease,
      background-color 0.15s ease;
    text-align: center;
  }

  .dropzone:not(.disabled):hover,
  .dropzone:not(.disabled).dragging {
    border-color: var(--accent);
    background-color: var(--bg-hover);
  }

  .dropzone.disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .dropzone:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .dropzone.dragging {
    border-style: solid;
  }

  .dropzone-icon {
    font-size: 24px;
  }

  .dropzone-text {
    font-size: 13px;
    font-weight: 500;
    color: var(--text-secondary);
  }

  .dropzone-hint {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .ocr-notice {
    font-size: 12px;
    color: var(--warning-text);
    background-color: var(--warning-bg);
    padding: 4px 8px;
    border-radius: var(--radius-sm);
  }

  .ocr-files {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }

  .ocr-file-chip {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 3px 8px;
    border-radius: var(--radius-sm);
    background-color: var(--bg-hover);
    font-size: 12px;
    color: var(--text-secondary);
  }

  .ocr-file-chip.chip-error {
    background-color: var(--danger-bg);
    color: var(--danger-text);
  }

  .ocr-errors {
    display: flex;
    flex-direction: column;
    gap: 2px;
    font-size: 12px;
    color: var(--danger-text);
  }

  .chip-remove {
    background: none;
    border: none;
    color: inherit;
    cursor: pointer;
    font-size: 14px;
    line-height: 1;
    padding: 0 2px;
    opacity: 0.6;
  }

  .chip-remove:hover {
    opacity: 1;
  }

  .ocr-status {
    font-size: 12px;
    color: var(--text-secondary);
    font-style: italic;
  }

  .ocr-preview-details summary {
    cursor: pointer;
    font-size: 12px;
    color: var(--text-secondary);
    margin-bottom: 6px;
  }

  .ocr-preview {
    width: 100%;
    font-size: 13px;
    padding: 8px;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    background-color: var(--bg-input);
    color: var(--text-primary);
    resize: vertical;
    font-family: inherit;
  }
</style>

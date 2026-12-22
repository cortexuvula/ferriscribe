<script lang="ts">
  import { save as saveDialog } from '@tauri-apps/plugin-dialog';
  import {
    exportDocx,
    exportFhir,
    exportPdf,
    type DocumentExportType,
  } from '../api/export';
  import { toasts } from '../stores/toasts.svelte';
  import { sanitizedErr } from '../utils/sanitizedErr';

  interface Props {
    recordingId: string;
    exportType: DocumentExportType;
    patientName?: string | null;
    createdAt?: string | null;
    includeFhir?: boolean;
    disabled?: boolean;
  }

  const {
    recordingId,
    exportType,
    patientName = null,
    createdAt = null,
    includeFhir = false,
    disabled = false,
  }: Props = $props();

  const DOC_SLUGS: Record<DocumentExportType, string> = {
    soap: 'soap_note',
    referral: 'referral_letter',
    letter: 'patient_letter',
    synopsis: 'clinical_synopsis',
    peer_discussion: 'peer_discussion',
  };

  let open = $state(false);
  let exporting = $state(false);
  let menuRoot = $state<HTMLDivElement | null>(null);

  function sanitizeFilenameSegment(raw: string): string {
    const printable = Array.from(raw, (ch) => (ch.charCodeAt(0) < 0x20 ? ' ' : ch)).join('');
    return printable
      .replace(/[\\/:*?"<>|]+/g, ' ')
      .trim()
      .replace(/\s+/g, '_')
      .replace(/^[._-]+|[._-]+$/g, '')
      .slice(0, 48);
  }

  function formatLocalDate(iso: string | null | undefined): string | null {
    if (!iso) return null;
    const dt = new Date(iso);
    if (Number.isNaN(dt.getTime())) return null;
    const yyyy = dt.getFullYear();
    const mm = String(dt.getMonth() + 1).padStart(2, '0');
    const dd = String(dt.getDate()).padStart(2, '0');
    return `${yyyy}-${mm}-${dd}`;
  }

  function buildDefaultFilename(ext: 'pdf' | 'docx' | 'json', slugOverride?: string): string {
    const parts: string[] = [];
    if (patientName) {
      const safeName = sanitizeFilenameSegment(patientName);
      if (safeName) parts.push(safeName);
    }
    parts.push(slugOverride ?? DOC_SLUGS[exportType]);
    const datePart = formatLocalDate(createdAt);
    if (datePart) parts.push(datePart);
    return `${parts.join('_')}.${ext}`;
  }

  $effect(() => {
    if (!open) return;

    function handlePointerDown(event: PointerEvent) {
      if (menuRoot && !menuRoot.contains(event.target as Node)) {
        open = false;
      }
    }

    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === 'Escape') {
        open = false;
      }
    }

    window.addEventListener('pointerdown', handlePointerDown);
    window.addEventListener('keydown', handleKeyDown);
    return () => {
      window.removeEventListener('pointerdown', handlePointerDown);
      window.removeEventListener('keydown', handleKeyDown);
    };
  });

  function toggleMenu() {
    if (disabled || exporting) return;
    open = !open;
  }

  async function runExport(format: 'pdf' | 'docx' | 'fhir') {
    if (disabled || exporting) return;
    open = false;
    exporting = true;
    try {
      if (format === 'pdf') {
        const selected = await saveDialog({
          title: 'Export document as PDF',
          defaultPath: buildDefaultFilename('pdf'),
          filters: [{ name: 'PDF Document', extensions: ['pdf'] }],
        });
        if (!selected) return;
        await exportPdf(recordingId, exportType, selected);
        toasts.success('Exported as PDF');
      } else if (format === 'docx') {
        const selected = await saveDialog({
          title: 'Export document as Word (.docx)',
          defaultPath: buildDefaultFilename('docx'),
          filters: [{ name: 'Word Document', extensions: ['docx'] }],
        });
        if (!selected) return;
        await exportDocx(recordingId, exportType, selected);
        toasts.success('Exported as DOCX');
      } else {
        const selected = await saveDialog({
          title: 'Export as FHIR R4 Bundle (.json)',
          defaultPath: buildDefaultFilename('json', 'fhir_bundle'),
          filters: [{ name: 'FHIR R4 JSON', extensions: ['json'] }],
        });
        if (!selected) return;
        await exportFhir(recordingId, selected);
        toasts.success('Exported as FHIR R4 JSON');
      }
    } catch (e) {
      toasts.error(`Export failed: ${sanitizedErr(e)}`);
    } finally {
      exporting = false;
    }
  }
</script>

<div class="export-menu-root" bind:this={menuRoot}>
  <button
    type="button"
    class="btn-export-trigger"
    aria-haspopup="menu"
    aria-expanded={open}
    disabled={disabled || exporting}
    onclick={toggleMenu}
    title="Export this document to PDF, DOCX, or FHIR"
  >
    {#if exporting}
      Exporting…
    {:else}
      Export <span class="chevron" aria-hidden="true">▾</span>
    {/if}
  </button>

  {#if open}
    <div class="export-dropdown" role="menu" aria-label="Export format">
      <button
        type="button"
        class="export-option"
        role="menuitem"
        onclick={() => void runExport('pdf')}
      >
        Export PDF
      </button>
      <button
        type="button"
        class="export-option"
        role="menuitem"
        onclick={() => void runExport('docx')}
      >
        Export DOCX
      </button>
      {#if includeFhir}
        <button
          type="button"
          class="export-option"
          role="menuitem"
          onclick={() => void runExport('fhir')}
        >
          Export FHIR
        </button>
      {/if}
    </div>
  {/if}
</div>

<style>
  .export-menu-root {
    position: relative;
    display: inline-flex;
    flex-shrink: 0;
  }

  .btn-export-trigger {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 5px 12px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: var(--bg-tertiary, #374151);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    cursor: pointer;
    transition: background-color 0.15s ease, color 0.15s ease, border-color 0.15s ease;
  }

  .btn-export-trigger:hover:not(:disabled) {
    background-color: var(--bg-hover);
    color: var(--text-primary);
  }

  .btn-export-trigger:disabled {
    opacity: 0.6;
    cursor: not-allowed;
  }

  .chevron {
    font-size: 10px;
    line-height: 1;
    opacity: 0.8;
  }

  .export-dropdown {
    position: absolute;
    right: 0;
    top: calc(100% + 4px);
    min-width: 150px;
    padding: 4px;
    background-color: var(--bg-card, var(--bg-primary));
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    box-shadow: var(--shadow-md);
    z-index: 50;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .export-option {
    width: 100%;
    text-align: left;
    padding: 6px 10px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-primary);
    background: transparent;
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
    white-space: nowrap;
  }

  .export-option:hover,
  .export-option:focus-visible {
    background-color: var(--bg-hover);
    outline: none;
  }
</style>

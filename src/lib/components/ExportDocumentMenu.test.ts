// @vitest-environment jsdom
import { render, screen, cleanup } from '@testing-library/svelte';
import { fireEvent } from '@testing-library/dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const { mockSaveDialog, mockExportPdf, mockExportDocx, mockExportFhir, mockToasts } = vi.hoisted(
  () => ({
    mockSaveDialog: vi.fn(),
    mockExportPdf: vi.fn(),
    mockExportDocx: vi.fn(),
    mockExportFhir: vi.fn(),
    mockToasts: {
      success: vi.fn(),
      error: vi.fn(),
      add: vi.fn(),
    },
  }),
);

vi.mock('@tauri-apps/plugin-dialog', () => ({
  save: (...args: unknown[]) => mockSaveDialog(...args),
}));

vi.mock('../api/export', () => ({
  exportPdf: (...args: unknown[]) => mockExportPdf(...args),
  exportDocx: (...args: unknown[]) => mockExportDocx(...args),
  exportFhir: (...args: unknown[]) => mockExportFhir(...args),
}));

vi.mock('../stores/toasts.svelte', () => ({
  toasts: mockToasts,
}));

import ExportDocumentMenu from './ExportDocumentMenu.svelte';

describe('ExportDocumentMenu', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockSaveDialog.mockResolvedValue(null);
    mockExportPdf.mockResolvedValue([]);
    mockExportDocx.mockResolvedValue([]);
    mockExportFhir.mockResolvedValue([]);
  });

  afterEach(() => cleanup());

  it('shows PDF and DOCX options, plus FHIR only when includeFhir is true', async () => {
    const view = render(ExportDocumentMenu, {
      recordingId: 'rec-1',
      exportType: 'referral',
      includeFhir: false,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    expect(screen.getByRole('menuitem', { name: 'Export PDF' })).toBeTruthy();
    expect(screen.getByRole('menuitem', { name: 'Export DOCX' })).toBeTruthy();
    expect(screen.queryByRole('menuitem', { name: 'Export FHIR' })).toBeNull();

    view.unmount();
    render(ExportDocumentMenu, {
      recordingId: 'rec-1',
      exportType: 'soap',
      includeFhir: true,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    expect(screen.getByRole('menuitem', { name: 'Export PDF' })).toBeTruthy();
    expect(screen.getByRole('menuitem', { name: 'Export DOCX' })).toBeTruthy();
    expect(screen.getByRole('menuitem', { name: 'Export FHIR' })).toBeTruthy();
  });

  it('exports PDF via save dialog with sanitized default filename and shows success toast', async () => {
    mockSaveDialog.mockResolvedValue('/tmp/out.pdf');

    render(ExportDocumentMenu, {
      recordingId: 'rec-42',
      exportType: 'soap',
      patientName: 'Jane / Doe: Jr.',
      createdAt: '2026-09-12T12:00:00Z',
      includeFhir: true,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Export PDF' }));

    await vi.waitFor(() => {
      expect(mockExportPdf).toHaveBeenCalledWith('rec-42', 'soap', '/tmp/out.pdf');
      expect(mockToasts.success).toHaveBeenCalledWith('Exported as PDF');
    });
    expect(mockSaveDialog).toHaveBeenCalledWith(
      expect.objectContaining({
        filters: [{ name: 'PDF Document', extensions: ['pdf'] }],
      }),
    );
    const defaultPath = (mockSaveDialog.mock.calls[0]![0] as { defaultPath: string }).defaultPath;
    expect(defaultPath).toMatch(/^Jane_Doe_Jr_soap_note_\d{4}-\d{2}-\d{2}\.pdf$/);
  });

  it('exports DOCX and FHIR via save dialog and handles cancellation silently', async () => {
    mockSaveDialog.mockResolvedValueOnce('/tmp/note.docx').mockResolvedValueOnce('/tmp/bundle.json');

    render(ExportDocumentMenu, {
      recordingId: 'rec-7',
      exportType: 'soap',
      includeFhir: true,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Export DOCX' }));
    await vi.waitFor(() => {
      expect(mockExportDocx).toHaveBeenCalledWith('rec-7', 'soap', '/tmp/note.docx');
      expect(mockToasts.success).toHaveBeenCalledWith('Exported as DOCX');
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Export FHIR' }));
    await vi.waitFor(() => {
      expect(mockExportFhir).toHaveBeenCalledWith('rec-7', '/tmp/bundle.json');
      expect(mockToasts.success).toHaveBeenCalledWith('Exported as FHIR R4 JSON');
    });

    // Cancellation returns null -> no API call, no toast.
    vi.clearAllMocks();
    mockSaveDialog.mockResolvedValueOnce(null);
    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Export PDF' }));
    await vi.waitFor(() => {
      expect(mockSaveDialog).toHaveBeenCalledTimes(1);
      expect((screen.getByRole('button', { name: /Export/i }) as HTMLButtonElement).disabled).toBe(
        false,
      );
    });
    expect(mockExportPdf).not.toHaveBeenCalled();
    expect(mockToasts.success).not.toHaveBeenCalled();
    expect(mockToasts.error).not.toHaveBeenCalled();
  });

  it('shows busy state during export and reports errors via toast', async () => {
    let rejectExport!: (err: Error) => void;
    mockSaveDialog.mockResolvedValue('/tmp/fail.pdf');
    mockExportPdf.mockImplementation(
      () =>
        new Promise((_res, rej) => {
          rejectExport = rej;
        }),
    );

    render(ExportDocumentMenu, {
      recordingId: 'rec-9',
      exportType: 'letter',
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Export PDF' }));

    const busyBtn = screen.getByRole('button', { name: 'Exporting…' }) as HTMLButtonElement;
    expect(busyBtn.disabled).toBe(true);

    await vi.waitFor(() => {
      expect(mockExportPdf).toHaveBeenCalledWith('rec-9', 'letter', '/tmp/fail.pdf');
    });
    rejectExport(new Error('Disk full'));
    await vi.waitFor(() => {
      expect(mockToasts.error).toHaveBeenCalledWith('Export failed: unexpected error');
    });
    const readyBtn = screen.getByRole('button', { name: /Export/i }) as HTMLButtonElement;
    expect(readyBtn.disabled).toBe(false);
  });

  it('closes dropdown on Escape key', async () => {
    render(ExportDocumentMenu, {
      recordingId: 'rec-1',
      exportType: 'peer_discussion',
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    expect(screen.getByRole('menu')).toBeTruthy();

    await fireEvent.keyDown(window, { key: 'Escape' });
    expect(screen.queryByRole('menu')).toBeNull();
  });

  it('#87.7: snapshots recordingId and exportType before awaiting saveDialog so prop changes cannot misfile another patient', async () => {
    let resolveDialog!: (path: string | null) => void;
    mockSaveDialog.mockImplementationOnce(
      () => new Promise<string | null>((res) => (resolveDialog = res)),
    );

    const view = render(ExportDocumentMenu, {
      recordingId: 'patient-a',
      exportType: 'soap',
      patientName: 'Alice A',
      includeFhir: true,
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    await fireEvent.click(screen.getByRole('menuitem', { name: 'Export PDF' }));

    await vi.waitFor(() => expect(mockSaveDialog).toHaveBeenCalledTimes(1));

    // User/sync switches recording and tab while the OS save dialog is open.
    await view.rerender({
      recordingId: 'patient-b',
      exportType: 'referral',
      patientName: 'Bob B',
      includeFhir: false,
    });

    resolveDialog('/tmp/Alice_A_soap_note.pdf');

    await vi.waitFor(() => {
      expect(mockExportPdf).toHaveBeenCalledWith('patient-a', 'soap', '/tmp/Alice_A_soap_note.pdf');
    });
    expect(mockExportPdf).not.toHaveBeenCalledWith('patient-b', expect.anything(), expect.anything());
  });

  it('closes an open dropdown and shows disabledTitle when disabled becomes true', async () => {
    const view = render(ExportDocumentMenu, {
      recordingId: 'rec-1',
      exportType: 'soap',
      disabled: false,
      disabledTitle: 'Wait for edits to finish saving before exporting',
    });

    await fireEvent.click(screen.getByRole('button', { name: /Export/i }));
    expect(screen.getByRole('menu')).toBeTruthy();

    await view.rerender({
      recordingId: 'rec-1',
      exportType: 'soap',
      disabled: true,
      disabledTitle: 'Wait for edits to finish saving before exporting',
    });

    expect(screen.queryByRole('menu')).toBeNull();
    const trigger = screen.getByRole('button', { name: /Export/i }) as HTMLButtonElement;
    expect(trigger.disabled).toBe(true);
    expect(trigger.title).toBe('Wait for edits to finish saving before exporting');
  });
});

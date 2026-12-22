// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/svelte';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { LetterAudience } from '../../types/letterAudience';

const mockList = vi.fn();
const mockUpsert = vi.fn();
const mockDelete = vi.fn();
const mockConfirmDialog = vi.fn(async (_opts?: unknown) => true);

vi.mock('../../api/letterAudiences', () => ({
  listLetterAudiences: (...args: unknown[]) => mockList(...(args as [])),
  upsertLetterAudience: (...args: unknown[]) => mockUpsert(...(args as [LetterAudience])),
  deleteLetterAudience: (...args: unknown[]) => mockDelete(...(args as [string])),
}));

vi.mock('../../stores/confirm.svelte', () => ({
  confirmDialog: (...args: unknown[]) => mockConfirmDialog(...(args as [unknown])),
}));

import LetterAudiences from './LetterAudiences.svelte';

const PATIENT_AUDIENCE: LetterAudience = {
  id: '00000000-0000-0000-0000-000000000001',
  name: 'Patient',
  system_prompt: 'Write clearly for a patient.',
  user_template: null,
  is_builtin: true,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
};

const CUSTOM_AUDIENCE: LetterAudience = {
  id: '11111111-1111-1111-1111-111111111111',
  name: 'School Nurse',
  system_prompt: 'Write concisely for a school nurse.',
  user_template: 'Date: {time_date}\nType: {letter_type}\n{soap_note}',
  is_builtin: false,
  created_at: '2026-01-02T00:00:00Z',
  updated_at: '2026-01-02T00:00:00Z',
};

beforeEach(() => {
  vi.clearAllMocks();
  mockConfirmDialog.mockResolvedValue(true);
  mockList.mockResolvedValue([PATIENT_AUDIENCE, CUSTOM_AUDIENCE]);
});

afterEach(cleanup);

describe('LetterAudiences settings component', () => {
  it('renders built-in and custom audiences and surfaces store list errors in UI', async () => {
    const errSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    try {
      mockList.mockRejectedValueOnce({ kind: 'Database', message: 'Failed to query audiences table' });
      const view = render(LetterAudiences);
      await waitFor(() =>
        expect(screen.getByText('Failed to query audiences table')).toBeTruthy(),
      );
      view.unmount();

      render(LetterAudiences);
      await waitFor(() => expect(screen.getByText('Patient')).toBeTruthy());
      expect(screen.getByText('Built-in')).toBeTruthy();
      expect(screen.getByText('School Nurse')).toBeTruthy();
      expect(screen.getByRole('button', { name: 'View Prompt' })).toBeTruthy();
      expect(screen.getByRole('button', { name: 'Edit' })).toBeTruthy();
      expect(screen.getByRole('button', { name: 'Delete' })).toBeTruthy();
    } finally {
      errSpy.mockRestore();
    }
  });

  it('documents LLM user prompt template accurately including {time_date}, {soap_note}, and {letter_type}', async () => {
    render(LetterAudiences);
    await waitFor(() => expect(screen.getByText('School Nurse')).toBeTruthy());

    await fireEvent.click(screen.getByRole('button', { name: 'Add Custom Audience' }));
    const templateField = screen.getByLabelText(/User Template/i) as HTMLTextAreaElement;
    expect(templateField.placeholder).toContain('LLM user prompt');
    expect(screen.getByText('{letter_type}')).toBeTruthy();
    expect(screen.getByText('{soap_note}')).toBeTruthy();
    expect(screen.getByText('{time_date}')).toBeTruthy();
  });

  it('prevents deleting the audience currently being edited', async () => {
    render(LetterAudiences);
    await waitFor(() => expect(screen.getByText('School Nurse')).toBeTruthy());

    await fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    const deleteBtn = screen.getByRole('button', { name: 'Delete' }) as HTMLButtonElement;
    expect(deleteBtn.disabled).toBe(true);

    await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
    expect((screen.getByRole('button', { name: 'Delete' }) as HTMLButtonElement).disabled).toBe(false);
  });

  it('formats structured TauriError messages on save and delete failures', async () => {
    mockUpsert.mockRejectedValueOnce({ kind: 'Database', message: 'Audience name already exists' });
    render(LetterAudiences);
    await waitFor(() => expect(screen.getByText('School Nurse')).toBeTruthy());

    await fireEvent.click(screen.getByRole('button', { name: 'Add Custom Audience' }));
    await fireEvent.input(screen.getByLabelText('Name'), { target: { value: 'Insurer' } });
    await fireEvent.input(screen.getByLabelText('System Prompt'), { target: { value: 'Be formal.' } });
    await fireEvent.click(screen.getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(screen.getByText('Audience name already exists')).toBeTruthy());

    await fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));

    mockDelete.mockRejectedValueOnce({ kind: 'Database', message: 'Cannot delete locked audience' });
    await fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    await waitFor(() => expect(screen.getByText('Cannot delete locked audience')).toBeTruthy());
  });

  it('guards unsaved edits via confirmDiscard() and allows clean exits without prompting', async () => {
    const { component } = render(LetterAudiences);
    await waitFor(() => expect(screen.getByText('School Nurse')).toBeTruthy());

    // Clean state -> no confirmation dialog.
    expect(await component.confirmDiscard()).toBe(true);
    expect(mockConfirmDialog).not.toHaveBeenCalled();

    // Open editor without making changes -> still clean.
    await fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    expect(await component.confirmDiscard()).toBe(true);
    expect(mockConfirmDialog).not.toHaveBeenCalled();

    // Mutate name -> dirty -> prompts confirmation.
    await fireEvent.input(screen.getByLabelText('Name'), { target: { value: 'School Nurse Updated' } });
    mockConfirmDialog.mockResolvedValueOnce(false);
    expect(await component.confirmDiscard()).toBe(false);
    expect(mockConfirmDialog).toHaveBeenCalledWith(
      expect.objectContaining({ title: 'Discard audience changes?' }),
    );
  });
});

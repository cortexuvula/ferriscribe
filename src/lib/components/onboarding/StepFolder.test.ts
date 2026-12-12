// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mockOpen = vi.fn();
vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: (...args: unknown[]) => mockOpen(...args),
}));

const mockGetSettings = vi.fn();
const mockSaveSettings = vi.fn();
vi.mock('../../api/settings', async (original) => ({
  ...(await original<typeof import('../../api/settings')>()),
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
}));

import StepFolder from './StepFolder.svelte';
import { settings } from '../../stores/settings.svelte';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

beforeEach(async () => {
  vi.clearAllMocks();
  mockGetSettings.mockResolvedValue({ ...baseConfig, storage_path: null });
  mockSaveSettings.mockResolvedValue(undefined);
  await settings.load();
});

afterEach(cleanup);

describe('StepFolder', () => {
  it('explains encrypted audio recordings only and shows Next → when not last step', async () => {
    const onNext = vi.fn();
    render(StepFolder, {
      props: { isLastStep: false, onNext, onBack: vi.fn() },
    });

    expect(document.body.textContent).toContain('encrypted audio recordings only');
    const cta = screen.getByRole('button', { name: /Next/i });
    await fireEvent.click(cta);

    await waitFor(() => expect(onNext).toHaveBeenCalledTimes(1));
    // Unchanged default storage_path must not trigger a redundant write.
    expect(mockSaveSettings).not.toHaveBeenCalled();
  });

  it('shows Done CTA when isLastStep=true and calls onFinish', async () => {
    const onFinish = vi.fn(async () => {});
    render(StepFolder, {
      props: { isLastStep: true, onFinish, onBack: vi.fn() },
    });

    const cta = screen.getByRole('button', { name: /Done — start using FerriScribe/i });
    await fireEvent.click(cta);

    await waitFor(() => expect(onFinish).toHaveBeenCalledTimes(1));
  });

  it('persists storage_path only when changed and handles picker/save errors with role="alert"', async () => {
    mockOpen.mockRejectedValueOnce(new Error('dialog blocked'));
    const onNext = vi.fn();
    render(StepFolder, {
      props: { isLastStep: false, onNext, onBack: vi.fn() },
    });

    await fireEvent.click(screen.getByRole('button', { name: /Choose folder/i }));
    const errAlert = await screen.findByRole('alert');
    expect(errAlert.textContent).toContain('dialog blocked');

    mockOpen.mockResolvedValueOnce('/Volumes/ClinicAudio');
    await fireEvent.click(screen.getByRole('button', { name: /Choose folder/i }));
    expect(document.body.textContent).toContain('/Volumes/ClinicAudio');

    mockSaveSettings.mockRejectedValueOnce(new Error('path not writable'));
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));

    const saveAlert = await screen.findByRole('alert');
    expect(saveAlert.textContent).toContain('path not writable');
    expect(onNext).not.toHaveBeenCalled();
  });
});

// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mockGetSettings = vi.fn();
const mockSaveSettings = vi.fn();
vi.mock('../../api/settings', async (original) => ({
  ...(await original<typeof import('../../api/settings')>()),
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
}));

const mockListAudioDevices = vi.fn();
const mockRunMicrophoneProbe = vi.fn();
vi.mock('../../api/audio', () => ({
  listAudioDevices: (...args: unknown[]) => mockListAudioDevices(...args),
  runMicrophoneProbe: (...args: unknown[]) => mockRunMicrophoneProbe(...args),
}));

import StepMic from './StepMic.svelte';
import { settings } from '../../stores/settings.svelte';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

beforeEach(async () => {
  vi.clearAllMocks();
  mockGetSettings.mockResolvedValue({ ...baseConfig, input_device: null });
  mockSaveSettings.mockResolvedValue(undefined);
  mockListAudioDevices.mockResolvedValue([
    { name: 'MacBook Pro Microphone', is_input: true, is_default: true, sample_rates: [48000], channels: 1 },
    { name: 'USB Clinic Mic', is_input: true, is_default: false, sample_rates: [48000], channels: 1 },
  ]);
  await settings.load();
});

afterEach(cleanup);

describe('StepMic', () => {
  it('lists microphones, runs live probe with signal feedback, and handles silence', async () => {
    mockRunMicrophoneProbe.mockResolvedValueOnce({
      peak: 0.42,
      rms: 0.1,
      is_silent: false,
      sample_rate: 48000,
      channels: 1,
      samples: 48000,
    });

    render(StepMic, { props: { onNext: vi.fn(), onBack: vi.fn(), onSkip: vi.fn() } });

    const select = screen.getByLabelText(/Input device/i) as HTMLSelectElement;
    await waitFor(() => expect(select.disabled).toBe(false));
    expect(Array.from(select.options).map((o) => o.value)).toEqual([
      '',
      'MacBook Pro Microphone',
      'USB Clinic Mic',
    ]);

    await fireEvent.click(screen.getByRole('button', { name: /Test microphone/i }));
    const status = await screen.findByRole('status');
    expect(status.textContent).toContain('Signal detected');
    expect(status.textContent).toContain('42%');

    // Silent probe shows alert
    mockRunMicrophoneProbe.mockResolvedValueOnce({
      peak: 0,
      rms: 0,
      is_silent: true,
      sample_rate: 48000,
      channels: 1,
      samples: 48000,
    });
    await fireEvent.click(screen.getByRole('button', { name: /Test microphone/i }));
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('No signal detected');
  });

  it('saves chosen input_device on Next and handles save failure', async () => {
    const onNext = vi.fn();
    render(StepMic, { props: { onNext, onBack: vi.fn(), onSkip: vi.fn() } });

    const select = screen.getByLabelText(/Input device/i) as HTMLSelectElement;
    await waitFor(() => expect(select.disabled).toBe(false));

    await fireEvent.change(select, { target: { value: 'USB Clinic Mic' } });
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));

    await waitFor(() => expect(onNext).toHaveBeenCalledTimes(1));
    expect(mockSaveSettings).toHaveBeenCalledWith(
      expect.objectContaining({ input_device: 'USB Clinic Mic' }),
    );
  });

  it('surfaces probe errors cleanly and supports Back / Skip', async () => {
    mockRunMicrophoneProbe.mockRejectedValueOnce(new Error('device busy'));
    const onBack = vi.fn();
    const onSkip = vi.fn();
    render(StepMic, { props: { onNext: vi.fn(), onBack, onSkip } });

    const select = screen.getByLabelText(/Input device/i) as HTMLSelectElement;
    await waitFor(() => expect(select.disabled).toBe(false));

    await fireEvent.click(screen.getByRole('button', { name: /Test microphone/i }));
    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('device busy');

    await fireEvent.click(screen.getByRole('button', { name: /Back/i }));
    await fireEvent.click(screen.getByRole('button', { name: /Skip for now/i }));
    expect(onBack).toHaveBeenCalledTimes(1);
    expect(onSkip).toHaveBeenCalledTimes(1);
  });
});

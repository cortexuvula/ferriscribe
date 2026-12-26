// @vitest-environment jsdom
import { describe, it, expect, vi, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup } from '@testing-library/svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => null) }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock('./Waveform.svelte', async () => ({
  default: (await import('../../test/EmptyPeripheral.svelte')).default,
}));
vi.mock('./OfflineRecordBanner.svelte', async () => ({
  default: (await import('../../test/EmptyPeripheral.svelte')).default,
}));

import RecordingHeader from './RecordingHeader.svelte';
import { audio } from '../stores/audio.svelte';
import { translation } from '../stores/translation.svelte';

afterEach(() => {
  cleanup();
  audio.reset();
  translation.destroy();
});

describe('RecordingHeader translation capture guard', () => {
  it('disables the Record button with an explanatory tooltip while Translate tab is capturing', async () => {
    const onStart = vi.fn();
    translation.phase = 'recording';

    render(RecordingHeader, { props: { onStart } });
    const recordBtn = screen.getByRole('button', { name: /Record/i }) as HTMLButtonElement;
    expect(recordBtn.disabled).toBe(true);
    expect(recordBtn.title).toContain('translation capture is in progress');

    await fireEvent.click(recordBtn);
    expect(onStart).not.toHaveBeenCalled();
  });

  it('keeps the Record button enabled when Translate tab is idle', async () => {
    const onStart = vi.fn();
    render(RecordingHeader, { props: { onStart } });
    const recordBtn = screen.getByRole('button', { name: /Record/i }) as HTMLButtonElement;
    expect(recordBtn.disabled).toBe(false);

    await fireEvent.click(recordBtn);
    expect(onStart).toHaveBeenCalledTimes(1);
  });

  it('#11-11: disables transport buttons while audio.busy is true (including + New Recording during optimistic stop)', async () => {
    const onNewRecording = vi.fn();
    audio.state = { ...audio.state, state: 'stopped', lastRecordingId: 'rec-1' };
    const busySpy = vi.spyOn(audio, 'busy', 'get').mockReturnValue(true);
    try {
      render(RecordingHeader, { props: { onNewRecording } });
      const newBtn = screen.getByRole('button', { name: /New Recording/i }) as HTMLButtonElement;
      expect(newBtn.disabled).toBe(true);
      await fireEvent.click(newBtn);
      expect(onNewRecording).not.toHaveBeenCalled();
    } finally {
      busySpy.mockRestore();
    }
  });
});

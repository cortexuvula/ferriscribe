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
import { translation } from '../stores/translation.svelte';

afterEach(() => {
  cleanup();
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
});

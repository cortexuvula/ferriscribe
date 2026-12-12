// @vitest-environment jsdom
import { cleanup, render, screen, fireEvent } from '@testing-library/svelte';
import { afterEach, describe, expect, it, vi } from 'vitest';
import StepMode from './StepMode.svelte';

describe('StepMode.svelte', () => {
  afterEach(() => cleanup());

  it('renders 3 mode cards, highlights selectedMode, and wires onSelect/onBack/onSkipAll', async () => {
    const onSelect = vi.fn();
    const onBack = vi.fn();
    const onSkipAll = vi.fn();

    render(StepMode, {
      selectedMode: 'server',
      onSelect,
      onBack,
      onSkipAll,
    });

    const localBtn = screen.getByRole('button', { name: /This computer only/i });
    const serverBtn = screen.getByRole('button', { name: /Connect to clinic's Office Server/i });
    const hostBtn = screen.getByRole('button', {
      name: /Set up this computer as the clinic's Office Server/i,
    });
    const backBtn = screen.getByRole('button', { name: /Back/i });
    const skipBtn = screen.getByRole('button', { name: /Skip remaining setup/i });

    expect(serverBtn.getAttribute('aria-pressed')).toBe('true');
    expect(localBtn.getAttribute('aria-pressed')).toBe('false');
    expect(hostBtn.getAttribute('aria-pressed')).toBe('false');

    for (const btn of [localBtn, serverBtn, hostBtn, backBtn, skipBtn]) {
      expect(btn.getAttribute('type')).toBe('button');
    }

    await fireEvent.click(localBtn);
    await fireEvent.click(serverBtn);
    await fireEvent.click(hostBtn);
    expect(onSelect).toHaveBeenNthCalledWith(1, 'local');
    expect(onSelect).toHaveBeenNthCalledWith(2, 'server');
    expect(onSelect).toHaveBeenNthCalledWith(3, 'host');

    await fireEvent.click(backBtn);
    expect(onBack).toHaveBeenCalledOnce();

    await fireEvent.click(skipBtn);
    expect(onSkipAll).toHaveBeenCalledOnce();
  });
});

// @vitest-environment jsdom
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { invoke } from '@tauri-apps/api/core';
import DatabaseSecurity from './DatabaseSecurity.svelte';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

describe('DatabaseSecurity', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('discloses retained plaintext recovery copies and refreshes status after confirmed retirement', async () => {
    let retired = false;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === 'database_encryption_status') {
        return {
          state: 'encrypted',
          key_present: true,
          retained_plaintext_recovery_count: retired ? 0 : 2,
          has_retained_plaintext_recovery: !retired,
        };
      }
      if (cmd === 'retire_plaintext_recovery_copies') {
        retired = true;
        return { retired_count: 2 };
      }
      return null;
    });

    render(DatabaseSecurity);

    await waitFor(() => {
      expect(
        screen.getByText(/2 retained plaintext recovery files on disk/i),
      ).toBeTruthy();
    });

    // Must not show the unqualified clean encrypted pill while plaintext remains.
    expect(screen.queryByText(/^✓ Encrypted \(key in OS keychain\)$/)).toBeNull();

    // First click reveals explicit confirmation button without invoking retirement yet.
    await fireEvent.click(screen.getByRole('button', { name: /retire plaintext recovery copies/i }));
    expect(invoke).not.toHaveBeenCalledWith('retire_plaintext_recovery_copies');

    // Confirming triggers retirement and refreshes status to clean encrypted.
    await fireEvent.click(screen.getByRole('button', { name: /confirm permanent deletion/i }));

    await waitFor(() => {
      expect(invoke).toHaveBeenCalledWith('retire_plaintext_recovery_copies');
      expect(screen.getByText('✓ Encrypted (key in OS keychain)')).toBeTruthy();
    });
  });

  it('discloses retained plaintext copies even when keychain key is missing while gating retirement', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      if (cmd === 'database_encryption_status') {
        return {
          state: 'encrypted',
          key_present: false,
          retained_plaintext_recovery_count: 2,
          has_retained_plaintext_recovery: true,
        };
      }
      return null;
    });

    render(DatabaseSecurity);

    await waitFor(() => {
      expect(
        screen.getByText(/2 retained plaintext recovery files still on disk/i),
      ).toBeTruthy();
    });
    expect(
      screen.getByText(/restore os keychain access and verify the live encrypted database/i),
    ).toBeTruthy();
    expect(
      screen.queryByRole('button', { name: /retire plaintext recovery copies/i }),
    ).toBeNull();
  });
});

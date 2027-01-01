// @vitest-environment jsdom
/**
 * ConfirmDialog — ARIA contract (trash-restore D9).
 *
 * Facts pinned:
 *   - Default role is 'alertdialog' (every existing caller unchanged).
 *   - role='dialog' is selectable for message-heavy prompts.
 *   - The dialog is aria-modal, and aria-describedby points at the body
 *     element (whose id is unique per instance, so stacked dialogs don't
 *     cross-reference each other's bodies).
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { render, screen, cleanup } from '@testing-library/svelte';
import ConfirmDialog from './ConfirmDialog.svelte';

beforeEach(cleanup);

describe('ConfirmDialog — ARIA', () => {
  it('defaults to role=alertdialog with aria-modal', () => {
    render(ConfirmDialog, {
      open: true,
      title: 'Move recording to Trash?',
      message: 'You can restore this recording from Trash for 30 days.',
      onConfirm: () => {},
      onCancel: () => {},
    });
    const dialog = screen.getByRole('alertdialog');
    expect(dialog.getAttribute('aria-modal')).toBe('true');
  });

  it('role is configurable (dialog) for non-alert prompts', () => {
    render(ConfirmDialog, {
      open: true,
      role: 'dialog',
      title: 'Restore by deletion date',
      message: 'long explanatory copy',
      onConfirm: () => {},
      onCancel: () => {},
    });
    expect(screen.getByRole('dialog')).toBeTruthy();
    expect(screen.queryByRole('alertdialog')).toBeNull();
  });

  it('aria-describedby references the body element', () => {
    render(ConfirmDialog, {
      open: true,
      title: 'T',
      message: 'the described body copy',
      onConfirm: () => {},
      onCancel: () => {},
    });
    const dialog = screen.getByRole('alertdialog');
    const describedBy = dialog.getAttribute('aria-describedby');
    expect(describedBy).toBeTruthy();
    const body = document.getElementById(describedBy!);
    expect(body?.textContent).toBe('the described body copy');
  });

  it('stacked instances get distinct body ids (no cross-referencing)', () => {
    const onConfirm = vi.fn();
    const onCancel = vi.fn();
    render(ConfirmDialog, {
      open: true,
      title: 'First',
      message: 'first body',
      onConfirm,
      onCancel,
    });
    render(ConfirmDialog, {
      open: true,
      title: 'Second',
      message: 'second body',
      onConfirm,
      onCancel,
    });
    const dialogs = screen.getAllByRole('alertdialog');
    const id1 = dialogs[0].getAttribute('aria-describedby');
    const id2 = dialogs[1].getAttribute('aria-describedby');
    expect(id1).not.toBe(id2);
    expect(document.getElementById(id1!)?.textContent).toBe('first body');
    expect(document.getElementById(id2!)?.textContent).toBe('second body');
  });
});

// ── Stage13 T1: consent stays complete and actionable under long content ───
// The rendered gate owns reachability proof; these pin that the reflow
// repair changed only layout, never the consent contract: the full warning
// text stays in the described body and BOTH actions stay real buttons in
// source order (Cancel first = safe focus), for every existing caller mode.
describe('ConfirmDialog — long content and caller modes (Stage13 T1)', () => {
  it('a very long destructive warning keeps title, full body text and both actions', () => {
    const longWarning = 'This permanently deletes every recording in Trash.'.repeat(40);
    render(ConfirmDialog, {
      open: true,
      title: 'Permanently delete all 2 recordings in Trash?',
      message: longWarning,
      confirmLabel: 'Purge 2 recordings now',
      onConfirm: () => {},
      onCancel: () => {},
    });
    expect(screen.getByRole('alertdialog').getAttribute('aria-label'))
      .toBe('Permanently delete all 2 recordings in Trash?');
    const describedBy = screen.getByRole('alertdialog').getAttribute('aria-describedby')!;
    expect(document.getElementById(describedBy)?.textContent).toBe(longWarning);
    const buttons = screen.getAllByRole('button');
    expect(buttons.map((b) => b.textContent)).toEqual(['Cancel', 'Purge 2 recordings now']);
  });

  it('confirmOnly mode hides Cancel and keeps the (Close) action — unchanged', () => {
    render(ConfirmDialog, {
      open: true,
      confirmOnly: true,
      title: 'Done',
      message: 'body copy',
      onConfirm: () => {},
      onCancel: () => {},
    });
    expect(screen.queryByRole('button', { name: 'Cancel' })).toBeNull();
    expect(screen.getByRole('button', { name: 'Close' })).toBeTruthy();
  });

  it('tallBody mode still renders the full monospace body copy', () => {
    const body = 'line-one\nline-two\nline-three';
    render(ConfirmDialog, {
      open: true,
      tallBody: true,
      title: 'Stored prompt',
      message: body,
      onConfirm: () => {},
      onCancel: () => {},
    });
    const describedBy = screen.getByRole('alertdialog').getAttribute('aria-describedby')!;
    expect(document.getElementById(describedBy)?.textContent).toBe(body);
    expect(screen.getByRole('button', { name: 'Delete' })).toBeTruthy();
  });

  it('restores focus to explicit restoreFocusTo target even when document.activeElement was body on mount, and marks icon aria-hidden', () => {
    const invoker = document.createElement('button');
    invoker.textContent = 'Invoker';
    document.body.appendChild(invoker);
    document.body.focus();

    const { unmount } = render(ConfirmDialog, {
      open: true,
      title: 'Purge?',
      message: 'Confirm purge.',
      restoreFocusTo: invoker,
      onConfirm: () => {},
      onCancel: () => {},
    });

    const icon = document.querySelector('.confirm-icon');
    expect(icon?.getAttribute('aria-hidden')).toBe('true');
    expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Cancel' }));

    unmount();
    expect(document.activeElement).toBe(invoker);
    invoker.remove();
  });
});

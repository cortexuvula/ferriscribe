// @vitest-environment jsdom
/**
 * ChatMessage — tests for role headers, markdown & XSS safety, tool call badges,
 * truncation notice, and copy-button lifecycle (success, failure, unmount cleanup).
 */
import { it, expect, vi, describe, beforeEach, afterEach } from 'vitest';
import { render, screen, fireEvent, cleanup, waitFor } from '@testing-library/svelte';
import ChatMessage from './ChatMessage.svelte';
import type { ChatMessage as ChatMessageType } from '../types';

const writeTextMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/plugin-clipboard-manager', () => ({
  writeText: writeTextMock,
}));

type ChatMessageProp = ChatMessageType & { truncated?: boolean };

function msg(overrides: Partial<ChatMessageProp>): ChatMessageProp {
  return {
    id: 'm1',
    role: 'assistant',
    content: 'Take the antibiotics with food.',
    timestamp: new Date('2026-09-01T10:00:00Z').toISOString(),
    ...overrides,
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  vi.spyOn(console, 'error').mockImplementation(() => {});
});

afterEach(() => {
  vi.useRealTimers();
  cleanup();
});

describe('ChatMessage', () => {
  it('copies the assistant content and confirms', async () => {
    writeTextMock.mockResolvedValue(undefined);
    render(ChatMessage, { props: { message: msg({}) } });

    const btn = screen.getByRole('button', { name: 'Copy response' });
    await fireEvent.click(btn);

    expect(writeTextMock).toHaveBeenCalledWith('Take the antibiotics with food.');
    expect(screen.getByText('Copied ✓')).toBeTruthy();
  });

  it('Imp #11: shows copy-failed feedback when clipboard write rejects', async () => {
    writeTextMock.mockRejectedValue(new Error('clipboard unavailable'));
    render(ChatMessage, { props: { message: msg({}) } });

    const btn = screen.getByRole('button', { name: 'Copy response' });
    await fireEvent.click(btn);

    await waitFor(() => expect(screen.getByText('Copy failed')).toBeTruthy());
  });

  it('L8: aborts copy reset timer cleanly on unmount without throwing', async () => {
    vi.useFakeTimers();
    writeTextMock.mockResolvedValue(undefined);
    const { unmount } = render(ChatMessage, { props: { message: msg({}) } });

    await fireEvent.click(screen.getByRole('button', { name: 'Copy response' }));
    await Promise.resolve();
    unmount();

    // Advancing past the 2000ms reset duration after unmount must not error.
    expect(() => vi.advanceTimersByTime(3000)).not.toThrow();
  });

  it('renders no copy button on user messages', () => {
    render(ChatMessage, { props: { message: msg({ role: 'user' }) } });
    expect(screen.queryByRole('button', { name: 'Copy response' })).toBeNull();
  });

  it('renders no copy button on empty assistant content', () => {
    render(ChatMessage, { props: { message: msg({ content: '' }) } });
    expect(screen.queryByRole('button', { name: 'Copy response' })).toBeNull();
  });

  it('renders roleName for You, Assistant, and custom agent names', () => {
    const r1 = render(ChatMessage, { props: { message: msg({ role: 'user' }) } });
    expect(r1.getByText('You')).toBeTruthy();
    r1.unmount();

    const r2 = render(ChatMessage, { props: { message: msg({ role: 'assistant' }) } });
    expect(r2.getByText('Assistant')).toBeTruthy();
    r2.unmount();

    const r3 = render(ChatMessage, {
      props: { message: msg({ role: 'assistant', agent: 'MedicationAgent' }) },
    });
    expect(r3.getByText('MedicationAgent')).toBeTruthy();
  });

  it('renders tool_calls badges with duration tooltips', () => {
    const { container } = render(ChatMessage, {
      props: {
        message: msg({
          tool_calls: [
            {
              tool_name: 'icd_lookup',
              arguments: {},
              result: { content: '401.9', is_error: false },
              duration_ms: 42,
            },
          ],
        }),
      },
    });
    const badge = container.querySelector('.tool-badge');
    expect(badge?.textContent).toContain('icd_lookup');
    expect(badge?.getAttribute('title')).toBe('Duration: 42ms');
  });

  it('Imp #4: renders truncation warning when message.truncated is true', () => {
    render(ChatMessage, { props: { message: msg({ truncated: true }) } });
    expect(screen.getByRole('status').textContent).toContain('truncated');
  });

  it('Imp #18: renders assistant markdown safely and escapes raw HTML/XSS payloads as literal text', () => {
    const { container } = render(ChatMessage, {
      props: {
        message: msg({
          content: '**Assessment**: <script>alert(1)</script> <img src=x onerror=alert(1)>',
        }),
      },
    });
    expect(container.querySelector('strong')?.textContent).toBe('Assessment');
    expect(container.querySelector('script')).toBeNull();
    expect(container.querySelector('img')).toBeNull();
    expect(container.textContent).toContain('<script>alert(1)</script>');
  });
});

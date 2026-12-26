// @vitest-environment jsdom
/**
 * Waveform — theme reactivity, HiDPI lineWidth scaling, and live status color shift.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';
import { flushSync } from 'svelte';

const mockAudio = vi.hoisted(() => ({
  state: {
    state: 'idle' as 'idle' | 'recording' | 'paused' | 'stopped',
  },
  waveformData: [0.5, 0.8] as number[],
}));

vi.mock('../stores/audio.svelte', () => ({
  audio: mockAudio,
}));

import { theme } from '../stores/theme.svelte';
import Waveform from './Waveform.svelte';

function createMockContext() {
  const fillStyles: string[] = [];
  let currentFill = '';
  const ctx = {
    get fillStyle() {
      return currentFill;
    },
    set fillStyle(v: string) {
      currentFill = v;
      fillStyles.push(v);
    },
    strokeStyle: '',
    lineWidth: 0,
    fillRect: vi.fn(),
    beginPath: vi.fn(),
    moveTo: vi.fn(),
    lineTo: vi.fn(),
    stroke: vi.fn(),
    _fillStyles: fillStyles,
  };
  return ctx;
}

describe('Waveform', () => {
  let mockCtx: ReturnType<typeof createMockContext>;
  let origGetContext: typeof HTMLCanvasElement.prototype.getContext;
  let origResizeObserver: typeof globalThis.ResizeObserver;
  let origGetComputedStyle: typeof window.getComputedStyle;
  let origDpr: PropertyDescriptor | undefined;

  const cssVars: Record<string, string> = {
    '--bg-tertiary': '#2c2e33',
    '--border': '#373a40',
    '--accent': '#5c7cfa',
    '--danger': '#ff6b6b',
    '--warning': '#fcc419',
  };

  beforeEach(() => {
    mockAudio.state.state = 'idle';
    mockAudio.waveformData = [0.5, 0.8];
    theme.set('dark');

    mockCtx = createMockContext();
    origGetContext = HTMLCanvasElement.prototype.getContext;
    HTMLCanvasElement.prototype.getContext = vi.fn(() => mockCtx) as unknown as typeof HTMLCanvasElement.prototype.getContext;

    origResizeObserver = globalThis.ResizeObserver;
    globalThis.ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    };

    origGetComputedStyle = window.getComputedStyle;
    window.getComputedStyle = vi.fn(
      () =>
        ({
          getPropertyValue: (prop: string) => cssVars[prop] ?? '',
        }) as unknown as CSSStyleDeclaration,
    );

    origDpr = Object.getOwnPropertyDescriptor(window, 'devicePixelRatio');
    Object.defineProperty(window, 'devicePixelRatio', {
      configurable: true,
      value: 2,
    });
  });

  afterEach(() => {
    cleanup();
    HTMLCanvasElement.prototype.getContext = origGetContext;
    globalThis.ResizeObserver = origResizeObserver;
    window.getComputedStyle = origGetComputedStyle;
    if (origDpr) {
      Object.defineProperty(window, 'devicePixelRatio', origDpr);
    }
  });

  it('repaints immediately when theme.current changes without waveform data changing', () => {
    render(Waveform);
    const callsAfterMount = mockCtx.stroke.mock.calls.length;
    expect(callsAfterMount).toBeGreaterThan(0);

    cssVars['--bg-tertiary'] = '#e9ecef';
    flushSync(() => {
      theme.set('light');
    });

    expect(mockCtx.stroke.mock.calls.length).toBeGreaterThan(callsAfterMount);
    expect(mockCtx._fillStyles).toContain('#e9ecef');
  });

  it('scales centerline lineWidth by devicePixelRatio', () => {
    render(Waveform);
    expect(mockCtx.lineWidth).toBe(2);
  });

  it('shifts bar fill color based on audio state (danger recording, warning paused, accent idle)', () => {
    render(Waveform);
    expect(mockCtx._fillStyles.at(-1)).toBe('#5c7cfa');

    cleanup();
    mockCtx._fillStyles.length = 0;
    mockAudio.state.state = 'recording';
    render(Waveform);
    expect(mockCtx._fillStyles.at(-1)).toBe('#ff6b6b');

    cleanup();
    mockCtx._fillStyles.length = 0;
    mockAudio.state.state = 'paused';
    render(Waveform);
    expect(mockCtx._fillStyles.at(-1)).toBe('#fcc419');
  });

  it('caches computed theme colors instead of calling getComputedStyle on every draw (#11-17)', () => {
    render(Waveform);
    const styleCallsOnMount = vi.mocked(window.getComputedStyle).mock.calls.length;
    expect(styleCallsOnMount).toBe(1);

    // Changing theme refreshes cached colors once.
    cssVars['--bg-tertiary'] = '#f8f9fa';
    flushSync(() => {
      theme.set('light');
    });
    expect(vi.mocked(window.getComputedStyle).mock.calls.length).toBe(2);
  });
});

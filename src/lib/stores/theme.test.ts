// @vitest-environment jsdom
import { readFileSync } from 'node:fs';
import * as path from 'node:path';
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import {
  ThemeStore,
  THEME_PREF_STORAGE_KEY,
  THEME_RESOLVED_STORAGE_KEY,
  theme,
} from './theme.svelte';

interface MockMediaQuery {
  mql: MediaQueryList;
  setMatches(matches: boolean): void;
  listenerCount(): number;
}

function createMockMatchMedia(initialMatches: boolean): MockMediaQuery {
  let matches = initialMatches;
  const listeners = new Set<(event: MediaQueryListEvent) => void>();

  const mql = {
    media: '(prefers-color-scheme: dark)',
    get matches() {
      return matches;
    },
    onchange: null,
    addEventListener: vi.fn((type: string, cb: (event: MediaQueryListEvent) => void) => {
      if (type === 'change') listeners.add(cb);
    }),
    removeEventListener: vi.fn((type: string, cb: (event: MediaQueryListEvent) => void) => {
      if (type === 'change') listeners.delete(cb);
    }),
    addListener: vi.fn(),
    removeListener: vi.fn(),
    dispatchEvent: vi.fn(() => true),
  } as unknown as MediaQueryList;

  vi.stubGlobal(
    'matchMedia',
    vi.fn(() => mql),
  );

  return {
    mql,
    setMatches(next: boolean) {
      matches = next;
      const evt = { matches: next, media: mql.media } as MediaQueryListEvent;
      for (const cb of [...listeners]) cb(evt);
    },
    listenerCount() {
      return listeners.size;
    },
  };
}

describe('ThemeStore', () => {
  const storesToDispose: ThemeStore[] = [];

  function makeStore(): ThemeStore {
    const store = new ThemeStore();
    storesToDispose.push(store);
    return store;
  }

  beforeEach(() => {
    window.localStorage.clear();
    delete document.documentElement.dataset.theme;
    window.location.hash = '';
  });

  afterEach(() => {
    while (storesToDispose.length > 0) {
      storesToDispose.pop()?.dispose();
    }
    vi.unstubAllGlobals();
  });

  it('defaults to dark preference regardless of OS matchMedia (dark OS)', () => {
    createMockMatchMedia(true);
    const store = makeStore();

    expect(store.preference).toBe('dark');
    expect(store.resolved).toBe('dark');
    expect(store.current).toBe('dark');
    expect(document.documentElement.dataset.theme).toBe('dark');
  });

  it('defaults to dark preference regardless of OS matchMedia (light OS)', () => {
    createMockMatchMedia(false);
    const store = makeStore();

    expect(store.preference).toBe('dark');
    expect(store.resolved).toBe('dark');
    expect(store.current).toBe('dark');
    expect(document.documentElement.dataset.theme).toBe('dark');
  });

  it('follows live matchMedia change events when preference is explicitly set to system', () => {
    const mock = createMockMatchMedia(false);
    const store = makeStore();

    store.set('system');
    expect(store.preference).toBe('system');
    expect(store.resolved).toBe('light');
    expect(document.documentElement.dataset.theme).toBe('light');

    mock.setMatches(true);
    expect(store.preference).toBe('system');
    expect(store.resolved).toBe('dark');
    expect(store.current).toBe('dark');
    expect(document.documentElement.dataset.theme).toBe('dark');
    expect(window.localStorage.getItem(THEME_RESOLVED_STORAGE_KEY)).toBe('dark');

    mock.setMatches(false);
    expect(store.resolved).toBe('light');
    expect(document.documentElement.dataset.theme).toBe('light');
    expect(window.localStorage.getItem(THEME_RESOLVED_STORAGE_KEY)).toBe('light');
  });

  it('ignores matchMedia changes when preference is explicit light or dark', () => {
    const mock = createMockMatchMedia(false);
    const store = makeStore();

    store.set('dark');
    expect(store.preference).toBe('dark');
    expect(store.resolved).toBe('dark');

    mock.setMatches(true);
    mock.setMatches(false);
    expect(store.preference).toBe('dark');
    expect(store.resolved).toBe('dark');
    expect(document.documentElement.dataset.theme).toBe('dark');

    store.set('light');
    mock.setMatches(true);
    expect(store.preference).toBe('light');
    expect(store.resolved).toBe('light');
    expect(document.documentElement.dataset.theme).toBe('light');
  });

  it('dispose() removes the matchMedia listener so OS changes stop firing', () => {
    const mock = createMockMatchMedia(false);
    const store = makeStore();
    store.set('system');

    expect(mock.listenerCount()).toBe(1);
    store.dispose();
    expect(mock.listenerCount()).toBe(0);

    mock.setMatches(true);
    expect(store.resolved).toBe('light');
  });

  it('caches preference and resolved theme in localStorage and hydrates on construction', () => {
    createMockMatchMedia(false);
    const first = makeStore();
    first.set('light');

    expect(window.localStorage.getItem(THEME_PREF_STORAGE_KEY)).toBe('light');
    expect(window.localStorage.getItem(THEME_RESOLVED_STORAGE_KEY)).toBe('light');

    const hydratedLight = makeStore();
    expect(hydratedLight.preference).toBe('light');
    expect(hydratedLight.resolved).toBe('light');
    expect(document.documentElement.dataset.theme).toBe('light');

    first.set('system');
    const hydratedSystem = makeStore();
    expect(hydratedSystem.preference).toBe('system');
    expect(hydratedSystem.resolved).toBe('light');
    expect(document.documentElement.dataset.theme).toBe('light');
  });

  it('toggle() flips explicit light/dark from resolved theme and returns the new value', () => {
    createMockMatchMedia(false);
    const store = makeStore();

    // Default dark -> toggle switches to explicit light.
    expect(store.preference).toBe('dark');
    expect(store.resolved).toBe('dark');

    const next1 = store.toggle();
    expect(next1).toBe('light');
    expect(store.preference).toBe('light');
    expect(store.resolved).toBe('light');
    expect(store.current).toBe('light');
    expect(document.documentElement.dataset.theme).toBe('light');

    const next2 = store.toggle();
    expect(next2).toBe('dark');
    expect(store.preference).toBe('dark');
    expect(store.resolved).toBe('dark');
    expect(store.current).toBe('dark');
    expect(document.documentElement.dataset.theme).toBe('dark');

    // From system (resolved light on light OS) -> toggle switches to explicit dark.
    store.set('system');
    expect(store.resolved).toBe('light');
    expect(store.toggle()).toBe('dark');
    expect(store.preference).toBe('dark');
  });

  it('exported singleton supports set, toggle, and current backwards compatibility', () => {
    theme.set('light');
    expect(theme.current).toBe('light');
    expect(document.documentElement.getAttribute('data-theme')).toBe('light');

    expect(theme.toggle()).toBe('dark');
    expect(theme.current).toBe('dark');
    expect(document.documentElement.getAttribute('data-theme')).toBe('dark');
  });
});

describe('public/theme-init.js pre-paint hydration', () => {
  const initScript = readFileSync(
    path.resolve(process.cwd(), 'public/theme-init.js'),
    'utf8',
  );

  beforeEach(() => {
    window.localStorage.clear();
    delete document.documentElement.dataset.theme;
    window.location.hash = '';
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('defaults to dark synchronously before paint when localStorage has no saved preference', () => {
    createMockMatchMedia(false);

    // Execute the exact CSP-safe script shipped in public/theme-init.js
    new Function(initScript)();
    expect(document.documentElement.dataset.theme).toBe('dark');
  });

  it('applies explicit cached light and dark themes synchronously before paint', () => {
    createMockMatchMedia(true);
    window.localStorage.setItem(THEME_PREF_STORAGE_KEY, 'light');
    new Function(initScript)();
    expect(document.documentElement.dataset.theme).toBe('light');

    delete document.documentElement.dataset.theme;
    createMockMatchMedia(false);
    window.localStorage.setItem(THEME_PREF_STORAGE_KEY, 'dark');
    new Function(initScript)();
    expect(document.documentElement.dataset.theme).toBe('dark');
  });

  it('resolves explicit system preference via matchMedia', () => {
    window.localStorage.setItem(THEME_PREF_STORAGE_KEY, 'system');
    createMockMatchMedia(true);
    new Function(initScript)();
    expect(document.documentElement.dataset.theme).toBe('dark');

    delete document.documentElement.dataset.theme;
    createMockMatchMedia(false);
    new Function(initScript)();
    expect(document.documentElement.dataset.theme).toBe('light');
  });

  it('falls back to dark when system preference is set without matchMedia or cached resolution', () => {
    vi.stubGlobal('matchMedia', undefined);
    window.localStorage.setItem(THEME_PREF_STORAGE_KEY, 'system');
    new Function(initScript)();
    expect(document.documentElement.dataset.theme).toBe('dark');
  });

  it('skips setting data-theme on isolated #ocr-progress and #screen-region-overlay hash routes', () => {
    createMockMatchMedia(true);
    for (const hash of ['#ocr-progress', '#screen-region-overlay']) {
      delete document.documentElement.dataset.theme;
      window.location.hash = hash;
      new Function(initScript)();
      expect(document.documentElement.dataset.theme).toBeUndefined();
    }
  });
});

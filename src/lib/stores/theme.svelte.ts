import type { ResolvedTheme, ThemePreference } from '../types';

export type { ResolvedTheme, ThemePreference };

export const THEME_PREF_STORAGE_KEY = 'ferriscribe:theme-pref';
export const THEME_RESOLVED_STORAGE_KEY = 'ferriscribe:theme-resolved';
const DARK_MEDIA_QUERY = '(prefers-color-scheme: dark)';

function isThemePreference(value: unknown): value is ThemePreference {
  return value === 'system' || value === 'light' || value === 'dark';
}

function isResolvedTheme(value: unknown): value is ResolvedTheme {
  return value === 'light' || value === 'dark';
}

function safeGetStorage(key: string): string | null {
  try {
    if (typeof window !== 'undefined' && window.localStorage) {
      return window.localStorage.getItem(key);
    }
  } catch {
    // localStorage may be blocked or unavailable in restricted contexts
  }
  return null;
}

function safeSetStorage(key: string, value: string): void {
  try {
    if (typeof window !== 'undefined' && window.localStorage) {
      window.localStorage.setItem(key, value);
    }
  } catch {
    // ignore storage quota/security failures
  }
}

function getDarkMediaQuery(): MediaQueryList | null {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') {
    return null;
  }
  return window.matchMedia(DARK_MEDIA_QUERY);
}

function resolvePreference(
  pref: ThemePreference,
  mediaQuery: MediaQueryList | null,
  fallbackResolved: ResolvedTheme = 'light',
): ResolvedTheme {
  if (pref === 'light' || pref === 'dark') {
    return pref;
  }
  if (mediaQuery) {
    return mediaQuery.matches ? 'dark' : 'light';
  }
  return fallbackResolved;
}

function applyDomTheme(resolved: ResolvedTheme): void {
  if (typeof document !== 'undefined' && document.documentElement) {
    document.documentElement.dataset.theme = resolved;
  }
}

export class ThemeStore {
  preference = $state<ThemePreference>('system');
  resolved = $state<ResolvedTheme>('light');

  private mediaQuery: MediaQueryList | null = null;
  private onMediaChange: ((event: MediaQueryListEvent) => void) | null = null;

  constructor() {
    const storedPref = safeGetStorage(THEME_PREF_STORAGE_KEY);
    const storedResolved = safeGetStorage(THEME_RESOLVED_STORAGE_KEY);
    const initialPref: ThemePreference = isThemePreference(storedPref) ? storedPref : 'system';
    const fallbackResolved: ResolvedTheme = isResolvedTheme(storedResolved)
      ? storedResolved
      : 'light';

    this.mediaQuery = getDarkMediaQuery();
    this.preference = initialPref;
    this.resolved = resolvePreference(initialPref, this.mediaQuery, fallbackResolved);
    applyDomTheme(this.resolved);

    if (this.mediaQuery && typeof this.mediaQuery.addEventListener === 'function') {
      this.onMediaChange = (event: MediaQueryListEvent) => {
        if (this.preference !== 'system') return;
        const next: ResolvedTheme = event.matches ? 'dark' : 'light';
        this.resolved = next;
        applyDomTheme(next);
        safeSetStorage(THEME_RESOLVED_STORAGE_KEY, next);
      };
      this.mediaQuery.addEventListener('change', this.onMediaChange);
    }
  }

  /** Resolved active theme (`'light' | 'dark'`) — kept for backwards compatibility. */
  get current(): ResolvedTheme {
    return this.resolved;
  }

  set(value: ThemePreference): void {
    const pref: ThemePreference = isThemePreference(value) ? value : 'system';
    const nextResolved = resolvePreference(pref, this.mediaQuery ?? getDarkMediaQuery(), this.resolved);
    this.preference = pref;
    this.resolved = nextResolved;
    applyDomTheme(nextResolved);
    safeSetStorage(THEME_PREF_STORAGE_KEY, pref);
    safeSetStorage(THEME_RESOLVED_STORAGE_KEY, nextResolved);
  }

  /** Flip between explicit `'light'` and `'dark'` based on the currently resolved theme. */
  toggle(): ResolvedTheme {
    const next: ResolvedTheme = this.resolved === 'dark' ? 'light' : 'dark';
    this.set(next);
    return next;
  }

  /** Tear down the OS `prefers-color-scheme` media-query listener. */
  dispose(): void {
    if (
      this.mediaQuery &&
      this.onMediaChange &&
      typeof this.mediaQuery.removeEventListener === 'function'
    ) {
      this.mediaQuery.removeEventListener('change', this.onMediaChange);
    }
    this.onMediaChange = null;
    this.mediaQuery = null;
  }
}

export const theme = new ThemeStore();

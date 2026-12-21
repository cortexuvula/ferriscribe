// Pre-paint theme hydration (loaded synchronously in <head>, CSP-safe under script-src 'self').
// Reads the non-PHI UI theme preference cached in localStorage so first paint —
// including early DatabaseRecoveryDialog / FatalErrorDialog boots — matches the
// user's saved theme (defaulting to dark when unset) with zero flash of wrong-theme content.
(function () {
  if (
    window.location.hash === '#ocr-progress' ||
    window.location.hash === '#screen-region-overlay'
  ) {
    return;
  }

  var pref = 'dark';
  var cachedResolved = null;
  try {
    var stored = window.localStorage.getItem('ferriscribe:theme-pref');
    if (stored === 'system' || stored === 'light' || stored === 'dark') {
      pref = stored;
    }
    var res = window.localStorage.getItem('ferriscribe:theme-resolved');
    if (res === 'light' || res === 'dark') {
      cachedResolved = res;
    }
  } catch (_) {
    // localStorage may be unavailable in restricted contexts
  }

  var resolved;
  if (pref === 'light' || pref === 'dark') {
    resolved = pref;
  } else if (typeof window.matchMedia === 'function') {
    resolved = window.matchMedia('(prefers-color-scheme: dark)').matches
      ? 'dark'
      : 'light';
  } else {
    resolved = cachedResolved || 'dark';
  }

  document.documentElement.dataset.theme = resolved;
})();

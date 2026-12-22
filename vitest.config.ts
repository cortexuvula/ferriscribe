import { defineConfig } from 'vitest/config';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { dictionaryEnAssetResolver } from './vite-plugins/dictionary-en';

export default defineConfig({
  // Runes mode comes from svelte.config.js (shared with vite.config.ts).
  plugins: [dictionaryEnAssetResolver(), svelte()],
  resolve: {
    // Allow bare imports (no extension) to resolve .svelte.ts files so that
    // test and consumer imports like `from './recordSidebar'` still work
    // after stores are renamed from .ts → .svelte.ts.
    extensions: ['.svelte.ts', '.mjs', '.js', '.ts', '.jsx', '.tsx', '.json'],
    // Svelte 5 ships two entry points: `browser` (has `mount()`) and
    // `default`/`worker` (server, no `mount()`). Under Vitest the `browser`
    // export condition is not active by default, so `import ... from 'svelte'`
    // resolves to the server build and component render tests blow up with
    // "lifecycle_function_unavailable / mount is not available on the server".
    // Activating the `browser` condition makes bare `svelte` imports resolve to
    // the client build everywhere. This is safe for the node-environment store
    // tests too: they import `.svelte.ts` modules (runes stores), not
    // `svelte`'s server DOM APIs.
    conditions: ['browser'],
  },
  test: {
    environment: 'node',
    include: ['src/**/*.test.ts'],
    setupFiles: ['src/test-setup.localStorage.ts'],
    // The default environment is "node" (no DOM) for the store/util tests.
    // Component render tests opt into jsdom via a `// @vitest-environment jsdom`
    // file pragma. For those, Svelte must compile *client* components (its
    // `mount()` / lifecycle hooks only exist on the client); vite-plugin-svelte
    // picks server vs client from the environment's `consumer`, which vitest
    // leaves unset (defaults to server) unless we force it here.
    environmentOptions: {
      jsdom: {
        consumer: 'client',
      },
    },
    coverage: {
      provider: 'v8',
      reporter: ['text', 'html', 'lcov'],
      include: ['src/**/*.{ts,svelte}'],
      exclude: ['src/**/*.test.ts', 'src/test-setup.*'],
      // Floors, not targets — ratcheted to ~2 percentage points below the
      // measured baseline (2026-12-22) so coverage drift fails CI instead of
      // silently eroding. Ratchet up as additional gaps close.
      //
      // Must be an OBJECT: the global floors are the numeric properties and
      // each per-area floor is keyed by its glob. Vitest (4.x and 5.x alike)
      // never reads a `glob` property — an array is keyed "0".."n", every
      // index is treated as a glob that matches no file, and the global
      // floors come out undefined — so an array-form gate is silently
      // ignored and `vitest --coverage` always exits 0.
      thresholds: {
        // Workspace-wide floor (2026-12-22; measured 80.68 / 78.56 / 77.95 / 68.24).
        lines: 78,
        statements: 76,
        functions: 75,
        branches: 66,
        // Per-area floors (2026-12-22): without them the big component/page
        // trees (Models, BackupWizard, EditorTab…) hide under the global
        // average.
        // Measured: 77.99 / 76.53 / 73.82 / 64.76.
        'src/lib/components/**': {
          lines: 75,
          statements: 74,
          functions: 71,
          branches: 62,
        },
        // Measured: 66.11 / 66.39 / 67.40 / 56.53.
        'src/lib/pages/**': {
          lines: 64,
          statements: 64,
          functions: 65,
          branches: 54,
        },
        // API wrapper floor (2026-12-22; measured 94.48 / 94.27 / 91.88 / 95.36):
        // every new api module must arrive with its invoke-shape test instead
        // of hiding under the global average.
        'src/lib/api/**': {
          lines: 92,
          statements: 92,
          functions: 89,
          branches: 93,
        },
      },
    },
  },
});

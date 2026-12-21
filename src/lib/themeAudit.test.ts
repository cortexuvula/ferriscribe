/**
 * Theme system guardrails:
 * 1. Full WCAG 2.1 contrast matrix across all `src/app.css` light & dark tokens.
 * 2. Symmetric token definitions & required `color-scheme` declarations.
 * 3. Rust (`crates/core/src/types/settings.rs`) ↔ TypeScript (`settings.svelte.ts`)
 *    default-theme parity + pre-paint `index.html` `/theme-init.js` wiring.
 * 4. Static CSS scanner asserting zero undefined `var(--*)` references across
 *    every `.svelte` and `.css` file in `src/`.
 */
import { describe, expect, it } from 'vitest';
import { readdirSync, readFileSync, statSync } from 'node:fs';
import * as path from 'node:path';

const ROOT = path.resolve(process.cwd());
const appCssPath = path.join(ROOT, 'src/app.css');
const appCss = readFileSync(appCssPath, 'utf8');

function extractThemeBlock(css: string, theme: 'light' | 'dark'): string {
  const re =
    theme === 'light'
      ? /:root,\s*\[data-theme='light'\]\s*\{([\s\S]*?)\n\}/
      : /\[data-theme='dark'\]\s*\{([\s\S]*?)\n\}/;
  const match = css.match(re);
  expect(match, `app.css must declare ${theme} theme block`).toBeTruthy();
  return match![1];
}

function parseHexTokens(block: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of block.split('\n')) {
    const m = line.match(/^\s*--([\w-]+):\s*(#[0-9a-fA-F]{6})\b/);
    if (m) out[m[1]] = m[2];
  }
  return out;
}

function parseAllTokenNames(block: string): Set<string> {
  const names = new Set<string>();
  for (const line of block.split('\n')) {
    const m = line.match(/^\s*--([\w-]+):/);
    if (m) names.add(m[1]);
  }
  return names;
}

function luminance(hex: string): number {
  const n = hex.replace('#', '');
  const [r, g, b] = [0, 2, 4].map((i) => parseInt(n.slice(i, i + 2), 16) / 255);
  const f = (c: number) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4);
  return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
}

function contrast(fg: string, bg: string): number {
  const [hi, lo] = [luminance(fg), luminance(bg)].sort((a, b) => b - a);
  return (hi + 0.05) / (lo + 0.05);
}

function walkFiles(dir: string, exts: string[]): string[] {
  const results: string[] = [];
  for (const entry of readdirSync(dir)) {
    const full = path.join(dir, entry);
    const stat = statSync(full);
    if (stat.isDirectory()) {
      results.push(...walkFiles(full, exts));
    } else if (exts.some((ext) => entry.endsWith(ext))) {
      results.push(full);
    }
  }
  return results;
}

function extractCssBodies(filePath: string, source: string): string[] {
  if (filePath.endsWith('.css')) return [source];
  const blocks: string[] = [];
  const re = /<style\b[^>]*>([\s\S]*?)<\/style>/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(source)) !== null) {
    blocks.push(m[1]);
  }
  return blocks;
}

function stripCssComments(css: string): string {
  return css.replace(/\/\*[\s\S]*?\*\//g, '');
}

describe('app.css WCAG 2.1 contrast matrix & token hygiene', () => {
  const lightBlock = extractThemeBlock(appCss, 'light');
  const darkBlock = extractThemeBlock(appCss, 'dark');
  const light = parseHexTokens(lightBlock);
  const dark = parseHexTokens(darkBlock);

  it('declares color-scheme: light and color-scheme: dark on the respective blocks', () => {
    expect(lightBlock).toMatch(/\bcolor-scheme:\s*light\b/);
    expect(darkBlock).toMatch(/\bcolor-scheme:\s*dark\b/);
  });

  it('defines every color token symmetrically in both light and dark themes', () => {
    const lightHexKeys = Object.keys(light).sort();
    const darkHexKeys = Object.keys(dark).sort();
    expect(darkHexKeys).toEqual(lightHexKeys);

    // Non-hex theme tokens (scrim + shadows) must also be present in both.
    const lightAll = parseAllTokenNames(lightBlock);
    const darkAll = parseAllTokenNames(darkBlock);
    for (const shared of ['scrim', 'shadow-sm', 'shadow-md', 'shadow-lg']) {
      expect(lightAll.has(shared), `light missing --${shared}`).toBe(true);
      expect(darkAll.has(shared), `dark missing --${shared}`).toBe(true);
    }

    // Dead token removed.
    expect(lightAll.has('header-height')).toBe(false);
    expect(darkAll.has('header-height')).toBe(false);
  });

  const OPAQUE_SURFACES = [
    'bg-primary',
    'bg-secondary',
    'bg-tertiary',
    'bg-sidebar',
    'bg-card',
    'bg-hover',
    'bg-input',
  ] as const;

  const FOREGROUNDS = [
    'text-primary',
    'text-secondary',
    'text-muted',
    'accent',
    'accent-hover',
    'success-text',
    'warning-text',
    'danger-text',
    'danger',
    'info',
  ] as const;

  for (const [themeName, tokens] of [
    ['light', light],
    ['dark', dark],
  ] as const) {
    it(`${themeName}: every foreground clears >= 4.5:1 on every opaque surface`, () => {
      for (const fg of FOREGROUNDS) {
        for (const bg of OPAQUE_SURFACES) {
          const ratio = contrast(tokens[fg], tokens[bg]);
          expect(
            ratio,
            `${themeName}: --${fg} (${tokens[fg]}) on --${bg} (${tokens[bg]}) = ${ratio.toFixed(2)}:1`,
          ).toBeGreaterThanOrEqual(4.5);
        }
      }
    });

    it(`${themeName}: every solid button token clears >= 4.5:1 with --text-inverse`, () => {
      const solids = [
        'accent-solid',
        'accent-solid-hover',
        'danger-solid',
        'danger-solid-hover',
        'warning-solid',
        'warning-solid-hover',
        'success-solid',
        'success-solid-hover',
      ] as const;
      for (const solid of solids) {
        const ratio = contrast(tokens['text-inverse'], tokens[solid]);
        expect(
          ratio,
          `${themeName}: --text-inverse (${tokens['text-inverse']}) on --${solid} (${tokens[solid]}) = ${ratio.toFixed(2)}:1`,
        ).toBeGreaterThanOrEqual(4.5);
      }
    });

    it(`${themeName}: tinted semantic banners, diffs, and accent-light clear >= 4.5:1`, () => {
      const pairs: ReadonlyArray<[string, string]> = [
        ['success-text', 'success-bg'],
        ['warning-text', 'warning-bg'],
        ['danger-text', 'danger-bg'],
        ['diff-add-text', 'diff-add-bg'],
        ['diff-remove-text', 'diff-remove-bg'],
        ['accent', 'accent-light'],
        ['text-primary', 'accent-light'],
      ];
      for (const [fg, bg] of pairs) {
        const ratio = contrast(tokens[fg], tokens[bg]);
        expect(
          ratio,
          `${themeName}: --${fg} (${tokens[fg]}) on --${bg} (${tokens[bg]}) = ${ratio.toFixed(2)}:1`,
        ).toBeGreaterThanOrEqual(4.5);
      }
    });

    it(`${themeName}: non-text input borders and scrollbars clear >= 3.0:1`, () => {
      expect(
        contrast(tokens['border-input'], tokens['bg-input']),
        `${themeName} --border-input on --bg-input`,
      ).toBeGreaterThanOrEqual(3.0);
      expect(
        contrast(tokens['scrollbar-thumb'], tokens['bg-secondary']),
        `${themeName} --scrollbar-thumb on --bg-secondary`,
      ).toBeGreaterThanOrEqual(3.0);
    });
  }

  it('select dropdown chevron SVGs clear >= 4.5:1 in both themes', () => {
    const lightSelect = appCss.match(/\nselect\s*\{[\s\S]*?fill='%23([0-9a-fA-F]{6})'/);
    const darkSelect = appCss.match(
      /\[data-theme='dark'\]\s+select\s*\{[\s\S]*?fill='%23([0-9a-fA-F]{6})'/,
    );
    expect(lightSelect, 'light select SVG chevron fill found').toBeTruthy();
    expect(darkSelect, 'dark select SVG chevron fill found').toBeTruthy();
    expect(contrast(`#${lightSelect![1]}`, light['bg-input'])).toBeGreaterThanOrEqual(4.5);
    expect(contrast(`#${darkSelect![1]}`, dark['bg-input'])).toBeGreaterThanOrEqual(4.5);
  });
});

describe('Rust/TS default-theme parity and pre-paint hydration wiring', () => {
  it('Rust Theme::default() matches TypeScript settings defaults.theme ("system")', () => {
    const rustSettings = readFileSync(
      path.join(ROOT, 'crates/core/src/types/settings.rs'),
      'utf8',
    );
    const tsSettings = readFileSync(
      path.join(ROOT, 'src/lib/stores/settings.svelte.ts'),
      'utf8',
    );

    const rustEnum = rustSettings.match(/pub enum Theme\s*\{([\s\S]*?)\}/);
    expect(rustEnum, 'Rust pub enum Theme found').toBeTruthy();
    const rustDefault = rustEnum![1].match(/#\[default\]\s*(\w+)/);
    expect(rustDefault, 'Rust Theme #[default] variant found').toBeTruthy();

    const tsDefault = tsSettings.match(/const defaults:\s*AppConfig\s*=\s*\{[\s\S]*?theme:\s*'(\w+)'/);
    expect(tsDefault, 'TS defaults.theme found').toBeTruthy();

    expect(rustDefault![1].toLowerCase()).toBe(tsDefault![1]);
    expect(tsDefault![1]).toBe('system');
  });

  it('index.html loads CSP-safe external /theme-init.js synchronously in <head>', () => {
    const indexHtml = readFileSync(path.join(ROOT, 'index.html'), 'utf8');
    const head = indexHtml.match(/<head>([\s\S]*?)<\/head>/);
    expect(head, '<head> found in index.html').toBeTruthy();
    expect(head![1]).toMatch(/<script\s+src="\/theme-init\.js"\s*><\/script>/);

    const initJs = readFileSync(path.join(ROOT, 'public/theme-init.js'), 'utf8');
    expect(initJs).toContain('ferriscribe:theme-pref');
    expect(initJs).toContain('dataset.theme');
  });
});

describe('static CSS custom-property audit across src/**/*.{svelte,css}', () => {
  it('has zero undefined var(--*) references', () => {
    const files = walkFiles(path.join(ROOT, 'src'), ['.svelte', '.css']);

    // Global stylesheet definitions (loaded across the app or shared settings panes).
    const globalDefined = new Set<string>();
    for (const globalFile of [
      path.join(ROOT, 'src/app.css'),
      path.join(ROOT, 'src/lib/components/settings/settings.css'),
    ]) {
      const content = stripCssComments(readFileSync(globalFile, 'utf8'));
      for (const m of content.matchAll(/(--[a-zA-Z0-9-]+)\s*:/g)) {
        globalDefined.add(m[1]);
      }
    }

    const undefinedRefs: string[] = [];

    for (const file of files) {
      const source = readFileSync(file, 'utf8');
      const cssBodies = extractCssBodies(file, source).map(stripCssComments);
      if (cssBodies.length === 0) continue;

      const localDefined = new Set<string>();
      for (const body of cssBodies) {
        for (const m of body.matchAll(/(--[a-zA-Z0-9-]+)\s*:/g)) {
          localDefined.add(m[1]);
        }
      }

      const rel = path.relative(ROOT, file);
      for (const body of cssBodies) {
        for (const m of body.matchAll(/var\(\s*(--[a-zA-Z0-9-]+)/g)) {
          const name = m[1];
          if (!globalDefined.has(name) && !localDefined.has(name)) {
            undefinedRefs.push(`${rel}: ${name}`);
          }
        }
      }
    }

    expect(
      undefinedRefs,
      `Found undefined CSS custom properties:\n${undefinedRefs.join('\n')}`,
    ).toEqual([]);
  });
});

describe('onboarding & TermsGate dark-theme guardrails', () => {
  const onboardingDir = path.join(ROOT, 'src/lib/components/onboarding');
  const onboardingStepFiles = readdirSync(onboardingDir)
    .filter((f) => f.endsWith('.svelte'))
    .sort()
    .map((f) => path.join(onboardingDir, f));

  const onboardingSurfaceFiles = [
    path.join(ROOT, 'src/lib/components/OnboardingWizard.svelte'),
    path.join(ROOT, 'src/lib/components/TermsGate.svelte'),
    ...onboardingStepFiles,
  ];

  it('scopes [data-theme="dark"] in app.css to containers (not :root-only) with color-scheme and text color', () => {
    const darkBlock = extractThemeBlock(appCss, 'dark');
    expect(appCss).not.toMatch(/:root\[data-theme=['"]dark['"]\]/);
    expect(darkBlock).toMatch(/\bcolor-scheme:\s*dark\b/);
    expect(darkBlock).toMatch(/\bcolor:\s*var\(--text-primary\)/);
  });

  it('pins data-theme="dark", color-scheme: dark, and color: var(--text-primary) on OnboardingWizard and TermsGate', () => {
    for (const rel of [
      'src/lib/components/OnboardingWizard.svelte',
      'src/lib/components/TermsGate.svelte',
    ]) {
      const source = readFileSync(path.join(ROOT, rel), 'utf8');
      expect(source, `${rel} must carry data-theme="dark"`).toMatch(/data-theme="dark"/);
      const css = extractCssBodies(rel, source).map(stripCssComments).join('\n');
      expect(css, `${rel} must declare color-scheme: dark`).toMatch(/\bcolor-scheme:\s*dark\b/);
      expect(css, `${rel} must reset inherited text color`).toMatch(
        /\bcolor:\s*var\(--text-primary\)/,
      );
    }
  });

  it('has zero hardcoded color literals across OnboardingWizard, TermsGate, and all onboarding steps', () => {
    const literalColorRe =
      /#[0-9a-fA-F]{3,8}\b|\brgba?\s*\(|\bhsla?\s*\(|:\s*(?:white|black)\b/i;
    const violations: string[] = [];

    for (const file of onboardingSurfaceFiles) {
      const source = readFileSync(file, 'utf8');
      const css = extractCssBodies(file, source).map(stripCssComments).join('\n');
      const rel = path.relative(ROOT, file);
      for (const line of css.split('\n')) {
        if (literalColorRe.test(line)) {
          violations.push(`${rel}: ${line.trim()}`);
        }
      }
    }

    expect(
      violations,
      `Hardcoded colors found in onboarding styles:\n${violations.join('\n')}`,
    ).toEqual([]);
  });

  it('uses WCAG-compliant --border-input (never low-contrast --border) on onboarding form controls', () => {
    const dark = parseHexTokens(extractThemeBlock(appCss, 'dark'));

    // Secondary buttons, inactive stepper dots, and form inputs must clear >= 3.0:1 (WCAG 1.4.11).
    expect(contrast(dark['border-input'], dark['bg-card'])).toBeGreaterThanOrEqual(3.0);
    expect(contrast(dark['border-input'], dark['bg-secondary'])).toBeGreaterThanOrEqual(3.0);
    expect(contrast(dark['border-input'], dark['bg-input'])).toBeGreaterThanOrEqual(3.0);

    // Selected option cards & active buttons on --accent-light must clear >= 4.5:1 (WCAG AA).
    expect(contrast(dark['text-secondary'], dark['accent-light'])).toBeGreaterThanOrEqual(4.5);
    expect(contrast(dark['accent-hover'], dark['accent-light'])).toBeGreaterThanOrEqual(4.5);

    // Verify no onboarding step overrides input/select border with var(--border).
    const lowContrastControlBorders: string[] = [];
    for (const file of onboardingStepFiles) {
      const source = readFileSync(file, 'utf8');
      const css = extractCssBodies(file, source).map(stripCssComments).join('\n');
      const rel = path.relative(ROOT, file);
      for (const m of css.matchAll(/(?:^|[},]\s*)((?:input|select)[^{]*)\{([^}]*)\}/gm)) {
        const selector = m[1].trim();
        const body = m[2];
        if (/border(?:-color)?:\s*[^;]*var\(--border\)/.test(body)) {
          lowContrastControlBorders.push(`${rel} (${selector})`);
        }
      }
    }

    expect(
      lowContrastControlBorders,
      `Onboarding form controls using low-contrast var(--border):\n${lowContrastControlBorders.join('\n')}`,
    ).toEqual([]);
  });
});

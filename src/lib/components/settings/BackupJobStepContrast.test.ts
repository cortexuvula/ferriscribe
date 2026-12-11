// Stage11 P6 regression — progress-step log contrast on the tertiary surface.
//
// Scope: the scoped `.job-line.step` foreground inside `.job-log` for BOTH
// settings components (Backup pane + BackupWizard). Stage09's sealed rendered
// gate measured the inherited `--text-muted` step text at 2.801:1 (light) and
// 2.124:1 (dark) on the actual opaque `--bg-tertiary` log surface — below the
// 4.5:1 WCAG AA floor for the meaningful 11px live-region progress text.
//
// This is a SOURCE-TOKEN regression, not rendered acceptance: it binds the
// token the shipped component rule actually selects and the tertiary surface
// the log actually paints, then computes the WCAG sRGB ratio from the real
// app.css values. jsdom/source math does not certify browser compositing; the
// sealed rendered UI1–UI7/P1–P7 gate remains the rendered authority.
//
// Discrimination contract: the contrast cases read whichever `var(--…)` the
// CURRENT rule selects, so the old `--text-muted` rule fails here on its own
// measured ratio; the mechanism case additionally pins the selected tokens so
// an unrelated future token swap cannot silently ride a passing ratio.
import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import * as path from 'node:path';

const COMPONENTS = [
  { name: 'Backup pane', file: 'src/lib/components/settings/Backup.svelte' },
  { name: 'BackupWizard', file: 'src/lib/components/settings/BackupWizard.svelte' },
] as const;

function componentSource(file: string): string {
  return readFileSync(path.resolve(process.cwd(), file), 'utf8');
}

/** The CSS custom-property name selected by the scoped `.job-line.step` color. */
function stepRuleColorVar(svelte: string, name: string): string {
  const rule = svelte.match(/\.job-line\.step\s*\{([^}]*)\}/);
  expect(rule, `${name}: scoped .job-line.step rule exists`).toBeTruthy();
  const color = rule![1].match(/color:\s*var\((--[a-z0-9-]+)/);
  expect(color, `${name}: .job-line.step sets color: var(--…)`).toBeTruthy();
  return color![1];
}

/** The CSS custom-property name selected by the `.job-log` background. */
function jobLogBackgroundVar(svelte: string, name: string): string {
  const rule = svelte.match(/\.job-log\s*\{([^}]*)\}/);
  expect(rule, `${name}: scoped .job-log rule exists`).toBeTruthy();
  const bg = rule![1].match(/background:\s*var\((--[a-z0-9-]+)/);
  expect(bg, `${name}: .job-log sets background: var(--…)`).toBeTruthy();
  return bg![1];
}

function luminance(r: number, g: number, b: number): number {
  const f = (c: number) => {
    c /= 255;
    return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
  };
  return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
}

function contrast(fg: string, bg: string): number {
  const px = (h: string) => [
    parseInt(h.slice(1, 3), 16),
    parseInt(h.slice(3, 5), 16),
    parseInt(h.slice(5, 7), 16),
  ];
  const [r1, g1, b1] = px(fg);
  const [r2, g2, b2] = px(bg);
  const l1 = luminance(r1, g1, b1);
  const l2 = luminance(r2, g2, b2);
  return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05);
}

/** Resolve a token to its hex value within the actual light/dark app.css block. */
function token(css: string, theme: 'light' | 'dark', name: string): string {
  const blockRe =
    theme === 'light'
      ? /:root,\s*\[data-theme='light'\]\s*\{([\s\S]*?)\n\}/
      : /\[data-theme='dark'\]\s*\{([\s\S]*?)\n\}/;
  const block = css.match(blockRe);
  expect(block, `app.css ${theme} theme block found`).toBeTruthy();
  const scoped = block![1].match(new RegExp(`--${name}:\\s*(#[0-9a-fA-F]{6})`));
  expect(scoped, `token --${name} defined in ${theme} theme`).toBeTruthy();
  return scoped![1];
}

describe('Stage11 P6: progress-step log contrast ≥4.5:1 on the tertiary surface (both components)', () => {
  const css = readFileSync(path.resolve(process.cwd(), 'src/app.css'), 'utf8');

  for (const { name, file } of COMPONENTS) {
    for (const theme of ['light', 'dark'] as const) {
      it(`${name}: current .job-line.step token on .job-log surface ≥4.5:1 (${theme})`, () => {
        const svelte = componentSource(file);
        // Bind whatever the SHIPPED rule selects: with the old rule this
        // resolves --text-muted and fails on its own measured ratio.
        const fgVar = stepRuleColorVar(svelte, name);
        const bgVar = jobLogBackgroundVar(svelte, name);
        const fg = token(css, theme, fgVar.slice(2));
        const bg = token(css, theme, bgVar.slice(2));
        const ratio = contrast(fg, bg);
        expect(ratio, `${name} ${theme}: ${fgVar} ${fg} on ${bgVar} ${bg}`).toBeGreaterThanOrEqual(4.5);
      });
    }
  }

  it('mechanism pin: both rules select --text-primary on --bg-tertiary (tertiary background, 11px size and log surface unchanged)', () => {
    for (const { name, file } of COMPONENTS) {
      const svelte = componentSource(file);
      expect(stepRuleColorVar(svelte, name), `${name} foreground`).toBe('--text-primary');
      expect(jobLogBackgroundVar(svelte, name), `${name} surface`).toBe('--bg-tertiary');
    }
  });

  it('contrast math rejects historical muted hexes while upgraded --text-muted clears 4.5:1 on --bg-tertiary', () => {
    // Calibration: prove the WCAG math catches the historical failing pair
    // (#868e96 on #e9ecef = 2.80:1 light; #5c5f66 on #2c2e33 = 2.12:1 dark).
    expect(contrast('#868e96', '#e9ecef')).toBeLessThan(4.5);
    expect(contrast('#5c5f66', '#2c2e33')).toBeLessThan(4.5);

    // Upgraded --text-muted token now clears 4.5:1 even on --bg-tertiary.
    for (const theme of ['light', 'dark'] as const) {
      const muted = token(css, theme, 'text-muted');
      const tertiary = token(css, theme, 'bg-tertiary');
      expect(contrast(muted, tertiary), `${theme}`).toBeGreaterThanOrEqual(4.5);
    }
  });
});

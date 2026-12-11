/**
 * Stage13 T1/T2/T4 — production-coupled accessibility invariants for the
 * Trash surfaces and the shared ConfirmDialog.
 *
 * These tests are coupled to the ACTUAL product rules, not duplicated
 * constants: they import the real app.css theme tokens and the real
 * component <style> sources (?raw) and derive every number from them.
 * They pin the mechanism; the rendered 4.5:1 / reachability proof is the
 * sealed browser gate (stage13), which remains mandatory.
 *
 * Stage11 sealed gate failures pinned here (do not regress):
 *   T1 — destructive confirm unreachable at 320px/200% (dialog taller than
 *        viewport, no scroll path)  -> viewport-constrained scrollable
 *        dialog layout pins.
 *   T2 — meaningful muted/accent text below 4.5:1 (trash-explain/count/
 *        match-line/hint/state copy 3.321:1 light / 2.693:1 dark; Restore
 *        4.324:1 light; toast Dismiss 3.151:1 / 2.361:1; dialog warning
 *        3.321:1 / 2.693:1) -> scoped --text-primary on every meaningful
 *        text/action, verified against the actual tokens per theme.
 *   T4 — toolbar/search/row Restore clipped at 320px/200% -> wrap/stack
 *        layout pins on the relevant Trash descendants.
 */
import { describe, it, expect } from 'vitest';
import { readFileSync } from 'node:fs';

// Production coupling: these are the ACTUAL bytes on disk (css ?raw imports
// come back empty under this repo's vitest css config, so read directly).
const appCss = readFileSync(new URL('../../app.css', import.meta.url), 'utf8');
const trashPanelCss = readFileSync(new URL('./TrashPanel.svelte', import.meta.url), 'utf8');
const confirmDialogCss = readFileSync(new URL('./ConfirmDialog.svelte', import.meta.url), 'utf8');
const trashRowCss = readFileSync(new URL('./TrashRecordingRow.svelte', import.meta.url), 'utf8');
const toastCss = readFileSync(new URL('./ToastContainer.svelte', import.meta.url), 'utf8');

// ── actual token parsing ───────────────────────────────────────────────────
function themeTokens(theme: 'light' | 'dark'): Record<string, string> {
  const m = appCss.match(new RegExp(`\\[data-theme='${theme}'\\] \\{([\\s\\S]*?)\\}`));
  expect(m, `app.css must define [data-theme='${theme}']`).toBeTruthy();
  const tokens: Record<string, string> = {};
  for (const line of m![1].split('\n')) {
    const t = line.match(/--([\w-]+):\s*(#[0-9a-fA-F]{6})/);
    if (t) tokens[t[1]] = t[2];
  }
  return tokens;
}

const light = themeTokens('light');
const dark = themeTokens('dark');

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

/** every opaque surface a Trash/dialog element actually composites onto */
const SURFACES = ['bg-primary', 'bg-secondary', 'bg-hover', 'bg-tertiary'] as const;

function rule(css: string, selector: string): string {
  const m = css.match(new RegExp(`${selector.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}\\s*\\{[^}]*\\}`));
  expect(m, `expected a \`${selector} { … }\` rule`).toBeTruthy();
  return m![0];
}

// ── T2: meaningful foreground uses a token that clears 4.5:1 everywhere ────
describe('Stage13 T2 — meaningful Trash text/actions clear 4.5:1 on actual tokens', () => {
  // (source file, selector, label) of every meaningful small text/action
  // surface named by the Stage11 sealed gate.
  const meaningful: Array<[string, string, string]> = [
    [trashPanelCss, '.trash-explain', 'retention explanation'],
    [trashPanelCss, '.trash-count', 'toolbar count'],
    [trashPanelCss, '.match-line', 'filtered match/total line'],
    [trashPanelCss, '.trash-status', 'visible purge/restore status banner'],
    [trashPanelCss, '.state-msg', 'empty/error state copy'],
    [trashPanelCss, '.btn-retry', 'Retry action label'],
    [trashRowCss, '.btn-restore', 'row Restore action label'],
    [toastCss, '.toast-btn-dismiss', 'toast Dismiss action label'],
  ];

  it.each(meaningful)('%s %s uses var(--text-primary)', (css, selector) => {
    expect(rule(css, selector)).toMatch(/color:\s*var\(--text-primary/);
    expect(rule(css, selector)).not.toMatch(/var\(--text-muted\)|var\(--accent\)/);
  });

  it('ConfirmDialog warning body and confirm action use var(--text-primary)', () => {
    expect(rule(confirmDialogCss, '.confirm-body p')).toMatch(/color:\s*var\(--text-primary\)/);
    expect(rule(confirmDialogCss, '.btn-confirm')).toMatch(/color:\s*var\(--text-primary\)/);
  });

  it('actual --text-primary token clears 4.5:1 on every actual surface, both themes', () => {
    for (const tokens of [light, dark]) {
      for (const surface of SURFACES) {
        expect(contrast(tokens['text-primary'], tokens[surface])).toBeGreaterThanOrEqual(4.5);
      }
    }
  });

  it('contrast math rejects historical failing hexes while upgraded AA tokens clear 4.5:1', () => {
    // Calibration: prove the WCAG luminance helper still catches the historical
    // pre-upgrade failures (#868e96 / #5c5f66 / #4c6ef5), so assertions cannot
    // pass vacuously.
    expect(contrast('#868e96', '#ffffff')).toBeLessThan(4.5);
    expect(contrast('#5c5f66', '#1a1b1e')).toBeLessThan(4.5);
    expect(contrast('#4c6ef5', '#ffffff')).toBeLessThan(4.5);
    expect(contrast('#5c5f66', '#25262b')).toBeLessThan(4.5);

    // Upgraded tokens in app.css now clear WCAG AA across both themes.
    expect(contrast(light['text-muted'], light['bg-primary'])).toBeGreaterThanOrEqual(4.5);
    expect(contrast(dark['text-muted'], dark['bg-primary'])).toBeGreaterThanOrEqual(4.5);
    expect(contrast(light['accent'], light['bg-primary'])).toBeGreaterThanOrEqual(4.5);
    expect(contrast(dark['text-muted'], dark['bg-secondary'])).toBeGreaterThanOrEqual(4.5);
  });

  it('danger semantics survive with >=4.5:1 labels on the actual surfaces', () => {
    // .btn-confirm.danger (dialog, bg-primary) and the Trash Purge Now
    // toolbar action keep the danger COLOR; contrast comes from the token.
    expect(rule(confirmDialogCss, '.btn-confirm.danger')).toMatch(/var\(--danger/);
    expect(rule(trashPanelCss, '.btn-purge-now')).toMatch(/color:\s*var\(--danger/);
    expect(contrast(light['danger'], light['bg-primary'])).toBeGreaterThanOrEqual(4.5);
    expect(contrast(dark['danger'], dark['bg-primary'])).toBeGreaterThanOrEqual(4.5);
  });
});

// ── T1: viewport-constrained scrollable dialog (mechanism pin) ─────────────
describe('Stage13 T1 — ConfirmDialog viewport-constrained scrollable layout', () => {
  it('backdrop is the scroll container (no unreachable centering)', () => {
    const backdrop = rule(confirmDialogCss, '.confirm-backdrop');
    expect(backdrop).toMatch(/overflow-y:\s*auto/);
    expect(backdrop).not.toMatch(/align-items:\s*center/); // clips taller content with no scroll path
  });

  it('dialog is viewport-constrained with margin:auto centering', () => {
    const dialog = rule(confirmDialogCss, '.confirm-dialog');
    // Zoom-invariant constraint (Stage13 probe: 100dvh under ancestor CSS zoom
    // rendered ~2x the visual viewport and pushed the header above an
    // unreachable scroll origin). 100% of the fixed backdrop's content box is
    // the same value at zoom 1 and stays a ratio at any zoom — viewport units
    // here are the regression this pin exists to catch.
    expect(dialog).toMatch(/max-height:\s*100%/);
    expect(dialog).not.toMatch(/max-height:\s*[^;]*d?vh/);
    expect(dialog).toMatch(/margin:\s*auto/);
    expect(dialog).toMatch(/flex-direction:\s*column/);
  });

  it('body is the primary scroll region; header pinned behind a 1000:1 shrink bias', () => {
    expect(rule(confirmDialogCss, '.confirm-body')).toMatch(/overflow-y:\s*auto/);
    expect(rule(confirmDialogCss, '.confirm-body')).toMatch(/min-height:\s*0/);
    // Fourth round: the body carries flex-shrink 1000 vs the header's 1, so
    // the body absorbs essentially all dialog-cap shrinkage first — real
    // caller content never shrinks the pinned header (it only gains its own
    // scrollbar for headings longer than any real caller, keeping both
    // actions in the viewport — the Stage11 T1 class stays dead).
    expect(rule(confirmDialogCss, '.confirm-body')).toMatch(/flex:\s*1 1000 auto/);
    expect(rule(confirmDialogCss, '.confirm-actions')).toMatch(/flex-shrink:\s*0/);
    expect(rule(confirmDialogCss, '.confirm-actions')).toMatch(/flex-wrap:\s*wrap/);
  });
});

// ── Extra round (2026-11-07): complete horizontal title readability ────────
describe('Stage13 extra round — ConfirmDialog heading readable at 320px/200%', () => {
  // Owner-authorized third repair. Independent parent reproduction (and the
  // UI1890 corrected targeted gate): at 320px/200% the title flex item's
  // automatic min-width (min-content = widest word) plus overflow-wrap:normal
  // widened the header past the dialog box; overflow:hidden then clipped the
  // heading — measured title right 358.2 (Trash) / 340.7 (confirmOnly) /
  // 311 (tallBody) vs dialog right 288, both themes. Desktop was healthy.
  it('header can shrink inside the dialog column (no automatic min size)', () => {
    expect(rule(confirmDialogCss, '.confirm-header')).toMatch(/min-width:\s*0/);
  });

  it('title wraps instead of clipping: shrinkable flex item that breaks anywhere', () => {
    const title = rule(confirmDialogCss, '.confirm-title');
    expect(title).toMatch(/flex:\s*1 1 10em/);
    expect(title).toMatch(/min-width:\s*0/);
    expect(title).toMatch(/overflow-wrap:\s*anywhere/);
    // ellipsis/nowrap are the regression this pin exists to catch: the whole
    // heading must be readable, not truncated to one line.
    expect(title).not.toMatch(/text-overflow:\s*ellipsis/);
    expect(title).not.toMatch(/white-space:\s*nowrap/);
  });
});

// ── Fourth round (2026-11-07): whole-dialog narrow/zoom geometry ───────────
describe('Stage13 fourth round — ConfirmDialog whole-dialog geometry at 320px/200%', () => {
  // CODIE-R2-BLOCK1: the extra-round title wrap let the fixed 36px icon pin
  // the wrapped title into a one-character column (11 one-char lines, header
  // 560 device px); the warning collapsed to a slit and the destructive
  // confirm sat 144px below the 800px viewport with no pointer scroll path.
  // The fourth repair treats the dialog as ONE whole outcome: compact
  // wrapping header, warning reachable by pointer scroll, both actions fully
  // in-viewport and hit-testable together.
  it('header row can stack: icon and full-width title line instead of a one-character column', () => {
    const header = rule(confirmDialogCss, '.confirm-header');
    expect(header).toMatch(/flex-wrap:\s*wrap/);
    // 10em basis: whenever the row cannot host icon + 10em, the title takes
    // its own FULL-WIDTH line (desktop keeps the single icon+title row).
    expect(rule(confirmDialogCss, '.confirm-title')).toMatch(/flex:\s*1 1 10em/);
  });

  it('pathological headings degrade to a scrollable pinned header, never to unreachable actions', () => {
    const header = rule(confirmDialogCss, '.confirm-header');
    expect(header).toMatch(/min-height:\s*0/);
    expect(header).toMatch(/overflow-y:\s*auto/);
    expect(header).toMatch(/overscroll-behavior:\s*contain/);
    expect(header).toMatch(/flex-shrink:\s*1/);
    // the shrink bias lives on the body (1000 vs 1) — see the T1 block above.
  });
});

// ── Fifth round (2026-11-08): complete ordinary heading ON OPEN ────────────
describe('Stage13 fifth round — ConfirmDialog allocation: ordinary heading complete at open', () => {
  // fullUI1950 blocking class: at 320px/200% the fourth-round allocation
  // (16/20 header padding + 36px icon row + ~1.5 title pitch + 12/16 buttons
  // at ~1.5 pitch) left header content 87 device px taller than the open
  // header box, so the flex residual cut the FIRST title line mid-line
  // (line0 163..201 vs header bottom 175). The allocation repair returns
  // ~115 device px so every ORDINARY heading is fully readable at open with
  // both actions complete in-viewport; pathological long headings still
  // degrade to the scrollable pinned header (fourth-round pins above).
  it('header row is compact: tight padding and gap', () => {
    const header = rule(confirmDialogCss, '.confirm-header');
    expect(header).toMatch(/gap:\s*8px/);
    expect(header).toMatch(/padding:\s*8px 16px 0/);
  });

  it('icon is a compact glyph, not a 36px row consumer', () => {
    const icon = rule(confirmDialogCss, '.confirm-icon');
    expect(icon).toMatch(/width:\s*20px/);
    expect(icon).toMatch(/height:\s*20px/);
  });

  it('title carries an explicit compact line pitch (complete wrapped heading fits the open header)', () => {
    expect(rule(confirmDialogCss, '.confirm-title')).toMatch(/line-height:\s*1\.2/);
  });

  it('body and action buttons carry the reallocated compact paddings/pitch', () => {
    expect(rule(confirmDialogCss, '.confirm-body')).toMatch(/padding:\s*8px 16px 10px/);
    const btn = rule(confirmDialogCss, '.confirm-actions button');
    expect(btn).toMatch(/padding:\s*6px 12px/);
    expect(btn).toMatch(/line-height:\s*1\.3/);
  });
});

// ── T4: Trash reflow wrap/stack (mechanism pin) ────────────────────────────
describe('Stage13 T4 — Trash toolbar/rows wrap within the inline size', () => {
  it('toolbar and action row wrap instead of overflowing', () => {
    expect(rule(trashPanelCss, '.trash-toolbar')).toMatch(/flex-wrap:\s*wrap/);
    expect(rule(trashPanelCss, '.trash-actions')).toMatch(/flex-wrap:\s*wrap/);
    expect(rule(trashPanelCss, '.trash-actions')).toMatch(/min-width:\s*0/);
  });

  it('panel can shrink inside its flex column parent', () => {
    expect(rule(trashPanelCss, '.trash-panel')).toMatch(/min-width:\s*0/);
  });

  it('rows wrap so the Restore action stacks below instead of clipping', () => {
    expect(rule(trashRowCss, '.trash-row')).toMatch(/flex-wrap:\s*wrap/);
    expect(rule(trashRowCss, '.row-main')).toMatch(/min-width:\s*0/);
    expect(rule(trashRowCss, '.btn-restore')).toMatch(/max-width:\s*100%/);
  });
});

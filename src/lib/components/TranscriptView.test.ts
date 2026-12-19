// @vitest-environment jsdom
import { render, screen, cleanup } from '@testing-library/svelte';
import { fireEvent } from '@testing-library/dom';
import { afterEach, describe, expect, it, vi } from 'vitest';
import TranscriptView from './TranscriptView.svelte';
// The component's own source, untransformed — used by the prominence pin.
import componentSource from './TranscriptView.svelte?raw';

// Uncertainty-honesty fix: unlabeled sections must be visually distinct from
// labeled sections (never silently continue the previous speaker), and a
// transcript-level caveat must be visible above the scrolling transcript.

// B3 regression: the stored/copied transcript text format is
// `HH:MM:SS,mmm --> HH:MM:SS,mmm [Speaker N]\ntext` (1-based labels from
// format_transcript_with_speakers). When metadata segments are absent the
// rich view must parse that format into badges — and the badge numbering
// must match the labels in the text.
const STORED_TWO_SPEAKER = [
  '00:00:01,340 --> 00:00:03,750 [Speaker 1]',
  'Good, good. You need some refills today.',
  '',
  '00:00:04,100 --> 00:00:06,000 [Speaker 2]',
  'Yes, please.',
  '',
  '00:00:06,500 --> 00:00:08,000 [Speaker 1]',
  'Great.',
].join('\n');

describe('TranscriptView speaker fallback parsing', () => {
  afterEach(cleanup);

  it('renders 1-based Speaker badges from the stored text format', () => {
    render(TranscriptView, { value: STORED_TWO_SPEAKER });
    // Speaker 1 has two turns → two badges; use getAllByText.
    expect(screen.getAllByText('Speaker 1').length).toBe(2);
    expect(screen.getAllByText('Speaker 2').length).toBe(1);
    // 0-based labels were the pre-fix off-by-one — must never appear.
    expect(screen.queryByText('Speaker 0')).toBeNull();
    expect(screen.getByText('Yes, please.')).toBeTruthy();
  });

  it('renders plain unlabeled text without badges', () => {
    render(TranscriptView, { value: 'Just a plain transcript.' });
    expect(screen.queryByText('Speaker 1')).toBeNull();
    expect(screen.getByText('Just a plain transcript.')).toBeTruthy();
  });

  // Codie follow-up / repo-auditor legacy acceptance: recordings persisted
  // BEFORE the 1-based canonical fix carry 0-based bracketed labels. They
  // must render with a "Speaker 0" badge VERBATIM — never renumbered to
  // Speaker 1 (silent attribution change) and never rewritten. Rendering
  // is read-only: `value` must be unchanged after mount.
  it('renders legacy zero-based [Speaker 0] stored text verbatim, no renumber, no mutation', async () => {
    const legacy = [
      '00:00:01,340 --> 00:00:03,750 [Speaker 0]',
      'Old zero-based first turn.',
      '',
      '00:00:04,100 --> 00:00:06,000 [Speaker 1]',
      'Old second turn.',
    ].join('\n');
    // No persistence side effect: rendering must never fire onChange —
    // asserted on the spy (badge-text equality alone doesn't prove it).
    const onChange = vi.fn();
    render(TranscriptView, { value: legacy, onChange });
    // Verbatim: the stored numbers become the badges, unchanged.
    expect(screen.getAllByText('Speaker 0').length).toBe(1);
    expect(screen.getAllByText('Speaker 1').length).toBe(1);
    // No renumbering side effect: a "Speaker 2" badge must not be invented.
    expect(screen.queryByText('Speaker 2')).toBeNull();
    expect(screen.getByText('Old zero-based first turn.')).toBeTruthy();
    // Flush the parse debounce, then assert onChange never fired.
    await new Promise((r) => setTimeout(r, 50));
    expect(onChange).not.toHaveBeenCalled();
  });

  // Compatibility pin (review regression): the legacy COLON form
  // (`Speaker N: text` paragraphs) must keep rendering badges alongside
  // the bracketed canonical form — the bracketed parser supplements, it
  // does not replace.
  it('renders colon-formatted Speaker N: paragraphs with badges (both formats supported)', () => {
    const colonForm = [
      'Speaker 1: Hello, how are you today?',
      '',
      'Speaker 2: Fine, thanks.',
    ].join('\n');
    render(TranscriptView, { value: colonForm });
    expect(screen.getAllByText('Speaker 1').length).toBe(1);
    expect(screen.getAllByText('Speaker 2').length).toBe(1);
    expect(screen.getByText('Hello, how are you today?')).toBeTruthy();
  });

  // Mixed content: one transcript carrying both conventions — every
  // labeled paragraph must badge under its own format.
  it('renders mixed bracketed and colon formats in the same transcript', () => {
    const mixed = [
      '00:00:01,340 --> 00:00:03,750 [Speaker 1]',
      'Bracketed canonical turn.',
      '',
      'Speaker 2: Colon-formatted turn.',
    ].join('\n');
    render(TranscriptView, { value: mixed });
    expect(screen.getAllByText('Speaker 1').length).toBe(1);
    expect(screen.getAllByText('Speaker 2').length).toBe(1);
    expect(screen.getByText('Bracketed canonical turn.')).toBeTruthy();
    expect(screen.getByText('Colon-formatted turn.')).toBeTruthy();
  });
});

// Uncertainty-honesty: unlabeled sections must never silently read as a
// continuation of the previous speaker, and a transcript-level caveat must
// be visible above the scrolling transcript so a clinician knows speaker
// labels are unverified before quoting them.
describe('TranscriptView uncertainty honesty', () => {
  afterEach(cleanup);

  it('shows a "Speaker unassigned" heading for unlabeled sections between speakers', () => {
    const transcript = [
      'Speaker 1: Hello, how are you?',
      '',
      'Some background noise or unattributable speech.',
      '',
      'Speaker 2: I am fine, thanks.',
    ].join('\n');
    render(TranscriptView, { value: transcript });
    const headings = screen.getAllByText('Speaker unassigned');
    expect(headings.length).toBe(1);
    expect(screen.getByText('Some background noise or unattributable speech.')).toBeTruthy();
    // Must NOT say "Unknown speaker" (implies an extra identified person).
    expect(screen.queryByText('Unknown speaker')).toBeNull();
    expect(screen.queryByText(/unknown speaker/i)).toBeNull();
  });

  it('shows one heading per contiguous unlabeled block, never merged across attributed passages', () => {
    const transcript = [
      'Speaker 1: First turn.',
      '',
      'Unlabeled passage A.',
      '',
      'Speaker 2: Middle turn.',
      '',
      'Unlabeled passage B.',
      '',
      'Speaker 1: Final turn.',
    ].join('\n');
    render(TranscriptView, { value: transcript });
    const headings = screen.getAllByText('Speaker unassigned');
    expect(headings.length).toBe(2);
  });

  it('multi-paragraph unlabeled text (outcome unknown) shows the status message, not fabricated unassigned headings', () => {
    // #108 finding (a) REWRITE: the pre-fix version of this test asserted
    // the defect — that three plain paragraphs (outcome defaults to
    // 'unknown') manufacture "Speaker unassigned" headings. Paragraph count
    // is not evidence that analysis ran. Unknown keeps its status message.
    const transcript = [
      'First paragraph of unattributed speech.',
      '',
      'Second paragraph of unattributed speech.',
      '',
      'Third paragraph of unattributed speech.',
    ].join('\n');
    render(TranscriptView, { value: transcript });
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(screen.getByText('Speaker-labelling status unavailable')).toBeTruthy();
    // The body renders as one plain-text node (no fabricated sections),
    // so assert containment rather than per-paragraph elements.
    const body = document.querySelector('.plain-text, .unknown-value');
    expect(body?.textContent).toContain('First paragraph of unattributed speech.');
    expect(body?.textContent).toContain('Third paragraph of unattributed speech.');
  });

  it('displays a persistent transcript-level caveat above the sections', () => {
    const transcript = [
      'Speaker 1: Hello.',
      '',
      'Speaker 2: Hi there.',
    ].join('\n');
    render(TranscriptView, { value: transcript });
    const caveat = screen.getByText(
      'Speaker labels are automatic and unverified. Check who spoke before attributing a quote or statement.',
    );
    expect(caveat).toBeTruthy();
    // Must NOT be a role=alert (descriptive, not an interrupting warning).
    expect(caveat.getAttribute('role')).not.toBe('alert');
  });

  it('keeps the caveat visible during editing', async () => {
    const transcript = 'Speaker 1: Hello.\n\nSpeaker 2: Hi.';
    render(TranscriptView, { value: transcript });
    // Click Edit to enter editing mode.
    const editButton = screen.getByText('Edit');
    await editButton.click();
    // Caveat must still be present in the DOM.
    expect(
      screen.getByText(
        'Speaker labels are automatic and unverified. Check who spoke before attributing a quote or statement.',
      ),
    ).toBeTruthy();
  });

  it('preserves single-paragraph plain text rendering (no headings, no caveat)', () => {
    // Single paragraph, no speaker labels — diarization-disabled state.
    // Must remain plain text, not show "Speaker unassigned".
    render(TranscriptView, { value: 'Just a plain transcript.' });
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(
      screen.queryByText(
        'Speaker labels are automatic and unverified. Check who spoke before attributing a quote or statement.',
      ),
    ).toBeNull();
    expect(screen.getByText('Just a plain transcript.')).toBeTruthy();
  });

  // Codie test gap: rail-colour non-inheritance — an unassigned block must
  // never inherit the preceding speaker's accent colour. The dashed border
  // uses var(--border), not the previous speaker's palette entry.
  it('unassigned block rail uses neutral border, never inherits preceding speaker colour', () => {
    const transcript = [
      'Speaker 1: First attributed turn.',
      '',
      'Unattributable passage here.',
      '',
      'Speaker 2: Second attributed turn.',
    ].join('\n');
    render(TranscriptView, { value: transcript });
    // Find the unlabeled section by its heading.
    const unlabeledHeading = screen.getByText('Speaker unassigned');
    const unlabeledSection = unlabeledHeading.closest('.speaker-section.unlabeled');
    expect(unlabeledSection).toBeTruthy();
    // The unlabeled section must have the 'unlabeled' class, which applies
    // the dashed rail (4px dashed var(--text-secondary) since #108).
    expect(unlabeledSection!.classList.contains('unlabeled')).toBe(true);
    // Speaker sections must NOT have the unlabeled class (they get solid borders
    // with speaker-specific colors via inline style).
    const speaker1Section = screen.getByText('First attributed turn.').closest('.speaker-section');
    expect(speaker1Section).toBeTruthy();
    expect(speaker1Section!.classList.contains('unlabeled')).toBe(false);
  });

  // Codie Warning 1 fix: single-paragraph all-null diarized result must show
  // unassigned status via the outcome prop, never silently fall through to
  // plain text. This is the exact case the contract forbids.
  it('single-paragraph all-null diarized result shows unassigned status (outcome=completed)', () => {
    // Diarization ran but produced no speaker labels — segments exist but all
    // speaker fields are null. Must render structured view with "Speaker
    // unassigned" heading, not silent plain text.
    const segments = [
      { speaker: null, text: 'Single paragraph of unattributed speech.', start: 0, end: 5 },
    ];
    render(TranscriptView, {
      value: 'Single paragraph of unattributed speech.',
      segments,
      diarizationOutcome: 'completed',
    });
    // Must show the unassigned heading, not silent plain text.
    expect(screen.getByText('Speaker unassigned')).toBeTruthy();
    expect(screen.getByText('Single paragraph of unattributed speech.')).toBeTruthy();
    // Caveat must be visible (diarization ran).
    expect(
      screen.getByText(
        'Speaker labels are automatic and unverified. Check who spoke before attributing a quote or statement.',
      ),
    ).toBeTruthy();
  });

  it('diarization failed outcome shows unassigned status for all-null segments', () => {
    // Diarization was attempted but errored — distinct from 'off' and from
    // 'completed with unassigned passages'.
    const segments = [
      { speaker: null, text: 'Diarization failed, no labels available.', start: 0, end: 5 },
    ];
    render(TranscriptView, {
      value: 'Diarization failed, no labels available.',
      segments,
      diarizationOutcome: 'failed',
    });
    // Must show structured view with unassigned heading.
    expect(screen.getByText('Speaker unassigned')).toBeTruthy();
    expect(screen.getByText('Diarization failed, no labels available.')).toBeTruthy();
  });

  it('diarization off with single-paragraph plain text remains plain (no headings)', () => {
    // Diarization disabled, single paragraph — must remain plain text even
    // when passed as segments with all-null speakers.
    const segments = [
      { speaker: null, text: 'Just plain text, no diarization attempted.', start: 0, end: 5 },
    ];
    render(TranscriptView, {
      value: 'Just plain text, no diarization attempted.',
      segments,
      diarizationOutcome: 'off',
    });
    // Must NOT show unassigned heading or caveat.
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(
      screen.queryByText(
        'Speaker labels are automatic and unverified. Check who spoke before attributing a quote or statement.',
      ),
    ).toBeNull();
    expect(screen.getByText('Just plain text, no diarization attempted.')).toBeTruthy();
  });
});

// ── Slice 2d: the 'skipped' outcome (requested but did not run) ─────────────

describe('TranscriptView skipped outcome rendering', () => {
  afterEach(cleanup);

  // All six contract outcomes transported at the component boundary — the
  // render must stay distinct per value (same enum the parent validates).
  const outcomes = ['off', 'skipped', 'failed', 'completed', 'completed-with-unassigned', 'unknown'] as const;

  it('accepts every contract outcome value without coercion', () => {
    for (const outcome of outcomes) {
      cleanup();
      // All-null segments: the shape a skipped/not-run transcript has.
      const segments = [{ speaker: null, text: `Synthetic text for ${outcome}.`, start: 0, end: 5 }];
      render(TranscriptView, {
        value: `Synthetic text for ${outcome}.`,
        segments,
        diarizationOutcome: outcome,
      });
      // Smoke: the transcript text always renders.
      expect(screen.getByText(`Synthetic text for ${outcome}.`)).toBeTruthy();
    }
  });

  it('renders the skipped banner with confirming reason wording', () => {
    const onOpenAudioSettings = vi.fn();
    render(TranscriptView, {
      value: 'Synthetic transcript content for testing.',
      diarizationOutcome: 'skipped',
      skipReason: 'models_unavailable',
      onOpenAudioSettings,
    });
    expect(screen.getByText("Speaker labelling wasn't run")).toBeTruthy();
    expect(
      screen.getByText("Required models weren't available for this transcription"),
    ).toBeTruthy();
    // Distinct from the unknown message.
    expect(
      screen.queryByText('Speaker-labelling status unavailable'),
    ).toBeNull();
    // Affordance present and wired.
    const button = screen.getByRole('button', { name: 'Open Audio settings' });
    expect(button).toBeTruthy();
    expect(onOpenAudioSettings).not.toHaveBeenCalled();
    fireEvent.click(button);
    expect(onOpenAudioSettings).toHaveBeenCalledTimes(1);
  });

  it('renders the skipped banner with generic wording when reason is missing', () => {
    render(TranscriptView, {
      value: 'Synthetic transcript content for testing.',
      diarizationOutcome: 'skipped',
    });
    expect(screen.getByText("Speaker labelling wasn't run")).toBeTruthy();
    expect(
      screen.getByText('Speaker labelling was not run for this recording'),
    ).toBeTruthy();
    // Never invents the models cause.
    expect(
      screen.queryByText("Required models weren't available for this transcription"),
    ).toBeNull();
  });

  it('skipped renders the transcript as plain text with no unassigned headings', () => {
    // Labelling never ran: rendering all-null segments as "Speaker
    // unassigned" would assert an attribution attempt that never happened.
    const segments = [
      { speaker: null, text: 'First synthetic paragraph.', start: 0, end: 5 },
    ];
    render(TranscriptView, {
      value: 'First synthetic paragraph.',
      segments,
      diarizationOutcome: 'skipped',
    });
    expect(screen.getByText('First synthetic paragraph.')).toBeTruthy();
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(screen.getByText("Speaker labelling wasn't run")).toBeTruthy();
  });

  it('does not render the skipped banner for any other outcome', () => {
    for (const outcome of outcomes.filter((o) => o !== 'skipped')) {
      cleanup();
      render(TranscriptView, {
        value: `Synthetic text for ${outcome}.`,
        diarizationOutcome: outcome,
      });
      expect(screen.queryByText("Speaker labelling wasn't run")).toBeNull();
      expect(screen.getByText(`Synthetic text for ${outcome}.`)).toBeTruthy();
    }
  });
});

// ── Review contract line F: persisted 'failed' stays distinguishable ────────
// A failed labelling run must not render as "analysis completed but could
// not identify speakers". The banner is symmetric to diarization-skipped:
// same structure, at-least-equal prominence, reason from the PERSISTED
// diarization_reason only.

describe('TranscriptView failed outcome rendering', () => {
  afterEach(cleanup);

  it('renders the failed banner with data-testid, heading, and persisted reason', () => {
    render(TranscriptView, {
      value: 'Synthetic transcript of a failed-labelling run.',
      diarizationOutcome: 'failed',
      failReason: 'provider_error',
    });
    const banner = document.querySelector('[data-testid="diarization-failed"]');
    expect(banner).toBeTruthy();
    expect(screen.getByText('Speaker labelling failed')).toBeTruthy();
    // Confirming wording ONLY from the persisted bounded reason code.
    expect(
      screen.getByText('Speaker labelling errored during this transcription'),
    ).toBeTruthy();
  });

  it('failed with missing/unrecognised reason shows generic wording, never invents a cause', () => {
    render(TranscriptView, {
      value: 'Synthetic transcript with no persisted fail reason.',
      diarizationOutcome: 'failed',
    });
    expect(screen.getByText('Speaker labelling failed')).toBeTruthy();
    expect(
      screen.getByText('Speaker labelling failed for this recording'),
    ).toBeTruthy();
    // Never the provider-cause wording without the persisted code.
    expect(
      screen.queryByText('Speaker labelling errored during this transcription'),
    ).toBeNull();
  });

  it('failed is distinguishable from completed-with-unassigned for identical all-null bodies', () => {
    // Contract line F: identical fixture bodies, different outcome → the
    // visible text must differ (the exact reload indistinguishability
    // defect the review reproduced).
    const value = 'Synthetic body shared by both outcomes.';
    const segments = [{ speaker: null, text: 'Synthetic body shared by both outcomes.', start: 0, end: 5 }];

    cleanup();
    render(TranscriptView, { value, segments, diarizationOutcome: 'failed' });
    expect(document.querySelector('[data-testid="diarization-failed"]')).toBeTruthy();
    const failedText = document.body.textContent;

    cleanup();
    render(TranscriptView, { value, segments, diarizationOutcome: 'completed-with-unassigned' });
    expect(document.querySelector('[data-testid="diarization-failed"]')).toBeNull();
    const unassignedText = document.body.textContent;

    expect(failedText).not.toBe(unassignedText);
  });

  it('failed banner is at least as prominent as the skipped banner (symmetry pin)', () => {
    // jsdom does not inject Svelte 5 component styles, so computed-style
    // comparison is impossible in this environment. Pin the DECLARED rules
    // instead, straight from the component source (Vite ?raw import): the
    // failed banner's typography must match the skipped banner's exactly.
    // If someone makes the failure state visually subordinate, this fails.
    const source = componentSource;
    const size = (cls: string) => source.match(new RegExp(`\\.${cls}\\s*\\{[^}]*font-size:\\s*([^;]+);`, 's'))?.[1]?.trim();
    const weight = (cls: string) => source.match(new RegExp(`\\.${cls}\\s*\\{[^}]*font-weight:\\s*([^;]+);`, 's'))?.[1]?.trim();
    const pad = (cls: string) => source.match(new RegExp(`\\.${cls}\\s*\\{[^}]*padding:\\s*([^;]+);`, 's'))?.[1]?.trim();
    expect(size('failed-heading')).toBeTruthy();
    expect(size('failed-heading')).toBe(size('skipped-heading'));
    expect(weight('failed-heading')).toBe(weight('skipped-heading'));
    expect(size('failed-reason')).toBe(size('skipped-reason'));
    expect(pad('failed-status')).toBe(pad('skipped-status'));
    // Structural symmetry of the rendered banner: div > heading p + reason p.
    render(TranscriptView, {
      value: 'Synthetic transcript for structural symmetry.',
      diarizationOutcome: 'failed',
      failReason: 'provider_error',
    });
    const failed = document.querySelector('[data-testid="diarization-failed"]')!;
    const failedHeading = failed.querySelector('.failed-heading') as HTMLElement;
    const failedReason = failed.querySelector('.failed-reason') as HTMLElement;
    // #108 (d): the failure statement is a real heading (h3), not a styled
    // <p> — failed and completed must differ for heading navigation too.
    expect(failedHeading.tagName).toBe('H3');
    expect(failedReason.tagName).toBe('P');
    // Skipped banner symmetry: same heading level, same live-region role.
    const skipped = document.querySelector('[data-testid="diarization-skipped"]');
    expect(skipped).toBeNull(); // failed fixture renders no skipped banner
  });

  it('does not render the failed banner for any other outcome', () => {
    for (const outcome of ['off', 'skipped', 'completed', 'completed-with-unassigned', 'unknown'] as const) {
      cleanup();
      render(TranscriptView, {
        value: `Synthetic text for ${outcome}.`,
        diarizationOutcome: outcome,
      });
      expect(document.querySelector('[data-testid="diarization-failed"]')).toBeNull();
    }
  });
});

// ── #108: paragraph count must not manufacture attribution; edit access is
// outcome-independent; banner semantics for assistive tech ────────────────

describe('TranscriptView issue #108 render contract', () => {
  afterEach(cleanup);

  const MULTI_PARAGRAPH = [
    'First hand-written paragraph about refills.',
    '',
    'Second hand-written paragraph about follow-up.',
    '',
    'Third hand-written paragraph about labs.',
  ].join('\n');

  // Finding (a) / contract line E: for off/skipped/unknown, a multi-paragraph
  // hand-written note must NOT render "Speaker unassigned" headings or the
  // automatic-label caveat. Paragraph count is not evidence that analysis ran.
  it('off + multi-paragraph text renders paragraphs without unassigned headings or caveat', () => {
    render(TranscriptView, { value: MULTI_PARAGRAPH, diarizationOutcome: 'off' });
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(
      screen.queryByText(
        'Speaker labels are automatic and unverified. Check who spoke before attributing a quote or statement.',
      ),
    ).toBeNull();
    // Renders as ONE plain-text node containing all three paragraphs.
    const body = document.querySelector('.plain-text');
    expect(body?.textContent).toContain('First hand-written paragraph about refills.');
    expect(body?.textContent).toContain('Second hand-written paragraph about follow-up.');
    expect(body?.textContent).toContain('Third hand-written paragraph about labs.');
  });

  it('skipped + multi-paragraph text keeps its banner and never contradicts it with unassigned headings', () => {
    render(TranscriptView, { value: MULTI_PARAGRAPH, diarizationOutcome: 'skipped' });
    // The banner is the truthful statement…
    expect(screen.getByText("Speaker labelling wasn't run")).toBeTruthy();
    // …so the body must not simultaneously assert an attribution attempt.
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(
      screen.queryByText(
        'Speaker labels are automatic and unverified. Check who spoke before attributing a quote or statement.',
      ),
    ).toBeNull();
    const body = document.querySelector('.plain-text');
    expect(body?.textContent).toContain('First hand-written paragraph about refills.');
  });

  it('unknown + multi-paragraph text keeps its status message (paragraph count no longer swallows it)', () => {
    render(TranscriptView, { value: MULTI_PARAGRAPH, diarizationOutcome: 'unknown' });
    expect(screen.getByText('Speaker-labelling status unavailable')).toBeTruthy();
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    const body = document.querySelector('.unknown-value');
    expect(body?.textContent).toContain('First hand-written paragraph about refills.');
  });

  it('completed-with-unassigned + all-null multi-paragraph text still renders real unassigned headings', () => {
    // The fix must not over-correct: a REAL unassigned result keeps its
    // explicit headings (outcome, not paragraph count, drives them).
    const segments = [
      { speaker: null, text: 'First unattributed turn.', start: 0, end: 5 },
      { speaker: null, text: 'Second unattributed turn.', start: 5, end: 10 },
    ];
    render(TranscriptView, {
      value: 'First unattributed turn.\n\nSecond unattributed turn.',
      segments,
      diarizationOutcome: 'completed-with-unassigned',
    });
    expect(screen.getByText('Speaker unassigned')).toBeTruthy();
    const body = document.querySelector('.speaker-text');
    expect(body?.textContent).toContain('First unattributed turn.');
    expect(body?.textContent).toContain('Second unattributed turn.');
  });

  // Finding (b) / contract line G: outcome messaging must never control
  // access to editing. EVERY outcome offers Edit — including 'unknown'
  // (previously the branch that swallowed the toolbar entirely).
  it('every outcome offers the Edit action', () => {
    for (const outcome of ['off', 'skipped', 'failed', 'completed', 'completed-with-unassigned', 'unknown'] as const) {
      cleanup();
      render(TranscriptView, {
        value: MULTI_PARAGRAPH,
        diarizationOutcome: outcome,
      });
      expect(screen.getByRole('button', { name: 'Edit' }), `outcome '${outcome}'`).toBeTruthy();
    }
  });

  it('unknown single-paragraph transcript renders its status AND an Edit button (the #108 repro)', async () => {
    // The exact live repro from the issue: legacy transcript, missing
    // metadata, single paragraph — previously zero buttons.
    render(TranscriptView, {
      value: 'Legacy transcript with missing metadata.',
      diarizationOutcome: 'unknown',
    });
    expect(screen.getByText('Speaker-labelling status unavailable')).toBeTruthy();
    const edit = screen.getByRole('button', { name: 'Edit' });
    expect(edit).toBeTruthy();
    // And it actually works: editing opens the textarea.
    await fireEvent.click(edit);
    expect(document.querySelector('textarea')).toBeTruthy();
  });

  // Finding (d): banner semantics. The failure statement must be a real
  // heading and the banner a live region, so failed ≠ completed for
  // assistive tech — not only in visible pixels.
  it('failed and skipped banners carry role=status and real headings (a11y structure)', () => {
    cleanup();
    render(TranscriptView, { value: 'x', diarizationOutcome: 'failed' });
    const failed = document.querySelector('[data-testid="diarization-failed"]')!;
    expect(failed.getAttribute('role')).toBe('status');
    expect(failed.querySelector('.failed-heading')!.tagName).toBe('H3');

    cleanup();
    render(TranscriptView, { value: 'x', diarizationOutcome: 'skipped' });
    const skipped = document.querySelector('[data-testid="diarization-skipped"]')!;
    expect(skipped.getAttribute('role')).toBe('status');
    expect(skipped.querySelector('.skipped-heading')!.tagName).toBe('H3');
  });

  it('completed is deliberately not announced (no banner, no live region) — decision per #108', () => {
    // Success is signalled only by the ABSENCE of a banner. If someone adds
    // a completion banner, make that a conscious change by editing this pin.
    render(TranscriptView, {
      value: 'Clean completed transcript.',
      diarizationOutcome: 'completed',
      segments: [{ speaker: 'Speaker 1', text: 'Clean completed transcript.', start: 0, end: 5 }],
    });
    expect(document.querySelector('[data-testid="diarization-failed"]')).toBeNull();
    expect(document.querySelector('[data-testid="diarization-skipped"]')).toBeNull();
    expect(document.querySelectorAll('[role="status"]').length).toBe(0);
  });

  it('P1-33: doneEdit syncs parseCache immediately without a 400ms flash of pre-edit text', async () => {
    vi.useFakeTimers();
    try {
      const initial = '00:00:01,000 --> 00:00:02,000 [Speaker 1]\nOriginal wording.';
      const edited = '00:00:01,000 --> 00:00:02,000 [Speaker 1]\nUpdated wording immediately.';
      const onChange = vi.fn(() => true);

      const { rerender } = render(TranscriptView, {
        value: initial,
        diarizationOutcome: 'completed',
        onChange,
      });
      expect(screen.getByText('Original wording.')).toBeTruthy();

      await fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
      const textarea = document.querySelector('textarea') as HTMLTextAreaElement;
      await fireEvent.input(textarea, { target: { value: edited } });
      await fireEvent.click(screen.getByRole('button', { name: 'Done' }));
      await rerender({ value: edited, diarizationOutcome: 'completed', onChange });

      // Immediately after Done (0ms elapsed — before the 400ms debounce), the
      // updated wording must already be rendered and the old wording gone.
      expect(screen.getByText('Updated wording immediately.')).toBeTruthy();
      expect(screen.queryByText('Original wording.')).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it('#12-12: Edit -> Done without typing skips onChange', async () => {
    const onChange = vi.fn(() => true);
    render(TranscriptView, {
      value: '00:00:01,000 --> 00:00:02,000 [Speaker 1]\nUntouched wording.',
      diarizationOutcome: 'completed',
      onChange,
    });
    await fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    await fireEvent.click(screen.getByRole('button', { name: 'Done' }));
    expect(onChange).not.toHaveBeenCalled();
  });

  it('#12-13: CRLF paragraph breaks split speakers cleanly and merge consecutive identical speaker blocks', () => {
    const crlf = [
      '00:00:01,000 --> 00:00:02,000 [Speaker 1]',
      'First clause.',
      '',
      '00:00:02,500 --> 00:00:04,000 [Speaker 1]',
      'Second clause same speaker.',
      '',
      '00:00:04,500 --> 00:00:06,000 [Speaker unassigned]',
      'Unattributed one.',
      '',
      '00:00:06,200 --> 00:00:07,000 [Speaker unassigned]',
      'Unattributed two.',
      '',
      '00:00:07,500 --> 00:00:09,000 [Speaker 2]',
      'Reply from speaker two.',
    ].join('\r\n');

    render(TranscriptView, { value: crlf, diarizationOutcome: 'completed-with-unassigned' });
    // Consecutive Speaker 1 blocks merge into 1 badge; consecutive unassigned merge into 1 heading; Speaker 2 is separate.
    expect(screen.getAllByText('Speaker 1').length).toBe(1);
    expect(screen.getAllByText('Speaker unassigned').length).toBe(1);
    expect(screen.getAllByText('Speaker 2').length).toBe(1);
    expect(screen.getByText('First clause. Second clause same speaker.')).toBeTruthy();
    expect(screen.getByText('Unattributed one. Unattributed two.')).toBeTruthy();
    expect(screen.getByText('Reply from speaker two.')).toBeTruthy();
  });

  it('#12-14: renders dedicated wording for failReason="word_alignment_incomplete"', () => {
    render(TranscriptView, {
      value: 'Unaligned transcript body.',
      diarizationOutcome: 'failed',
      failReason: 'word_alignment_incomplete',
    });
    expect(screen.getByText('Speaker labelling failed')).toBeTruthy();
    expect(
      screen.getByText('Word timestamps could not be aligned reliably, so speaker labels were omitted'),
    ).toBeTruthy();
  });
});

describe('TranscriptView clinical role labels (Clinician / Patient)', () => {
  afterEach(cleanup);

  it('parses timestamped and bare [Clinician] / [Patient] blocks without falling back to Speaker unassigned', () => {
    const transcript = [
      '00:00:01,000 --> 00:00:03,500 [Clinician]',
      'How has your breathing been this week?',
      '',
      '00:00:04,000 --> 00:00:06,500 [Patient]',
      'Much better since starting the inhaler.',
      '',
      '[Clinician]',
      'Glad to hear that.',
    ].join('\n');

    render(TranscriptView, { value: transcript, diarizationOutcome: 'completed' });
    expect(screen.getAllByText('Clinician')).toHaveLength(2);
    expect(screen.getAllByText('Patient')).toHaveLength(1);
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(screen.getByText('How has your breathing been this week?')).toBeTruthy();
    expect(screen.getByText('Much better since starting the inhaler.')).toBeTruthy();
    expect(screen.getByText('Glad to hear that.')).toBeTruthy();
  });

  it('parses colon-formatted Clinician: / Patient: paragraphs and ignores plain clinical prose', () => {
    const colonTranscript = [
      'Clinician: Any chest pain or shortness of breath?',
      '',
      'Patient: No chest pain.',
    ].join('\n');

    render(TranscriptView, { value: colonTranscript, diarizationOutcome: 'completed' });
    expect(screen.getAllByText('Clinician')).toHaveLength(1);
    expect(screen.getAllByText('Patient')).toHaveLength(1);
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(screen.getByText('Any chest pain or shortness of breath?')).toBeTruthy();
    expect(screen.getByText('No chest pain.')).toBeTruthy();

    // Plain prose starting with "Patient" without a colon must NOT manufacture a Patient badge.
    cleanup();
    render(TranscriptView, {
      value: 'Patient denies chest pain or dyspnea.',
      diarizationOutcome: 'off',
    });
    expect(screen.queryByText('Patient')).toBeNull();
    expect(screen.getByText('Patient denies chest pain or dyspnea.')).toBeTruthy();
  });

  it('handles CRLF breaks and merges consecutive identical [Clinician]/[Patient] blocks', () => {
    const crlf = [
      '00:00:01,000 --> 00:00:02,000 [Clinician]',
      'First clinical question.',
      '',
      '00:00:02,500 --> 00:00:04,000 [Clinician]',
      'Follow-up question.',
      '',
      '00:00:04,500 --> 00:00:06,000 [Speaker unassigned]',
      'Brief muffled crosstalk.',
      '',
      '00:00:06,500 --> 00:00:08,000 [Patient]',
      'First answer clause.',
      '',
      '00:00:08,500 --> 00:00:10,000 [Patient]',
      'Second answer clause.',
    ].join('\r\n');

    render(TranscriptView, { value: crlf, diarizationOutcome: 'completed-with-unassigned' });
    expect(screen.getAllByText('Clinician')).toHaveLength(1);
    expect(screen.getAllByText('Patient')).toHaveLength(1);
    expect(screen.getAllByText('Speaker unassigned')).toHaveLength(1);
    expect(screen.getByText('First clinical question. Follow-up question.')).toBeTruthy();
    expect(screen.getByText('Brief muffled crosstalk.')).toBeTruthy();
    expect(screen.getByText('First answer clause. Second answer clause.')).toBeTruthy();
  });

  it('supports segment-mode Clinician / Patient rendering and edited text-mode roundtrip', async () => {
    const segments = [
      { speaker: 'Clinician', text: 'Let us review your blood pressure.', start: 0, end: 3 },
      { speaker: 'Patient', text: 'It was 128 over 78 this morning.', start: 3.5, end: 7 },
    ];
    const initialText = [
      '00:00:00,000 --> 00:00:03,000 [Clinician]',
      'Let us review your blood pressure.',
      '',
      '00:00:03,500 --> 00:00:07,000 [Patient]',
      'It was 128 over 78 this morning.',
    ].join('\n');
    const editedText = [
      '00:00:00,000 --> 00:00:03,000 [Clinician]',
      'Let us review your home blood pressure.',
      '',
      '00:00:03,500 --> 00:00:07,000 [Patient]',
      'It was 124 over 76 this morning.',
    ].join('\n');

    const onChange = vi.fn(() => true);
    const { rerender } = render(TranscriptView, {
      value: initialText,
      segments,
      diarizationOutcome: 'completed',
      onChange,
    });

    // Segment mode renders both role badges with no unassigned fallback.
    expect(screen.getAllByText('Clinician')).toHaveLength(1);
    expect(screen.getAllByText('Patient')).toHaveLength(1);
    expect(screen.queryByText('Speaker unassigned')).toBeNull();

    // Edit and save — parent strips stale segments after manual edit, leaving text-only mode.
    await fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    const textarea = document.querySelector('textarea') as HTMLTextAreaElement;
    await fireEvent.input(textarea, { target: { value: editedText } });
    await fireEvent.click(screen.getByRole('button', { name: 'Done' }));
    expect(onChange).toHaveBeenCalledWith(editedText);

    await rerender({
      value: editedText,
      segments: undefined,
      diarizationOutcome: 'completed',
      onChange,
    });

    // Edited text-mode roundtrip still renders attributed Clinician / Patient badges.
    expect(screen.getAllByText('Clinician')).toHaveLength(1);
    expect(screen.getAllByText('Patient')).toHaveLength(1);
    expect(screen.queryByText('Speaker unassigned')).toBeNull();
    expect(screen.getByText('Let us review your home blood pressure.')).toBeTruthy();
    expect(screen.getByText('It was 124 over 76 this morning.')).toBeTruthy();
  });

  it('assigns deterministic WCAG slots (Clinician=slot-0, Patient=slot-1) even when Patient speaks first, and avoids colliding with Speaker 3', () => {
    const transcript = [
      '[Patient]',
      'I brought my spouse today.',
      '',
      '[Clinician]',
      'Welcome both of you.',
      '',
      '[Speaker 3]',
      'Hello doctor.',
    ].join('\n');

    render(TranscriptView, { value: transcript, diarizationOutcome: 'completed' });
    const clinicianBadge = screen.getByText('Clinician');
    const patientBadge = screen.getByText('Patient');
    const thirdBadge = screen.getByText('Speaker 3');

    expect(clinicianBadge.classList.contains('slot-0')).toBe(true);
    expect(patientBadge.classList.contains('slot-1')).toBe(true);
    expect(thirdBadge.classList.contains('slot-2')).toBe(true);
  });
});

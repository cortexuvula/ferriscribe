// @vitest-environment jsdom
import { render, screen, fireEvent, waitFor, cleanup } from '@testing-library/svelte';
import { onDestroy } from 'svelte';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const mockGetSettings = vi.fn();
const mockSaveSettings = vi.fn();
const mockSetOnboardingStarted = vi.fn();
vi.mock('../api/settings', async (original) => ({
  ...(await original<typeof import('../api/settings')>()),
  getSettings: (...args: unknown[]) => mockGetSettings(...args),
  saveSettings: (...args: unknown[]) => mockSaveSettings(...args),
  setOnboardingStarted: (...args: unknown[]) => mockSetOnboardingStarted(...args),
}));

vi.mock('../api/specialty', () => ({
  listSpecialtyPacks: vi.fn(async () => []),
}));

vi.mock('../api/audio', () => ({
  listAudioDevices: vi.fn(async () => []),
  runMicrophoneProbe: vi.fn(),
}));

vi.mock('@tauri-apps/plugin-dialog', () => ({
  open: vi.fn(async () => null),
}));

vi.mock('../stores/updater.svelte', () => ({
  updater: {
    startAutoCheck: vi.fn(),
    stopAutoCheck: vi.fn(),
  },
}));

// Lightweight Svelte 5 component stubs for the sibling-owned steps so we can
// test OnboardingWizard's full state machine, prop contracts, Back/Next/Skip,
// wide-card toggling, and finish/error handling deterministically.
function makeStepStub(
  name: string,
  build: (root: HTMLElement, props: Record<string, unknown>) => void,
) {
  return function StubComponent(anchor: Node, props: Record<string, unknown>) {
    const el = document.createElement('div');
    el.dataset.stub = name;
    build(el, props);
    anchor.parentNode?.insertBefore(el, anchor);
    onDestroy(() => el.remove());
  };
}

function addBtn(parent: HTMLElement, label: string, handler: () => void) {
  const btn = document.createElement('button');
  btn.type = 'button';
  btn.textContent = label;
  btn.addEventListener('click', handler);
  parent.appendChild(btn);
}

vi.mock('./onboarding/StepMode.svelte', () => ({
  default: makeStepStub('StepMode', (el, props) => {
    const h = document.createElement('h2');
    h.textContent = 'Choose setup mode';
    el.appendChild(h);
    const onSelect = props.onSelect as (m: 'local' | 'server' | 'host') => void;
    const onBack = props.onBack as () => void;
    const onSkipAll = props.onSkipAll as () => void;
    addBtn(el, 'Select Local', () => onSelect('local'));
    addBtn(el, 'Select Server', () => onSelect('server'));
    addBtn(el, 'Select Host', () => onSelect('host'));
    addBtn(el, 'Mode Back', () => onBack());
    addBtn(el, 'Mode Skip All', () => onSkipAll());
  }),
}));

vi.mock('./onboarding/StepProvider.svelte', () => ({
  default: makeStepStub('StepProvider', (el, props) => {
    const h = document.createElement('h2');
    h.textContent = 'AI Provider Step';
    el.appendChild(h);
    addBtn(el, 'Provider Back', () => (props.onBack as () => void)());
    addBtn(el, 'Provider Next', () => (props.onNext as () => void)());
    addBtn(el, 'Provider Skip', () => (props.onSkip as () => void)());
  }),
}));

vi.mock('./onboarding/StepModel.svelte', () => ({
  default: makeStepStub('StepModel', (el, props) => {
    const h = document.createElement('h2');
    h.textContent = 'Speech-to-Text Step';
    el.appendChild(h);
    addBtn(el, 'Model Back', () => (props.onBack as () => void)());
    addBtn(el, 'Model Next', () => (props.onNext as () => void)());
  }),
}));

vi.mock('./onboarding/StepPair.svelte', () => ({
  default: makeStepStub('StepPair', (el, props) => {
    const h = document.createElement('h2');
    h.textContent = 'Office Server Pair Step';
    el.appendChild(h);
    addBtn(el, 'Pair Back', () => (props.onBack as () => void)());
    addBtn(el, 'Pair Next', () => (props.onNext as () => void)());
  }),
}));

vi.mock('./onboarding/StepHostServer.svelte', () => ({
  default: makeStepStub('StepHostServer', (el, props) => {
    const h = document.createElement('h2');
    h.textContent = 'Host Office Server Step';
    el.appendChild(h);
    addBtn(el, 'Host Back', () => (props.onBack as () => void)());
    addBtn(el, 'Host Next', () => (props.onNext as () => void)());
  }),
}));

vi.mock('./onboarding/StepBackup.svelte', () => ({
  default: makeStepStub('StepBackup', (el, props) => {
    const h = document.createElement('h2');
    h.textContent = 'Backup Step';
    el.appendChild(h);
    const err = document.createElement('p');
    err.setAttribute('role', 'alert');
    err.dataset.backupErr = 'true';
    el.appendChild(err);
    addBtn(el, 'Backup Back', () => (props.onBack as () => void)());
    addBtn(el, 'Finish Backup', () => {
      void (props.onFinish as () => Promise<void>)().then(() => {
        err.textContent = (props.finishError as string | null) ?? '';
      });
    });
  }),
}));

import OnboardingWizard from './OnboardingWizard.svelte';
import { settings } from '../stores/settings.svelte';

const baseConfig = JSON.parse(JSON.stringify(settings.state));

beforeEach(async () => {
  vi.clearAllMocks();
  mockGetSettings.mockResolvedValue({ ...baseConfig, onboarding_completed: false });
  mockSaveSettings.mockResolvedValue(undefined);
  mockSetOnboardingStarted.mockResolvedValue(undefined);
  await settings.load();
});

afterEach(cleanup);

async function advanceToModeStep() {
  // Step 0: Welcome -> Step 1: Updates
  await fireEvent.click(screen.getByRole('button', { name: /Let's get started/i }));
  // Step 1: Updates -> Step 2: Language & Specialty
  await fireEvent.click(screen.getByRole('button', { name: /Skip for now/i }));
  await screen.findByRole('heading', { name: /Language & specialty/i });
  // Step 2: Language -> Step 3: Microphone
  await fireEvent.click(screen.getByRole('button', { name: /Skip for now/i }));
  await screen.findByRole('heading', { name: /Microphone check/i });
  // Step 3: Mic -> Step 4: Setup Mode
  await fireEvent.click(screen.getByRole('button', { name: /Skip for now/i }));
  await screen.findByRole('heading', { name: /Choose setup mode/i });
}

describe('OnboardingWizard', () => {
  it('calls setOnboardingStarted on mount and renders dialog + Step 1 progress from step 0', async () => {
    render(OnboardingWizard);

    await waitFor(() => expect(mockSetOnboardingStarted).toHaveBeenCalledTimes(1));

    const dialog = screen.getByRole('dialog');
    expect(dialog.getAttribute('aria-modal')).toBe('true');
    expect(dialog.textContent).toContain('Step 1 of 9 — Welcome');
  });

  it('always scopes data-theme="dark" on the onboarding overlay even when the app is in light mode', async () => {
    const prevTheme = document.documentElement.dataset.theme;
    document.documentElement.dataset.theme = 'light';
    try {
      const { container } = render(OnboardingWizard);
      const overlay = container.querySelector('.onboarding-overlay');
      expect(overlay?.getAttribute('data-theme')).toBe('dark');
      const dialog = screen.getByRole('dialog');
      expect(dialog.closest('[data-theme="dark"]')).toBe(overlay);

      // Selecting Light in StepWelcome updates app theme preference while keeping onboarding dark.
      const lightRadio = screen.getByRole('radio', { name: 'Light' });
      await fireEvent.click(lightRadio);
      expect(overlay?.getAttribute('data-theme')).toBe('dark');
    } finally {
      if (prevTheme === undefined) {
        delete document.documentElement.dataset.theme;
      } else {
        document.documentElement.dataset.theme = prevTheme;
      }
    }
  });

  it('supports Back navigation across pre-branch steps and moves focus to step heading', async () => {
    render(OnboardingWizard);

    await fireEvent.click(screen.getByRole('button', { name: /Let's get started/i }));
    const updatesHeading = await screen.findByRole('heading', { name: /Automatic updates/i });
    await waitFor(() => expect(document.activeElement).toBe(updatesHeading));
    expect(document.body.textContent).toContain('Step 2 of 9 — Updates');

    await fireEvent.click(screen.getByRole('button', { name: /Back/i }));
    const welcomeHeading = await screen.findByRole('heading', { name: /Welcome to FerriScribe/i });
    await waitFor(() => expect(document.activeElement).toBe(welcomeHeading));
    expect(document.body.textContent).toContain('Step 1 of 9 — Welcome');
  });

  it('walks the full Local branch (9 steps) with Next on StepFolder and lightweight StepBackup', async () => {
    render(OnboardingWizard);
    await advanceToModeStep();

    await fireEvent.click(screen.getByRole('button', { name: 'Select Local' }));
    expect(document.body.textContent).toContain('Step 6 of 9 — AI Provider & Model');

    await fireEvent.click(screen.getByRole('button', { name: 'Provider Next' }));
    expect(document.body.textContent).toContain('Step 7 of 9 — Speech-to-Text');

    await fireEvent.click(screen.getByRole('button', { name: 'Model Next' }));
    expect(document.body.textContent).toContain('Step 8 of 9 — Audio Folder');
    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));

    await waitFor(() => expect(document.body.textContent).toContain('Step 9 of 9 — Backup'));

    await fireEvent.click(screen.getByRole('button', { name: 'Finish Backup' }));
    await waitFor(() =>
      expect(mockSaveSettings).toHaveBeenLastCalledWith(
        expect.objectContaining({ onboarding_completed: true }),
      ),
    );
  });

  it('walks the full Server branch (8 steps) including StepBackup with pairedClient=true', async () => {
    render(OnboardingWizard);
    await advanceToModeStep();

    await fireEvent.click(screen.getByRole('button', { name: 'Select Server' }));
    expect(document.body.textContent).toContain('Step 6 of 8 — Office Server');

    await fireEvent.click(screen.getByRole('button', { name: 'Pair Next' }));
    expect(document.body.textContent).toContain('Step 7 of 8 — Audio Folder');

    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    await waitFor(() => expect(document.body.textContent).toContain('Step 8 of 8 — Backup'));

    await fireEvent.click(screen.getByRole('button', { name: 'Finish Backup' }));
    await waitFor(() =>
      expect(mockSaveSettings).toHaveBeenLastCalledWith(
        expect.objectContaining({ onboarding_completed: true }),
      ),
    );
  });

  it('walks the full Host branch (10 steps) with wide card on StepHostServer and lightweight StepBackup', async () => {
    render(OnboardingWizard);
    await advanceToModeStep();

    await fireEvent.click(screen.getByRole('button', { name: 'Select Host' }));
    expect(document.body.textContent).toContain('Step 6 of 10 — AI Provider & Model');

    await fireEvent.click(screen.getByRole('button', { name: 'Provider Next' }));
    expect(document.body.textContent).toContain('Step 7 of 10 — Speech-to-Text');

    await fireEvent.click(screen.getByRole('button', { name: 'Model Next' }));
    expect(document.body.textContent).toContain('Step 8 of 10 — Office Server');
    expect(screen.getByRole('dialog').classList.contains('wide')).toBe(true);

    await fireEvent.click(screen.getByRole('button', { name: 'Host Next' }));
    expect(document.body.textContent).toContain('Step 9 of 10 — Audio Folder');
    expect(screen.getByRole('dialog').classList.contains('wide')).toBe(false);

    await fireEvent.click(screen.getByRole('button', { name: /Next/i }));
    await waitFor(() => expect(document.body.textContent).toContain('Step 10 of 10 — Backup'));
  });

  it('exposes Skip remaining setup escape hatch and surfaces finishError on failure', async () => {
    render(OnboardingWizard);
    await advanceToModeStep();

    mockSaveSettings.mockRejectedValueOnce(new Error('sqlite locked'));
    await fireEvent.click(screen.getByRole('button', { name: 'Mode Skip All' }));

    const alert = await screen.findByRole('alert');
    expect(alert.textContent).toContain('sqlite locked');

    // Retry via header Skip remaining setup button succeeds
    mockSaveSettings.mockResolvedValueOnce(undefined);
    await fireEvent.click(screen.getByRole('button', { name: /Skip remaining setup/i }));
    await waitFor(() =>
      expect(mockSaveSettings).toHaveBeenLastCalledWith(
        expect.objectContaining({ onboarding_completed: true }),
      ),
    );
  });
});

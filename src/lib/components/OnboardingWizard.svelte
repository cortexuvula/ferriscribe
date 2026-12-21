<script lang="ts">
  import { onMount, tick } from 'svelte';
  import StepWelcome from './onboarding/StepWelcome.svelte';
  import StepUpdates from './onboarding/StepUpdates.svelte';
  import StepLanguage from './onboarding/StepLanguage.svelte';
  import StepMic from './onboarding/StepMic.svelte';
  import StepMode from './onboarding/StepMode.svelte';
  import StepProvider from './onboarding/StepProvider.svelte';
  import StepModel from './onboarding/StepModel.svelte';
  import StepPair from './onboarding/StepPair.svelte';
  import StepHostServer from './onboarding/StepHostServer.svelte';
  import StepFolder from './onboarding/StepFolder.svelte';
  import StepBackup from './onboarding/StepBackup.svelte';
  import { settings } from '../stores/settings.svelte';
  import { setOnboardingStarted } from '../api/settings';
  import { formatError } from '../types/errors';

  /// Pre-branch:
  ///   0 = Welcome
  ///   1 = Updates
  ///   2 = Language & Specialty
  ///   3 = Microphone
  ///   4 = Setup Mode
  /// Local ('local'):
  ///   5 = AI Provider & Model
  ///   6 = Speech-to-Text
  ///   7 = Audio Folder (isLastStep = false)
  ///   8 = Backup
  /// Server ('server'):
  ///   5 = Office Server (StepPair)
  ///   6 = Audio Folder (isLastStep = true)
  /// Host ('host'):
  ///   5 = AI Provider & Model
  ///   6 = Speech-to-Text
  ///   7 = Office Server (StepHostServer)
  ///   8 = Audio Folder (isLastStep = false)
  ///   9 = Backup
  type Mode = 'local' | 'server' | 'host' | null;

  let step = $state(0);
  let mode = $state<Mode>(null);
  let finishing = $state(false);
  let finishError = $state<string | null>(null);
  let stepBodyEl: HTMLDivElement | undefined = $state();

  const PRE_BRANCH = ['Welcome', 'Updates', 'Language & Specialty', 'Microphone', 'Setup Mode'];
  const LOCAL_STEPS = [...PRE_BRANCH, 'AI Provider & Model', 'Speech-to-Text', 'Audio Folder', 'Backup'];
  const SERVER_STEPS = [...PRE_BRANCH, 'Office Server', 'Audio Folder', 'Backup'];
  const HOST_STEPS = [...PRE_BRANCH, 'AI Provider & Model', 'Speech-to-Text', 'Office Server', 'Audio Folder', 'Backup'];

  const stepLabels = $derived(
    mode === 'server' ? SERVER_STEPS : mode === 'host' ? HOST_STEPS : LOCAL_STEPS,
  );
  const totalSteps = $derived(stepLabels.length);
  const currentLabel = $derived(stepLabels[step] ?? 'Setup');
  const isFinalStep = $derived(
    (mode === 'local' && step === 8) ||
      (mode === 'server' && step === 7) ||
      (mode === 'host' && step === 9),
  );
  const isWideStep = $derived(mode === 'host' && step === 7);

  onMount(() => {
    void setOnboardingStarted().catch((e) => {
      console.warn('Could not stamp onboarding_started:', e);
    });
  });

  // Move keyboard focus to the new step heading whenever the step changes so
  // focus does not drop to document.body when the clicked button unmounts.
  let hasMounted = false;
  $effect(() => {
    const _step = step;
    const _mode = mode;
    void _step;
    void _mode;
    if (!hasMounted) {
      hasMounted = true;
      return;
    }
    void tick().then(() => {
      const heading = stepBodyEl?.querySelector<HTMLElement>('h1, h2');
      if (heading) {
        if (!heading.hasAttribute('tabindex')) {
          heading.setAttribute('tabindex', '-1');
        }
        heading.focus();
      }
    });
  });

  function next() {
    if (step === 4 && mode === null) return;
    finishError = null;
    if (step < totalSteps - 1) step += 1;
  }

  function back() {
    finishError = null;
    if (step > 0) step -= 1;
  }

  function skip() {
    if (step === 4 && mode === null) return;
    finishError = null;
    if (step < totalSteps - 1) step += 1;
  }

  function selectMode(selected: 'local' | 'server' | 'host') {
    finishError = null;
    mode = selected;
    step = 5;
  }

  function returnToModeSelect() {
    finishError = null;
    step = 4;
  }

  async function finish(): Promise<boolean> {
    if (finishing) return false;
    finishing = true;
    finishError = null;
    try {
      await settings.updateField('onboarding_completed', true);
      return true;
    } catch (e) {
      finishError = formatError(e) || 'Could not save onboarding completion.';
      finishing = false; // allow retry
      return false;
    }
    // On success, App.svelte gates on committedState.onboarding_completed and
    // unmounts this wizard once persistence confirms.
  }
</script>

<div class="onboarding-overlay" data-theme="dark">
  <div
    class="onboarding-card"
    class:wide={isWideStep}
    role="dialog"
    aria-modal="true"
    aria-labelledby="onboarding-step-label"
  >
    <div class="wizard-header">
      <div class="progress-meta">
        <span id="onboarding-step-label" class="step-counter" aria-live="polite">
          Step {step + 1} of {totalSteps} — {currentLabel}
        </span>
        {#if step >= 2 && !isFinalStep}
          <button
            type="button"
            class="btn-skip-all"
            onclick={() => void finish()}
            disabled={finishing}
          >
            {finishing ? 'Finishing…' : 'Skip remaining setup'}
          </button>
        {/if}
      </div>
      <div class="progress" aria-hidden="true">
        {#each stepLabels as label, i (label + i)}
          <span class="dot" class:active={i === step} class:done={i < step}></span>
        {/each}
      </div>
    </div>

    {#if finishError && !isFinalStep}
      <p class="wizard-error" role="alert">Could not finish setup: {finishError}</p>
    {/if}

    <div class="step-body" bind:this={stepBodyEl}>
      {#if step === 0}
        <StepWelcome onContinue={next} />
      {:else if step === 1}
        <StepUpdates onNext={next} onBack={back} onSkip={skip} />
      {:else if step === 2}
        <StepLanguage onNext={next} onBack={back} onSkip={skip} />
      {:else if step === 3}
        <StepMic onNext={next} onBack={back} onSkip={skip} />
      {:else if step === 4}
        <StepMode
          selectedMode={mode}
          onSelect={selectMode}
          onBack={back}
          onSkipAll={() => void finish()}
        />
      {:else if mode === 'local' && step === 5}
        <StepProvider onNext={next} onBack={back} onSkip={skip} />
      {:else if mode === 'local' && step === 6}
        <StepModel onNext={next} onBack={back} onSkip={skip} />
      {:else if mode === 'local' && step === 7}
        <StepFolder isLastStep={false} onNext={next} onBack={back} />
      {:else if mode === 'local' && step === 8}
        <StepBackup onFinish={finish} onBack={back} {finishing} {finishError} />
      {:else if mode === 'server' && step === 5}
        <StepPair onNext={next} onBack={back} onSkip={skip} />
      {:else if mode === 'server' && step === 6}
        <StepFolder isLastStep={false} onNext={next} onBack={back} />
      {:else if mode === 'server' && step === 7}
        <StepBackup
          pairedClient={true}
          onFinish={finish}
          onBack={back}
          {finishing}
          {finishError}
        />
      {:else if mode === 'host' && step === 5}
        <StepProvider onNext={next} onBack={back} onSkip={skip} />
      {:else if mode === 'host' && step === 6}
        <StepModel onNext={next} onBack={back} onSkip={skip} />
      {:else if mode === 'host' && step === 7}
        <StepHostServer onNext={next} onBack={back} onSkip={skip} />
      {:else if mode === 'host' && step === 8}
        <StepFolder isLastStep={false} onNext={next} onBack={back} />
      {:else if mode === 'host' && step === 9}
        <StepBackup onFinish={finish} onBack={back} {finishing} {finishError} />
      {:else}
        <div class="fallback-state">
          <h2>Setup step unavailable</h2>
          <p>Choose a setup mode to continue, or skip remaining setup for now.</p>
          <div class="fallback-actions">
            <button type="button" class="btn-secondary" onclick={returnToModeSelect}>
              Choose setup mode
            </button>
            <button
              type="button"
              class="btn-primary"
              onclick={() => void finish()}
              disabled={finishing}
            >
              {finishing ? 'Finishing…' : 'Skip remaining setup'}
            </button>
          </div>
        </div>
      {/if}
    </div>
  </div>
</div>

<style>
  .onboarding-overlay {
    position: fixed;
    inset: 0;
    z-index: 1000;
    display: flex;
    align-items: center;
    justify-content: center;
    color-scheme: dark;
    color: var(--text-primary);
    background-color: var(--bg-primary);
    background-image: radial-gradient(
      ellipse at 50% 0%,
      color-mix(in srgb, var(--accent) 8%, var(--bg-primary)),
      var(--bg-primary) 70%
    );
    padding: 24px;
  }
  .onboarding-card {
    width: 100%;
    max-width: 560px;
    max-height: 90vh;
    overflow-y: auto;
    background-color: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-lg);
    padding: 28px 32px;
    display: flex;
    flex-direction: column;
    gap: 18px;
    transition: max-width 0.18s ease;
  }
  .onboarding-card.wide {
    max-width: 680px;
  }
  .wizard-header {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .progress-meta {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 8px;
  }
  .step-counter {
    font-size: 12px;
    font-weight: 600;
    color: var(--text-secondary);
  }
  .btn-skip-all {
    font-size: 12px;
    color: var(--text-secondary);
    background: none;
    border: none;
    cursor: pointer;
    text-decoration: underline;
    padding: 2px 4px;
  }
  .btn-skip-all:hover:not(:disabled) {
    color: var(--text-primary);
  }
  .progress {
    display: flex;
    gap: 6px;
    justify-content: center;
  }
  .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background-color: var(--border-input);
    transition: background-color 0.15s ease, width 0.15s ease;
  }
  .dot.active {
    background-color: var(--accent);
    width: 24px;
    border-radius: 4px;
  }
  .dot.done {
    background-color: var(--success);
  }
  .wizard-error {
    margin: 0;
    padding: 8px 10px;
    font-size: 12px;
    color: var(--danger-text);
    background-color: var(--danger-bg);
    border: 1px solid color-mix(in srgb, var(--danger) 40%, var(--border));
    border-radius: var(--radius-sm);
  }
  .step-body {
    flex: 1;
    min-height: 0;
  }
  .step-body :global(h1:focus:not(:focus-visible)),
  .step-body :global(h2:focus:not(:focus-visible)) {
    outline: none;
  }
  .fallback-state {
    display: flex;
    flex-direction: column;
    gap: 12px;
    text-align: center;
    align-items: center;
    padding: 12px 0;
  }
  .fallback-state h2 {
    margin: 0;
    font-size: 18px;
    color: var(--text-primary);
  }
  .fallback-state p {
    margin: 0;
    font-size: 13px;
    color: var(--text-secondary);
  }
  .fallback-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 10px;
    justify-content: center;
  }
  .btn-secondary {
    padding: 8px 14px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-secondary:hover:not(:disabled) {
    background-color: var(--bg-hover);
    border-color: var(--accent);
  }
  .btn-primary {
    padding: 8px 18px;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-inverse);
    background-color: var(--accent-solid);
    border: none;
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-primary:hover:not(:disabled) {
    background-color: var(--accent-solid-hover);
  }
</style>

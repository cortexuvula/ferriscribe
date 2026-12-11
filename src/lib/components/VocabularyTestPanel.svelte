<script lang="ts">
  import { testVocabularyCorrection, type CorrectionResult } from '../api/vocabulary';
  import { formatError } from '../types/errors';

  interface Props {
    resetSignal: number;
  }

  const { resetSignal }: Props = $props();

  let testInput = $state('');
  let testResult = $state<CorrectionResult | null>(null);
  let testError = $state<string | null>(null);
  let testing = $state(false);

  $effect(() => {
    // Reading resetSignal is the whole point of this effect — it re-runs and
    // clears the panel each time the parent bumps the reset signal.
    // eslint-disable-next-line @typescript-eslint/no-unused-expressions
    resetSignal;
    testResult = null;
    testError = null;
  });

  async function handleTest() {
    if (!testInput.trim()) return;
    testError = null;
    testing = true;
    try {
      testResult = await testVocabularyCorrection(testInput);
    } catch (err) {
      console.error('Test failed:', err);
      testError = formatError(err) || 'Test failed.';
    } finally {
      testing = false;
    }
  }
</script>

<div class="vocab-test">
  <h3>Test Corrections</h3>
  <textarea
    bind:value={testInput}
    placeholder="Paste sample text to test corrections..."
    rows="3"
  ></textarea>
  <button class="btn-test" onclick={handleTest} disabled={!testInput.trim() || testing}>
    {testing ? 'Testing...' : 'Test'}
  </button>
  {#if testError}
    <div class="test-error">{testError}</div>
  {/if}
  {#if testResult}
    <div class="test-result">
      <strong>{testResult.total_replacements} replacement{testResult.total_replacements !== 1 ? 's' : ''}</strong>
      <pre>{testResult.corrected_text}</pre>
    </div>
  {/if}
</div>

<style>
  .vocab-test {
    flex: 0 0 auto;
    padding: 12px 20px 16px;
    border-top: 1px solid var(--border);
    background: var(--bg-secondary);
    max-height: 40vh;
    overflow-y: auto;
  }
  .vocab-test h3 { margin: 0 0 8px; font-size: 0.9rem; font-weight: 600; }
  .vocab-test textarea {
    width: 100%;
    padding: 8px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-input);
    color: var(--text-primary);
    resize: vertical;
    font-family: inherit;
    font-size: 0.88rem;
    box-sizing: border-box;
  }
  .btn-test {
    margin-top: 8px;
    padding: 6px 14px;
    border-radius: var(--radius-sm);
    border: none;
    background: var(--accent-solid);
    color: var(--text-inverse);
    cursor: pointer;
    font-size: 0.88rem;
  }
  .btn-test:disabled { opacity: 0.5; cursor: not-allowed; }
  .btn-test:not(:disabled):hover { background: var(--accent-solid-hover); }
  .test-error {
    margin-top: 10px;
    padding: 8px 10px;
    border-radius: var(--radius-sm);
    background: var(--danger-bg);
    color: var(--danger-text);
    font-size: 0.85rem;
    border: 1px solid color-mix(in srgb, var(--danger) 35%, transparent);
    word-wrap: break-word;
  }
  .test-result { margin-top: 10px; }
  .test-result strong { font-size: 0.85rem; color: var(--accent-solid); }
  .test-result pre {
    background: var(--bg-code);
    padding: 10px;
    border-radius: var(--radius-sm);
    white-space: pre-wrap;
    word-wrap: break-word;
    font-size: 0.85rem;
    margin-top: 6px;
    border: 1px solid var(--border);
  }
</style>

<script lang="ts">
  type SetupMode = 'local' | 'server' | 'host';

  interface Props {
    selectedMode: SetupMode | null;
    onSelect: (mode: SetupMode) => void;
    onBack: () => void;
    onSkipAll: () => void;
  }
  const { selectedMode, onSelect, onBack, onSkipAll }: Props = $props();
</script>

<h2>How will this computer use FerriScribe?</h2>
<p class="hint">You can change this later in Settings.</p>

<div class="mode-cards">
  <button
    type="button"
    class="mode-card"
    class:selected={selectedMode === 'local'}
    aria-pressed={selectedMode === 'local'}
    onclick={() => onSelect('local')}
  >
    <span class="mode-icon" aria-hidden="true">🖥️</span>
    <div class="mode-info">
      <strong>This computer only</strong>
      <span>
        Run local AI (Ollama, LM Studio, or oMLX) and on-device transcription directly on this
        computer.
      </span>
    </div>
  </button>

  <button
    type="button"
    class="mode-card"
    class:selected={selectedMode === 'server'}
    aria-pressed={selectedMode === 'server'}
    onclick={() => onSelect('server')}
  >
    <span class="mode-icon" aria-hidden="true">🔌</span>
    <div class="mode-info">
      <strong>Connect to clinic's Office Server</strong>
      <span>
        Pair this workstation with another computer running FerriScribe to share transcription,
        AI models, and clinic sync over your local network or Tailscale.
      </span>
    </div>
  </button>

  <button
    type="button"
    class="mode-card"
    class:selected={selectedMode === 'host'}
    aria-pressed={selectedMode === 'host'}
    onclick={() => onSelect('host')}
  >
    <span class="mode-icon" aria-hidden="true">🏥</span>
    <div class="mode-info">
      <strong>Set up this computer as the clinic's Office Server</strong>
      <span>
        Host AI and transcription on this computer and securely share them with other clinic
        workstations.
      </span>
    </div>
  </button>
</div>

<div class="actions">
  <button type="button" class="btn-secondary" onclick={onBack}>← Back</button>
  <button type="button" class="btn-skip" onclick={onSkipAll}>Skip remaining setup</button>
</div>

<style>
  h2 {
    font-size: 18px;
    font-weight: 600;
    margin: 0 0 4px;
    color: var(--text-primary);
  }
  .hint {
    font-size: 13px;
    color: var(--text-secondary);
    margin: 0 0 16px;
  }
  .mode-cards {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .mode-card {
    display: flex;
    align-items: flex-start;
    gap: 14px;
    text-align: left;
    padding: 14px 16px;
    background-color: var(--bg-secondary);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    cursor: pointer;
    transition: border-color 0.15s ease, background-color 0.15s ease, box-shadow 0.15s ease;
  }
  .mode-card:hover {
    border-color: var(--accent);
  }
  .mode-card:hover:not(.selected) {
    background-color: var(--bg-hover);
  }
  .mode-card.selected {
    border-color: var(--accent);
    background-color: var(--accent-light);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .mode-icon {
    font-size: 24px;
    line-height: 1;
    flex-shrink: 0;
  }
  .mode-info {
    display: flex;
    flex-direction: column;
    gap: 3px;
  }
  .mode-info strong {
    font-size: 14px;
    color: var(--text-primary);
  }
  .mode-info span {
    font-size: 12px;
    color: var(--text-secondary);
    line-height: 1.45;
  }
  .actions {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
    margin-top: 18px;
    flex-wrap: wrap;
  }
  .btn-secondary {
    padding: 8px 16px;
    font-size: 13px;
    font-weight: 500;
    color: var(--text-primary);
    background-color: transparent;
    border: 1px solid var(--border-input);
    border-radius: var(--radius-sm);
    cursor: pointer;
  }
  .btn-secondary:hover {
    border-color: var(--accent);
    background-color: var(--bg-hover);
  }
  .btn-skip {
    padding: 6px 12px;
    font-size: 12px;
    color: var(--text-secondary);
    background: none;
    border: none;
    cursor: pointer;
    text-decoration: underline;
  }
  .btn-skip:hover {
    color: var(--text-primary);
  }
</style>

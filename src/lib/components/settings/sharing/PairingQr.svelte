<script lang="ts">
  import QRCode from 'qrcode';

  type Props = {
    payload: string;
  };
  const { payload }: Props = $props();

  let canvas: HTMLCanvasElement | undefined = $state();
  const code = $derived(payload.match(/[?&]code=(\d{6})/)?.[1] ?? '');

  $effect(() => {
    if (canvas && payload) {
      QRCode.toCanvas(canvas, payload, {
        width: 240,
        margin: 4,
        color: { dark: '#000000', light: '#ffffff' },
      });
    }
  });
</script>
<div class="qr-block">
  <div class="qr-frame">
    <canvas bind:this={canvas}></canvas>
  </div>
  {#if code}
    <div class="code-display" aria-label="Pairing code">
      <span class="code-label">Pairing code</span>
      <span class="code-digits">{code}</span>
    </div>
  {/if}
  {#if payload}
    <details class="link-details">
      <summary>Pairing link</summary>
      <code class="payload">{payload}</code>
    </details>
  {/if}
</div>
<style>
  .qr-block { display: flex; flex-direction: column; align-items: flex-start; gap: 0.75rem; }
  .qr-frame {
    background: #ffffff;
    padding: 8px;
    border-radius: var(--radius-md);
    border: 1px solid var(--border);
    display: inline-flex;
  }
  .qr-frame canvas {
    display: block;
  }
  .code-display {
    display: flex;
    flex-direction: column;
    gap: 0.25rem;
  }
  .code-label {
    font-size: 0.8rem;
    color: var(--text-secondary);
    text-transform: uppercase;
    letter-spacing: 0.05em;
  }
  .code-digits {
    font-family: var(--font-mono);
    font-size: 2rem;
    font-weight: 700;
    letter-spacing: 0.2em;
  }
  .link-details summary {
    font-size: 0.85rem;
    color: var(--text-secondary);
    cursor: pointer;
  }
  .payload { display: block; font-size: 0.75rem; word-break: break-all; margin-top: 0.25rem; }
</style>

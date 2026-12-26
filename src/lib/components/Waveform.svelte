<script lang="ts">
  import { onMount, onDestroy } from 'svelte';
  import { audio } from '../stores/audio.svelte';
  import { theme } from '../stores/theme.svelte';

  let canvas: HTMLCanvasElement | undefined = $state();
  let canvasWidth = $state(600);
  let canvasHeight = $state(80);
  let resizeObserver: ResizeObserver | null = null;

  // Cached resolved theme CSS variables — recomputed only when `theme.current`
  // or the canvas element changes, never on every ~30 Hz waveform frame.
  let cachedColors = {
    bgTertiary: '#2c2e33',
    border: '#373a40',
    danger: '#ff6b6b',
    warning: '#fcc419',
    accent: '#5c7cfa',
  };

  function refreshThemeColors() {
    if (!canvas) return;
    const style = getComputedStyle(canvas);
    cachedColors = {
      bgTertiary: style.getPropertyValue('--bg-tertiary').trim() || '#2c2e33',
      border: style.getPropertyValue('--border').trim() || '#373a40',
      danger: style.getPropertyValue('--danger').trim() || '#ff6b6b',
      warning: style.getPropertyValue('--warning').trim() || '#fcc419',
      accent: style.getPropertyValue('--accent').trim() || '#5c7cfa',
    };
  }

  function draw() {
    if (!canvas) return;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    const w = canvas.width;
    const h = canvas.height;
    const data = audio.waveformData;

    const dpr = window.devicePixelRatio || 1;
    ctx.fillStyle = cachedColors.bgTertiary;
    ctx.fillRect(0, 0, w, h);

    ctx.strokeStyle = cachedColors.border;
    ctx.lineWidth = dpr;
    ctx.beginPath();
    ctx.moveTo(0, h / 2);
    ctx.lineTo(w, h / 2);
    ctx.stroke();

    if (data.length === 0) return;

    ctx.fillStyle =
      audio.state.state === 'recording'
        ? cachedColors.danger
        : audio.state.state === 'paused'
          ? cachedColors.warning
          : cachedColors.accent;

    const barCount = Math.min(data.length, 64);
    const startIdx = Math.max(0, data.length - barCount);
    const barW = w / barCount;
    const gap = Math.max(1, barW * 0.2);

    for (let i = 0; i < barCount; i++) {
      const sample = Math.abs(data[startIdx + i] ?? 0);
      const barH = Math.max(2, sample * (h * 0.9));
      const x = i * barW + gap / 2;
      const y = (h - barH) / 2;
      ctx.fillRect(x, y, barW - gap, barH);
    }
  }

  function updateCanvasSize() {
    if (!canvas) return;
    const rect = canvas.getBoundingClientRect();
    const dpr = window.devicePixelRatio || 1;
    canvasWidth = Math.round(rect.width * dpr);
    canvasHeight = Math.round(rect.height * dpr);
    draw();
  }

  // Re-read computed CSS variables ONLY on canvas mount or theme change.
  $effect(() => {
    void theme.current;
    if (!canvas) return;
    refreshThemeColors();
    draw();
  });

  // Repaint on audio state transitions or ~30 Hz waveform updates using
  // the cached theme colors (zero getComputedStyle calls per frame).
  $effect(() => {
    void audio.state.state;
    void audio.waveformData;
    draw();
  });

  onMount(() => {
    if (canvas) {
      resizeObserver = new ResizeObserver(() => updateCanvasSize());
      resizeObserver.observe(canvas);
      updateCanvasSize();
    }
  });

  onDestroy(() => {
    resizeObserver?.disconnect();
  });
</script>

<canvas
  bind:this={canvas}
  width={canvasWidth}
  height={canvasHeight}
  class="waveform-canvas"
></canvas>

<style>
  .waveform-canvas {
    width: 100%;
    height: 80px;
    border-radius: var(--radius-md);
    display: block;
  }
</style>

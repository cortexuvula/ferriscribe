<script lang="ts">
  import type { IcdCodeKind } from '../icd';

  /**
   * A single ICD code chip. Recolors to amber with a version-specific tooltip
   * when the code is not in its authoritative bundled catalog (ICD-9 BC MSP,
   * ICD-10-CM, or WHO ICD-11 MMS). `valid === null` renders as the neutral
   * accent style with an explanatory tooltip (pending validation or IPC
   * failure).
   */
  type Props = {
    code: string;
    valid: boolean | null;
    /** Authoritative code system for version-specific warning tooltips. */
    kind?: IcdCodeKind;
    /** Tooltip shown when valid === null (e.g. validation pending or unavailable). */
    neutralTooltip?: string;
  };
  let { code, valid, kind = 'icd9', neutralTooltip = 'Validation unavailable' }: Props = $props();

  function invalidTooltipFor(codeKind: IcdCodeKind): string {
    switch (codeKind) {
      case 'icd10':
        return 'Not in ICD-10-CM list — verify before billing';
      case 'icd11':
        return 'Not in WHO ICD-11 list — verify before billing';
      default:
        return 'Not in BC MSP ICD-9 list — verify before billing';
    }
  }

  const tooltip = $derived(
    valid === false
      ? invalidTooltipFor(kind)
      : valid === null
        ? neutralTooltip
        : '',
  );
</script>

<span class="icd-code" class:invalid={valid === false} title={tooltip}>
  {code}
</span>

<style>
  .icd-code {
    font-family: var(--font-mono, ui-monospace, monospace);
    color: var(--accent-solid);
    background: color-mix(in srgb, var(--accent) 10%, transparent);
    border: 1px solid color-mix(in srgb, var(--accent) 30%, transparent);
    border-radius: var(--radius-sm, 4px);
    padding: 1px 6px;
    font-size: 0.85em;
    white-space: nowrap;
  }
  .icd-code.invalid {
    color: var(--warning-text);
    background: var(--warning-bg);
    border: 1px solid color-mix(in srgb, var(--warning) 35%, transparent);
  }
</style>

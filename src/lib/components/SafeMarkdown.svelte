<script module lang="ts">
  /**
   * Zero-dependency, pure-Svelte safe Markdown parser & renderer.
   *
   * Security guarantees (AGENTS.md / HIPAA / strict CSP):
   * - ZERO `{@html}` usage anywhere — every leaf is a Svelte text node.
   * - Raw HTML tags (`<script>`, `<img onerror=...>`, etc.) render as literal text.
   * - Markdown images (`![alt](url)`) never emit `<img>` tags (no remote fetch,
   *   no CSP violation, no PHI exfiltration via query strings).
   * - Links (`[label](url)`) never emit clickable `<a>` elements and strip unsafe
   *   schemes (`javascript:`, `data:`, `vbscript:`).
   */

  export type InlineToken =
    | { type: 'text'; text: string }
    | { type: 'code'; text: string }
    | { type: 'boldItalic'; text: string }
    | { type: 'bold'; text: string }
    | { type: 'italic'; text: string }
    | { type: 'br' };

  export type BlockNode =
    | { type: 'heading'; level: number; tokens: InlineToken[] }
    | { type: 'code'; lang: string; code: string }
    | { type: 'hr' }
    | { type: 'blockquote'; lines: InlineToken[][] }
    | { type: 'ul'; items: InlineToken[][] }
    | { type: 'ol'; start: number; items: InlineToken[][] }
    | { type: 'table'; headers: InlineToken[][]; rows: InlineToken[][][] }
    | { type: 'paragraph'; lines: InlineToken[][] };

  const UNSAFE_SCHEME = /^\s*(?:javascript|data|vbscript)\s*:/i;

  function pushText(out: InlineToken[], text: string) {
    if (!text) return;
    const prev = out[out.length - 1];
    if (prev && prev.type === 'text') {
      prev.text += text;
    } else {
      out.push({ type: 'text', text });
    }
  }

  /** Parse inline markdown constructs without backtracking regexes. */
  export function parseInline(src: string): InlineToken[] {
    const out: InlineToken[] = [];
    let i = 0;
    const n = src.length;

    while (i < n) {
      const ch = src[i];

      // 1. Inline code: `...`
      if (ch === '`') {
        const end = src.indexOf('`', i + 1);
        if (end !== -1 && end > i + 1) {
          out.push({ type: 'code', text: src.slice(i + 1, end) });
          i = end + 1;
          continue;
        }
      }

      // 2. Neutralized image: ![alt](url) — never emit <img> or remote URL
      if (ch === '!' && src[i + 1] === '[') {
        const closeBracket = src.indexOf(']', i + 2);
        if (closeBracket !== -1 && src[closeBracket + 1] === '(') {
          const closeParen = src.indexOf(')', closeBracket + 2);
          if (closeParen !== -1) {
            const alt = src.slice(i + 2, closeBracket).trim();
            pushText(out, alt ? `[Image: ${alt}]` : '[Image]');
            i = closeParen + 1;
            continue;
          }
        }
      }

      // 3. Neutralized link: [label](url) — never emit <a> or unsafe scheme
      if (ch === '[') {
        const closeBracket = src.indexOf(']', i + 1);
        if (closeBracket !== -1 && src[closeBracket + 1] === '(') {
          const closeParen = src.indexOf(')', closeBracket + 2);
          if (closeParen !== -1) {
            const label = src.slice(i + 1, closeBracket);
            const url = src.slice(closeBracket + 2, closeParen).trim();
            if (!url || UNSAFE_SCHEME.test(url)) {
              pushText(out, label);
            } else {
              pushText(out, label ? `${label} (${url})` : url);
            }
            i = closeParen + 1;
            continue;
          }
        }
      }

      // 4. Bold + italic: ***...***
      if (ch === '*' && src[i + 1] === '*' && src[i + 2] === '*') {
        const end = src.indexOf('***', i + 3);
        if (end !== -1 && end > i + 3) {
          out.push({ type: 'boldItalic', text: src.slice(i + 3, end) });
          i = end + 3;
          continue;
        }
      }

      // 5. Bold: **...** or __...__
      if ((ch === '*' && src[i + 1] === '*') || (ch === '_' && src[i + 1] === '_')) {
        const delim = ch + ch;
        const end = src.indexOf(delim, i + 2);
        if (end !== -1 && end > i + 2 && src[i + 2] !== ' ' && src[end - 1] !== ' ') {
          out.push({ type: 'bold', text: src.slice(i + 2, end) });
          i = end + 2;
          continue;
        }
      }

      // 6. Italic: *...* or _..._ (word-boundary guarded for _ so snake_case stays literal)
      if (ch === '*' || ch === '_') {
        const prevChar = i > 0 ? src[i - 1] : '';
        const underscoreBlocked = ch === '_' && /[a-zA-Z0-9]/.test(prevChar);
        if (!underscoreBlocked) {
          const end = src.indexOf(ch, i + 1);
          const nextAfterEnd = end !== -1 ? (src[end + 1] ?? '') : '';
          const closeBlocked = ch === '_' && /[a-zA-Z0-9]/.test(nextAfterEnd);
          if (
            end !== -1 &&
            end > i + 1 &&
            !closeBlocked &&
            src[i + 1] !== ' ' &&
            src[end - 1] !== ' ' &&
            src[i + 1] !== ch
          ) {
            out.push({ type: 'italic', text: src.slice(i + 1, end) });
            i = end + 1;
            continue;
          }
        }
      }

      pushText(out, ch);
      i++;
    }

    return out;
  }

  function isHrLine(line: string): boolean {
    const trimmed = line.trim();
    return /^(?:-\s*){3,}$|^(?:\*\s*){3,}$|^(?:_\s*){3,}$/.test(trimmed);
  }

  function isTableSeparator(line: string): boolean {
    const trimmed = line.trim();
    if (!trimmed.includes('-')) return false;
    const cells = splitTableRow(trimmed);
    return cells.length > 0 && cells.every((c) => /^:?-{3,}:?$/.test(c.trim()));
  }

  function splitTableRow(line: string): string[] {
    let s = line.trim();
    if (s.startsWith('|')) s = s.slice(1);
    if (s.endsWith('|')) s = s.slice(0, -1);
    return s.split('|').map((c) => c.trim());
  }

  function isBlockStart(lines: string[], idx: number): boolean {
    const line = lines[idx];
    const trimmed = line.trim();
    if (!trimmed) return true;
    if (/^```/.test(trimmed)) return true;
    if (/^#{1,6}\s+/.test(trimmed)) return true;
    if (isHrLine(trimmed)) return true;
    if (/^>\s?/.test(trimmed)) return true;
    if (/^[-*+]\s+/.test(trimmed)) return true;
    if (/^\d+\.\s+/.test(trimmed)) return true;
    if (trimmed.includes('|') && idx + 1 < lines.length && isTableSeparator(lines[idx + 1])) {
      return true;
    }
    return false;
  }

  /** Parse markdown document into a safe block AST. */
  export function parseMarkdown(source: string): BlockNode[] {
    if (!source) return [];
    const lines = source.replace(/\r\n?/g, '\n').split('\n');
    const blocks: BlockNode[] = [];
    let i = 0;

    while (i < lines.length) {
      const line = lines[i];
      const trimmed = line.trim();

      // Skip blank lines
      if (!trimmed) {
        i++;
        continue;
      }

      // 1. Fenced code block (tolerates unclosed fence during streaming)
      const fenceMatch = trimmed.match(/^```([a-zA-Z0-9_-]*)\s*$/);
      if (fenceMatch) {
        const lang = fenceMatch[1] ?? '';
        const codeLines: string[] = [];
        i++;
        while (i < lines.length && !lines[i].trim().startsWith('```')) {
          codeLines.push(lines[i]);
          i++;
        }
        if (i < lines.length) i++; // consume closing ```
        blocks.push({ type: 'code', lang, code: codeLines.join('\n') });
        continue;
      }

      // 2. ATX Heading (# .. ######)
      const headingMatch = trimmed.match(/^(#{1,6})\s+(.+?)\s*#*$/);
      if (headingMatch) {
        blocks.push({
          type: 'heading',
          level: headingMatch[1].length,
          tokens: parseInline(headingMatch[2]),
        });
        i++;
        continue;
      }

      // 3. Horizontal rule
      if (isHrLine(trimmed)) {
        blocks.push({ type: 'hr' });
        i++;
        continue;
      }

      // 4. Table (header + separator + 0+ body rows)
      if (trimmed.includes('|') && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
        const headerCells = splitTableRow(trimmed);
        i += 2;
        const rows: InlineToken[][][] = [];
        while (i < lines.length) {
          const rowTrimmed = lines[i].trim();
          if (!rowTrimmed || !rowTrimmed.includes('|')) break;
          const cells = splitTableRow(rowTrimmed);
          rows.push(cells.map((c) => parseInline(c)));
          i++;
        }
        blocks.push({
          type: 'table',
          headers: headerCells.map((c) => parseInline(c)),
          rows,
        });
        continue;
      }

      // 5. Blockquote
      if (/^>\s?/.test(trimmed)) {
        const qLines: InlineToken[][] = [];
        while (i < lines.length && /^>\s?/.test(lines[i].trim())) {
          qLines.push(parseInline(lines[i].trim().replace(/^>\s?/, '')));
          i++;
        }
        blocks.push({ type: 'blockquote', lines: qLines });
        continue;
      }

      // 6. Unordered list
      if (/^[-*+]\s+/.test(trimmed)) {
        const items: InlineToken[][] = [];
        while (i < lines.length && /^[-*+]\s+/.test(lines[i].trim())) {
          items.push(parseInline(lines[i].trim().replace(/^[-*+]\s+/, '')));
          i++;
        }
        blocks.push({ type: 'ul', items });
        continue;
      }

      // 7. Ordered list
      const olStartMatch = trimmed.match(/^(\d+)\.\s+(.+)$/);
      if (olStartMatch) {
        const start = Number.parseInt(olStartMatch[1], 10) || 1;
        const items: InlineToken[][] = [];
        while (i < lines.length) {
          const m = lines[i].trim().match(/^\d+\.\s+(.+)$/);
          if (!m) break;
          items.push(parseInline(m[1]));
          i++;
        }
        blocks.push({ type: 'ol', start, items });
        continue;
      }

      // 8. Paragraph (collect consecutive non-block lines)
      const pLines: InlineToken[][] = [];
      while (i < lines.length) {
        if (pLines.length > 0 && isBlockStart(lines, i)) break;
        pLines.push(parseInline(lines[i]));
        i++;
      }
      blocks.push({ type: 'paragraph', lines: pLines });
    }

    return blocks;
  }
</script>

<script lang="ts">
  const { content }: { content: string } = $props();
  const blocks = $derived(parseMarkdown(content));
</script>

{#snippet renderInline(tokens: InlineToken[])}
  {#each tokens as tok, idx (idx)}
    {#if tok.type === 'code'}
      <code class="md-inline-code">{tok.text}</code>
    {:else if tok.type === 'boldItalic'}
      <strong><em>{tok.text}</em></strong>
    {:else if tok.type === 'bold'}
      <strong>{tok.text}</strong>
    {:else if tok.type === 'italic'}
      <em>{tok.text}</em>
    {:else if tok.type === 'br'}
      <br />
    {:else}
      {tok.text}
    {/if}
  {/each}
{/snippet}

<div class="safe-markdown">
  {#each blocks as block, bIdx (bIdx)}
    {#if block.type === 'heading'}
      {#if block.level === 1}
        <h3 class="md-h md-h1">{@render renderInline(block.tokens)}</h3>
      {:else if block.level === 2}
        <h4 class="md-h md-h2">{@render renderInline(block.tokens)}</h4>
      {:else if block.level === 3}
        <h5 class="md-h md-h3">{@render renderInline(block.tokens)}</h5>
      {:else}
        <h6 class="md-h md-h4">{@render renderInline(block.tokens)}</h6>
      {/if}
    {:else if block.type === 'code'}
      <pre class="md-code-block"><code>{block.code}</code></pre>
    {:else if block.type === 'hr'}
      <hr class="md-hr" />
    {:else if block.type === 'blockquote'}
      <blockquote class="md-quote">
        {#each block.lines as lineTokens, lIdx (lIdx)}
          {#if lIdx > 0}<br />{/if}
          {@render renderInline(lineTokens)}
        {/each}
      </blockquote>
    {:else if block.type === 'ul'}
      <ul class="md-list">
        {#each block.items as itemTokens, iIdx (iIdx)}
          <li>{@render renderInline(itemTokens)}</li>
        {/each}
      </ul>
    {:else if block.type === 'ol'}
      <ol class="md-list" start={block.start}>
        {#each block.items as itemTokens, iIdx (iIdx)}
          <li>{@render renderInline(itemTokens)}</li>
        {/each}
      </ol>
    {:else if block.type === 'table'}
      <div class="md-table-wrap">
        <table class="md-table">
          <thead>
            <tr>
              {#each block.headers as headTokens, hIdx (hIdx)}
                <th>{@render renderInline(headTokens)}</th>
              {/each}
            </tr>
          </thead>
          {#if block.rows.length > 0}
            <tbody>
              {#each block.rows as row, rIdx (rIdx)}
                <tr>
                  {#each row as cellTokens, cIdx (cIdx)}
                    <td>{@render renderInline(cellTokens)}</td>
                  {/each}
                </tr>
              {/each}
            </tbody>
          {/if}
        </table>
      </div>
    {:else if block.type === 'paragraph'}
      <p class="md-p">
        {#each block.lines as lineTokens, lIdx (lIdx)}
          {#if lIdx > 0}<br />{/if}
          {@render renderInline(lineTokens)}
        {/each}
      </p>
    {/if}
  {/each}
</div>

<style>
  .safe-markdown {
    display: flex;
    flex-direction: column;
    gap: 6px;
    word-break: break-word;
  }

  .md-p {
    margin: 0;
    white-space: pre-wrap;
  }

  .md-h {
    margin: 4px 0 0;
    font-weight: 600;
    line-height: 1.35;
    color: var(--text-primary);
  }

  .md-h1 {
    font-size: 15px;
  }
  .md-h2 {
    font-size: 14px;
  }
  .md-h3,
  .md-h4 {
    font-size: 13px;
  }

  .md-list {
    margin: 0;
    padding-left: 20px;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .md-quote {
    margin: 0;
    padding: 4px 10px;
    border-left: 3px solid var(--border);
    color: var(--text-secondary);
  }

  .md-hr {
    border: none;
    border-top: 1px solid var(--border);
    margin: 4px 0;
  }

  .md-inline-code {
    font-family: var(--font-mono);
    font-size: 12px;
    background-color: var(--bg-code);
    padding: 1px 4px;
    border-radius: var(--radius-sm);
  }

  .md-code-block {
    margin: 0;
    padding: 8px 10px;
    background-color: var(--bg-code);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    overflow-x: auto;
    font-family: var(--font-mono);
    font-size: 12px;
    line-height: 1.5;
    white-space: pre;
  }

  .md-table-wrap {
    overflow-x: auto;
  }

  .md-table {
    width: 100%;
    border-collapse: collapse;
    font-size: 12px;
  }

  .md-table th,
  .md-table td {
    border: 1px solid var(--border);
    padding: 4px 8px;
    text-align: left;
  }

  .md-table th {
    background-color: var(--bg-secondary);
    font-weight: 600;
  }
</style>

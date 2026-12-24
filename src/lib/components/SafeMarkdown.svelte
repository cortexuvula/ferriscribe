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
    | { type: 'boldItalic'; children: InlineToken[] }
    | { type: 'bold'; children: InlineToken[] }
    | { type: 'italic'; children: InlineToken[] };

  export type BlockNode =
    | { type: 'heading'; level: number; tokens: InlineToken[] }
    | { type: 'code'; lang: string; code: string }
    | { type: 'hr' }
    | { type: 'blockquote'; lines: InlineToken[][] }
    | { type: 'ul'; items: InlineToken[][] }
    | { type: 'ol'; start: number; items: InlineToken[][] }
    | { type: 'table'; headers: InlineToken[][]; rows: InlineToken[][][] }
    | { type: 'paragraph'; lines: InlineToken[][] };

  const SAFE_URL_SCHEME = /^(?:https?|mailto):/i;
  const FENCE_OPEN_RE = /^```([^\s`]*)[^`]*$/;
  const FENCE_CLOSE_RE = /^`{3,}\s*$/;
  const MAX_INLINE_DEPTH = 4;

  function sanitizeUrlForDisplay(rawUrl: string): string | null {
    // Strip ASCII control characters (tabs, newlines, NULs) that bypass naive
    // scheme filters (e.g. `java\tscript:alert(1)`), then enforce an explicit
    // allowlist of non-executable clinical reference schemes.
    // eslint-disable-next-line no-control-regex -- intentionally stripping ASCII control chars
    const cleaned = rawUrl.replace(/[\u0000-\u001f\u007f]+/g, '').trim();
    if (!cleaned) return null;
    return SAFE_URL_SCHEME.test(cleaned) ? cleaned : null;
  }

  function pushText(out: InlineToken[], text: string) {
    if (!text) return;
    const prev = out[out.length - 1];
    if (prev && prev.type === 'text') {
      prev.text += text;
    } else {
      out.push({ type: 'text', text });
    }
  }

  function parseNestedInline(inner: string, depth: number): InlineToken[] {
    return depth < MAX_INLINE_DEPTH ? parseInline(inner, depth + 1) : [{ type: 'text', text: inner }];
  }

  function findClosingDouble(src: string, start: number, ch: string): number {
    const delim = ch + ch;
    let j = src.indexOf(delim, start);
    while (j !== -1) {
      // For `**Note: *follow up***`, take the trailing `**` of `***` so the
      // inner `*follow up*` keeps its closing delimiter.
      if (src[j + 2] === ch && src[j + 3] !== ch) {
        j += 1;
      }
      if (j > start && src[j - 1] !== ' ') {
        return j;
      }
      j = src.indexOf(delim, j + 2);
    }
    return -1;
  }

  function findClosingSingle(src: string, start: number, ch: string): number {
    const n = src.length;
    let j = start;
    while (j < n) {
      const idx = src.indexOf(ch, j);
      if (idx === -1) return -1;
      if (src[idx + 1] === ch) {
        if (src[idx + 2] === ch && src[idx + 3] !== ch && idx > start && src[idx - 1] !== ' ') {
          // `*see **labs***`: closing `**` + closing `*` at idx + 2.
          const end = idx + 2;
          const nextAfterEnd = src[end + 1] ?? '';
          const closeBlocked = ch === '_' && /[a-zA-Z0-9]/.test(nextAfterEnd);
          if (!closeBlocked) return end;
        }
        // Skip over inner `**` / `__` run.
        j = idx + 2;
        continue;
      }
      const nextAfterEnd = src[idx + 1] ?? '';
      const closeBlocked = ch === '_' && /[a-zA-Z0-9]/.test(nextAfterEnd);
      if (idx > start && !closeBlocked && src[idx - 1] !== ' ') {
        return idx;
      }
      j = idx + 1;
    }
    return -1;
  }

  /** Parse inline markdown constructs in O(N) without backtracking regexes. */
  export function parseInline(src: string, depth = 0): InlineToken[] {
    const out: InlineToken[] = [];
    let i = 0;
    const n = src.length;

    // Cache failed forward scans to EOF so repeated unclosed delimiters
    // (e.g. `"[".repeat(50_000)`) never degrade to O(N²).
    let noMoreBacktick = false;
    let noMoreCloseBracket = false;
    let noMoreCloseParen = false;
    let noMoreTripleStar = false;
    let noMoreDoubleStar = false;
    let noMoreDoubleUnderscore = false;
    let noMoreStar = false;
    let noMoreUnderscore = false;

    while (i < n) {
      const ch = src[i];

      // 1. Inline code: `...`
      if (ch === '`' && !noMoreBacktick) {
        const end = src.indexOf('`', i + 1);
        if (end === -1) {
          noMoreBacktick = true;
        } else if (end > i + 1) {
          out.push({ type: 'code', text: src.slice(i + 1, end) });
          i = end + 1;
          continue;
        }
      }

      // 2. Neutralized image: ![alt](url) — never emit <img> or remote URL
      if (ch === '!' && src[i + 1] === '[' && !noMoreCloseBracket && !noMoreCloseParen) {
        const closeBracket = src.indexOf(']', i + 2);
        if (closeBracket === -1) {
          noMoreCloseBracket = true;
        } else if (src[closeBracket + 1] === '(') {
          const closeParen = src.indexOf(')', closeBracket + 2);
          if (closeParen === -1) {
            noMoreCloseParen = true;
          } else {
            const alt = src.slice(i + 2, closeBracket).trim();
            pushText(out, alt ? `[Image: ${alt}]` : '[Image]');
            i = closeParen + 1;
            continue;
          }
        }
      }

      // 3. Neutralized link: [label](url) — never emit <a> or unsafe scheme
      if (ch === '[' && !noMoreCloseBracket && !noMoreCloseParen) {
        const closeBracket = src.indexOf(']', i + 1);
        if (closeBracket === -1) {
          noMoreCloseBracket = true;
        } else if (src[closeBracket + 1] === '(') {
          const closeParen = src.indexOf(')', closeBracket + 2);
          if (closeParen === -1) {
            noMoreCloseParen = true;
          } else {
            const label = src.slice(i + 1, closeBracket);
            const safeUrl = sanitizeUrlForDisplay(src.slice(closeBracket + 2, closeParen));
            if (!safeUrl) {
              pushText(out, label);
            } else {
              pushText(out, label ? `${label} (${safeUrl})` : safeUrl);
            }
            i = closeParen + 1;
            continue;
          }
        }
      }

      // 4. Bold + italic: ***...***
      if (ch === '*' && src[i + 1] === '*' && src[i + 2] === '*' && !noMoreTripleStar) {
        const end = src.indexOf('***', i + 3);
        if (end === -1) {
          noMoreTripleStar = true;
        } else if (end > i + 3 && src[i + 3] !== ' ' && src[end - 1] !== ' ') {
          out.push({ type: 'boldItalic', children: parseNestedInline(src.slice(i + 3, end), depth) });
          i = end + 3;
          continue;
        }
      }

      // 5. Bold: **...** or __...__
      if ((ch === '*' && src[i + 1] === '*') || (ch === '_' && src[i + 1] === '_')) {
        const blocked = ch === '*' ? noMoreDoubleStar : noMoreDoubleUnderscore;
        if (!blocked && src[i + 2] !== ' ') {
          const end = findClosingDouble(src, i + 2, ch);
          if (end === -1) {
            if (ch === '*') noMoreDoubleStar = true;
            else noMoreDoubleUnderscore = true;
          } else {
            out.push({ type: 'bold', children: parseNestedInline(src.slice(i + 2, end), depth) });
            i = end + 2;
            continue;
          }
        }
      }

      // 6. Italic: *...* or _..._ (word-boundary guarded for _ so snake_case stays literal)
      if (ch === '*' || ch === '_') {
        const blocked = ch === '*' ? noMoreStar : noMoreUnderscore;
        const prevChar = i > 0 ? src[i - 1] : '';
        const underscoreBlocked = ch === '_' && /[a-zA-Z0-9]/.test(prevChar);
        if (!blocked && !underscoreBlocked && src[i + 1] !== ' ' && src[i + 1] !== ch) {
          const end = findClosingSingle(src, i + 1, ch);
          if (end === -1) {
            if (ch === '*') noMoreStar = true;
            else noMoreUnderscore = true;
          } else {
            out.push({ type: 'italic', children: parseNestedInline(src.slice(i + 1, end), depth) });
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
    if (!trimmed.includes('|') || !trimmed.includes('-')) return false;
    const cells = splitTableRow(trimmed);
    return cells.length > 0 && cells.every((c) => /^:?-{1,}:?$/.test(c.trim()));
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
    if (FENCE_OPEN_RE.test(trimmed)) return true;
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

  /** Strip optional closing ATX `#` sequence linearly (O(N), zero backtracking). */
  function stripClosingHeadingHashes(raw: string): string {
    const trimmedEnd = raw.trimEnd();
    let endIdx = trimmedEnd.length;
    while (endIdx > 0 && trimmedEnd[endIdx - 1] === '#') {
      endIdx--;
    }
    if (endIdx < trimmedEnd.length && (endIdx === 0 || /\s/.test(trimmedEnd[endIdx - 1]))) {
      return trimmedEnd.slice(0, endIdx).trimEnd();
    }
    return trimmedEnd;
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
      const fenceMatch = trimmed.match(FENCE_OPEN_RE);
      if (fenceMatch) {
        const lang = fenceMatch[1] ?? '';
        const codeLines: string[] = [];
        i++;
        while (i < lines.length && !FENCE_CLOSE_RE.test(lines[i].trim())) {
          codeLines.push(lines[i]);
          i++;
        }
        if (i < lines.length) i++; // consume closing ```
        blocks.push({ type: 'code', lang, code: codeLines.join('\n') });
        continue;
      }

      // 2. ATX Heading (# .. ######) — linear match, no quadratic backtracking
      const headingMatch = trimmed.match(/^(#{1,6})\s+(.+)$/);
      if (headingMatch) {
        blocks.push({
          type: 'heading',
          level: headingMatch[1].length,
          tokens: parseInline(stripClosingHeadingHashes(headingMatch[2])),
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
      <strong><em>{@render renderInline(tok.children)}</em></strong>
    {:else if tok.type === 'bold'}
      <strong>{@render renderInline(tok.children)}</strong>
    {:else if tok.type === 'italic'}
      <em>{@render renderInline(tok.children)}</em>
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

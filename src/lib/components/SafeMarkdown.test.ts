// @vitest-environment jsdom
import { describe, it, expect, afterEach } from 'vitest';
import { render, cleanup } from '@testing-library/svelte';
import SafeMarkdown, { parseMarkdown, parseInline } from './SafeMarkdown.svelte';

afterEach(cleanup);

describe('SafeMarkdown', () => {
  it('renders headings, bold, italic, bold-italic, inline code, lists, blockquote, hr, and code blocks', () => {
    const md = [
      '# Clinical Summary',
      '## Assessment',
      'Take **metformin** *500 mg* and ***statin*** with `PO BID` and keep snake_case_id intact.',
      '',
      '> Follow up in 2 weeks.',
      '',
      '---',
      '',
      '- CBC normal',
      '- HbA1c 6.4%',
      '',
      '1. Continue lisinopril',
      '2. Repeat lipids',
      '',
      '```txt',
      'BP 120/80',
      '```',
    ].join('\n');

    const { container } = render(SafeMarkdown, { props: { content: md } });

    expect(container.querySelector('h3')?.textContent).toBe('Clinical Summary');
    expect(container.querySelector('h4')?.textContent).toBe('Assessment');
    expect(container.querySelector('strong')?.textContent).toBe('metformin');
    expect(container.querySelector('em')?.textContent).toBe('500 mg');
    expect(container.querySelector('code.md-inline-code')?.textContent).toBe('PO BID');
    // snake_case_id must not be split into <em>
    expect(container.textContent).toContain('snake_case_id');
    expect(container.querySelector('blockquote')?.textContent).toContain('Follow up in 2 weeks.');
    expect(container.querySelector('hr')).not.toBeNull();
    expect(container.querySelectorAll('ul li')).toHaveLength(2);
    expect(container.querySelectorAll('ol li')).toHaveLength(2);
    expect(container.querySelector('pre code')?.textContent).toBe('BP 120/80');
  });

  it('renders GFM markdown tables cleanly', () => {
    const md = [
      '| Lab | Value | Unit |',
      '| --- | :---: | ---: |',
      '| **LDL** | 2.1 | mmol/L |',
      '| HbA1c | 6.2 | % |',
    ].join('\n');

    const { container } = render(SafeMarkdown, { props: { content: md } });
    const headers = [...container.querySelectorAll('thead th')].map((el) => el.textContent);
    expect(headers).toEqual(['Lab', 'Value', 'Unit']);
    const rows = container.querySelectorAll('tbody tr');
    expect(rows).toHaveLength(2);
    expect(rows[0].querySelector('strong')?.textContent).toBe('LDL');
    expect(rows[1].textContent).toContain('6.2');
  });

  it('renders raw HTML and XSS payloads strictly as literal text (zero script/img/iframe elements)', () => {
    const xss = [
      '<script>window.__pwned = true</script>',
      '<img src="https://evil.example/leak?phi=1" onerror="alert(1)" />',
      '<iframe src="javascript:alert(1)"></iframe>',
      '<a href="javascript:alert(1)">Click</a>',
    ].join('\n');

    const { container } = render(SafeMarkdown, { props: { content: xss } });

    expect(container.querySelector('script')).toBeNull();
    expect(container.querySelector('img')).toBeNull();
    expect(container.querySelector('iframe')).toBeNull();
    expect(container.querySelector('a')).toBeNull();
    expect(container.textContent).toContain('<script>window.__pwned = true</script>');
    expect(container.textContent).toContain('<img src="https://evil.example/leak?phi=1"');
  });

  it('neutralizes markdown remote images and javascript:/data: links without emitting <img> or <a>', () => {
    const md = [
      '![Patient chart](https://evil.example/track?name=JaneDoe)',
      '[Click here](javascript:alert(1))',
      '[Data link](data:text/html,<script>alert(1)</script>)',
      '[Reference](https://example.org/guideline)',
    ].join('\n');

    const { container } = render(SafeMarkdown, { props: { content: md } });

    expect(container.querySelector('img')).toBeNull();
    expect(container.querySelector('a')).toBeNull();
    expect(container.textContent).toContain('[Image: Patient chart]');
    expect(container.textContent).not.toContain('https://evil.example/track');
    expect(container.textContent).toContain('Click here');
    expect(container.textContent).not.toContain('javascript:');
    expect(container.textContent).toContain('Data link');
    expect(container.textContent).not.toContain('data:text/html');
    expect(container.textContent).toContain('Reference (https://example.org/guideline)');
  });

  it('handles unclosed code fences and partial inline markers gracefully during streaming', () => {
    const partial = 'Start **unclosed bold\n```json\n{"partial": true';
    const { container } = render(SafeMarkdown, { props: { content: partial } });
    expect(container.textContent).toContain('Start **unclosed bold');
    expect(container.querySelector('pre code')?.textContent).toBe('{"partial": true');
  });

  it('strips control-character scheme evasions and non-allowlisted link schemes', () => {
    const md = [
      '[Tab JS](java\tscript:alert(1))',
      '[Nul JS](\u0000javascript:alert(1))',
      '[Local File](file:///etc/passwd)',
      '[Deep Link](ferriscribe://pair?token=secret)',
      '[Email](mailto:clinic@example.org)',
    ].join('\n');

    const { container } = render(SafeMarkdown, { props: { content: md } });

    expect(container.querySelector('a')).toBeNull();
    expect(container.textContent).toContain('Tab JS');
    expect(container.textContent).not.toContain('alert(1)');
    expect(container.textContent).toContain('Local File');
    expect(container.textContent).not.toContain('/etc/passwd');
    expect(container.textContent).toContain('Deep Link');
    expect(container.textContent).not.toContain('ferriscribe://');
    expect(container.textContent).toContain('Email (mailto:clinic@example.org)');
  });

  it('handles non-alphanumeric code fence info strings, short GFM table separators, and nested inline formatting', () => {
    const md = [
      '## C# & Assessment ##',
      '**Medications (`PO`)**: *see **labs*** and **Note: *follow up***',
      '',
      '```c++',
      'int x = 1;',
      '```',
      '',
      '| Drug | Dose |',
      '| - | -- |',
      '| Aspirin | 81 mg |',
      '',
      'Option A | Option B',
      '---',
    ].join('\n');

    const { container } = render(SafeMarkdown, { props: { content: md } });

    expect(container.querySelector('h4')?.textContent).toBe('C# & Assessment');
    expect(container.querySelector('strong code.md-inline-code')?.textContent).toBe('PO');
    expect(container.querySelector('em strong')?.textContent).toBe('labs');
    expect(container.querySelector('strong em')?.textContent).toBe('follow up');
    expect(container.querySelector('pre code')?.textContent).toBe('int x = 1;');
    expect(container.querySelectorAll('table')).toHaveLength(1);
    expect(container.querySelectorAll('tbody tr')).toHaveLength(1);
    expect(container.querySelector('hr')).not.toBeNull();
  });

  it('parses pathological heading and unclosed-bracket inputs in linear time (no ReDoS)', () => {
    const t0 = performance.now();
    const evilHeading = `# ${' '.repeat(20_000)}${'#'.repeat(20_000)}x`;
    const blocks = parseMarkdown(evilHeading);
    expect(blocks).toHaveLength(1);
    expect(blocks[0].type).toBe('heading');

    const evilBrackets = '['.repeat(20_000);
    const evilLinks = '[a]('.repeat(10_000);
    expect(parseInline(evilBrackets)).toHaveLength(1);
    expect(parseInline(evilLinks)).toHaveLength(1);
    expect(performance.now() - t0).toBeLessThan(500);
  });
});

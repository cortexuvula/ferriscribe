// Builds the bundled medical wordlist used by the in-app spellchecker.
//
// Source: CodeSante/medical-wordlist (en/wordlist.en.txt), license WTFPL.
// That upstream wordlist is derived from Wikidata SPARQL queries (Wikidata
// data itself is CC0). The bundled output file is therefore safe to ship
// from an MIT-licensed binary without copyleft obligations.
//
// What this script does:
//   1. Fetches the upstream multi-word wordlist.
//   2. Tokenizes each entry into individual words.
//   3. Keeps only ASCII-letter tokens of length >= 3 (drops the Arabic /
//      Chinese / Thai synonym entries and chromosomal-position fragments
//      like "11p15.4" that aren't useful for a per-word spellcheck pass).
//   4. Lowercases, dedupes, filters out words already accepted by dictionary-en
//      (so runtime memory and asset size don't duplicate the base English dict),
//      and sorts.
//   5. Writes the result next to the spellchecker source so Vite can bundle
//      it as a `?url` asset.
//
// Re-run after upstream updates; commit both this script and the output.
// Pass `--dedupe-local` to deduplicate the existing committed medical_terms.txt
// against the local `dictionary-en` package offline (no network fetch).

import { readFile, writeFile } from 'node:fs/promises';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';

const require = createRequire(import.meta.url);
const nspell = require('nspell');

const SOURCE_URL =
  'https://raw.githubusercontent.com/CodeSante/medical-wordlist/master/en/wordlist.en.txt';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = join(__dirname, '..');
const OUTPUT_PATH = join(
  ROOT,
  'src',
  'lib',
  'components',
  'rich_editor',
  'spellcheck',
  'medical_terms.txt',
);
const DICT_DIR = join(ROOT, 'node_modules', 'dictionary-en');

// Include digits in tokens so medical terms like COVID-19, H1N1, 5-HT,
// type-2 are preserved as complete tokens in the wordlist.
const TOKEN_RE = /[a-zA-Z0-9][a-zA-Z0-9'-]{1,}/g;

async function loadBaseSpellchecker() {
  const [aff, dic] = await Promise.all([
    readFile(join(DICT_DIR, 'index.aff'), 'utf8'),
    readFile(join(DICT_DIR, 'index.dic'), 'utf8'),
  ]);
  return nspell(aff, dic);
}

async function main() {
  const dedupeLocal = process.argv.includes('--dedupe-local');
  const tokens = new Set();

  if (dedupeLocal) {
    console.log(`Reading local ${OUTPUT_PATH}`);
    const existing = await readFile(OUTPUT_PATH, 'utf8');
    for (const line of existing.split('\n')) {
      const w = line.trim().toLowerCase();
      if (w) tokens.add(w);
    }
  } else {
    console.log(`Fetching ${SOURCE_URL}`);
    const res = await fetch(SOURCE_URL);
    if (!res.ok) throw new Error(`Download failed: HTTP ${res.status}`);
    const raw = await res.text();

    for (const line of raw.split('\n')) {
      let match;
      TOKEN_RE.lastIndex = 0;
      while ((match = TOKEN_RE.exec(line)) !== null) {
        tokens.add(match[0].toLowerCase());
      }
    }
  }

  const baseSpell = await loadBaseSpellchecker();
  let pruned = 0;
  for (const w of tokens) {
    if (baseSpell.correct(w)) {
      tokens.delete(w);
      pruned++;
    }
  }

  const sorted = [...tokens].sort();
  await writeFile(OUTPUT_PATH, sorted.join('\n') + '\n', 'utf8');

  const bytes = Buffer.byteLength(sorted.join('\n'), 'utf8');
  console.log(
    `Wrote ${sorted.length} terms (${(bytes / 1024).toFixed(1)} KB, pruned ${pruned} dictionary-en duplicates) to`,
  );
  console.log(`  ${OUTPUT_PATH}`);
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});

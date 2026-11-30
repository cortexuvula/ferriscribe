# pdf-extract fork pin: runtime user-PDF parser onto lopdf 0.47

The runtime parser that reads user-supplied PDFs (`crates/processing/src/ocr/mod.rs`
→ `pdf_extract::extract_text` on `Document::load → maybe_decrypt → doc.decrypt("")`)
now runs on a fork pin instead of published pdf-extract 0.12.1.

## Pin

```toml
[patch.crates-io]
pdf-extract = { git = "https://github.com/cortexuvula/pdf-extract", rev = "6cb6653a0d5db7d175cc9da502095b395e537106" }
```

- Fork: `cortexuvula/pdf-extract`, branch `fix/lopdf-047-ferriscribe`, cut from
  upstream `47b792ba04c5f3b6e478072b2efb8e1a2a06ec7e` (0.12.1, upstream master
  head as of 2026-11-30).
- Fork `version = "0.12.2"` — required, not cosmetic: `[patch.crates-io]` is
  silently ignored unless the patched version is semver-compatible with the
  existing `pdf-extract = "0.12"` requirement (0.x minors are not compatible).
- Source delta vs upstream is exactly two lines: `lopdf = "0.47"` in
  `Cargo.toml` (keeping `default-features = false, features = ["wasm_js"]`) and
  upstream PR #163's one-line `get_page_content(object_id)` fix in `src/lib.rs`
  (`get_page_content` returns `Vec<u8>` since lopdf 0.44). No other source
  changes.
- `crates/processing`'s dev-dependency `lopdf` (fixture builder) moved 0.46 →
  0.47 to match. `cargo tree -i lopdf` now shows exactly two versions in the
  tree: printpdf's 0.31.0 and one shared 0.47.0 (previously 0.31/0.42/0.46).

## Why the patch exists

Two proven defects on our call path, both reproduced with the decision card's
probe harness (`~/.hermes/cache/scratch/pdf-extract-probe`) and pinned by tests
in `crates/processing/src/ocr/mod.rs`:

1. **Silent empty text for RC4-encrypted PDFs with an empty owner password.**
   A valid one-page "Hello PDF" PDF, V2/RC4-128, empty owner password, user
   password `USERPW`, readable by `pdftotext`: pdf-extract 0.12.1 over lopdf
   0.42 returns `Ok("")`. In the app that means "scanned PDF" → pdfium
   rasterization + per-page vision OCR for a document with a clean text layer.
   lopdf 0.46+ recovers the text with the empty owner password.
2. **Process abort on an object-stream reference cycle.** lopdf 0.42's
   `get_compressed_object` drops the caller's `already_seen` set, so an ObjStm
   whose `/Length` references a compressed object inside itself recurses
   without bound: `thread has overflowed its stack / SIGABRT`. `MAX_OCR_FILE_BYTES`
   bounds input size only and `catch_unwind` covers panics — neither covers a
   stack overflow, so the whole app process dies. lopdf 0.46+ threads the set
   through and resolves the cycle to a `ReferenceCycle` error; the page text
   layer still extracts.

Also in the 0.43–0.47 range: object-graph recursion depth bounds
(`MAX_NESTING_DEPTH`), crafted-PDF crash fixes, decompression-size bounds on
streams and xref streams.

Upstream has not committed since 2026-09-16, master still pins `lopdf = "0.42"`,
and its two bump PRs (#156 since 2026-08-16, #163 since 2026-10-09, clean and
mergeable) sit unmerged. Waiting has no timeline.

## Removal trigger

Upstream ships a release with `lopdf >= 0.44` (our source patch is exactly
their #163). Then drop the `[patch.crates-io]` entry and repoint to the
published version, keeping the tests: the encrypted-with-text-layer fixture,
the object-stream cycle fixture and the crafted-XObject fixture pin the
behavior regardless of which lopdf arrives underneath. If upstream adopts
#163's `0.13.0` version bump instead of a 0.12.x release, the workspace
requirement `pdf-extract = "0.12"` must move with it in the same change.

## Interim accepted risk (known behavioral delta)

Verified on upstream's own public corpus test (`cargo test` in the fork —
`tests/docs/alternate-color-space.pdf`): **lopdf ≥ 0.46's content-stream
parser decodes binary garbage into zero-arity graphics operators that
pdf-extract indexes unchecked.** pdf-extract's `Do` handler recurses into ANY
XObject with no `/Subtype /Form` check, so image XObject bytes reach
`Content::decode`; the specific 20 bytes `00000000000063ff9d0000000000000063ff9d00`
decode to one `"c"` (curve) operator with zero operands, and
`process_stream`'s `operands[0]` indexing panics.

- lopdf 0.42 and 0.45: those bytes decode to zero operators → the corpus file
  extracts (2,248,372 chars). Upstream PR #163 (lopdf 0.45) is NOT affected.
- lopdf 0.46 / 0.47: `extract_text` panics. In FerriScribe the panic is caught
  per file (`spawn_blocking` + `catch_unwind`): the file fails visibly with
  "[PDF appears to be corrupt or malformed.]", the import batch continues, the
  process survives. No crash, but a text-loss regression for this document
  class (PDFs whose `Do` recursion feeds image bytes that decode into
  low-arity operators).

The fix options (a `/Subtype /Form` check in pdf-extract's `Do` handler, or
operand-arity guards in `process_stream`) are deliberately NOT in this fork —
the pin must stay byte-equivalent to upstream + #163 so the removal trigger
above stays true. The decision whether to accept the delta or extend the fork
is tracked separately on the kanban board.

## Verification receipts

- RED (pristine 0.12.1 @ lopdf 0.42, worktree `dcaa4af8`): encrypted test
  fails `got ""`; cycle test aborts `SIGABRT: stack overflow`; crafted-XObject
  test fails `page_count left: 1, right: 0` (the file extracted instead of
  failing visibly).
- GREEN (fork 0.12.2 @ lopdf 0.47, `cargo test -p medical-processing --lib`):
  all three pass; the fork's own corpus run shows the delta above.
- Full workspace build/test/clippy/fmt/`cargo tree -i lopdf` receipts are on
  the task card (t_4c894cb4) in the completion handoff.

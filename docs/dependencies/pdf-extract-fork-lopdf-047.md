# pdf-extract fork pin: runtime user-PDF parser onto lopdf 0.47

The runtime parser that reads user-supplied PDFs (`crates/processing/src/ocr/mod.rs`
→ `pdf_extract::extract_text` on `Document::load → maybe_decrypt → doc.decrypt("")`)
now runs on a fork pin instead of published pdf-extract 0.12.1.

## Pin

```toml
[patch.crates-io]
pdf-extract = { git = "https://github.com/cortexuvula/pdf-extract", rev = "312ca901464c3a6107d5890ec3d8bba5ea1fefb7" }
```

- Fork: `cortexuvula/pdf-extract`, branch `fix/lopdf-047-ferriscribe`, cut from
  upstream `47b792ba04c5f3b6e478072b2efb8e1a2a06ec7e` (0.12.1, upstream master
  head as of 2026-11-30).
- Fork `version = "0.12.2"` — required, not cosmetic: `[patch.crates-io]` is
  silently ignored unless the patched version is semver-compatible with the
  existing `pdf-extract = "0.12"` requirement (0.x minors are not compatible).
- Source delta vs upstream is exactly four things:
  1. `lopdf = "0.47"` in `Cargo.toml` (keeping `default-features = false,
     features = ["wasm_js"]`);
  2. upstream PR #163's one-line `get_page_content(object_id)` fix in
     `src/lib.rs` (`get_page_content` returns `Vec<u8>` since lopdf 0.44);
  3. a `/Subtype /Form` check in the `Do` operator handler, and
  4. an under-arity operator skip at the top of `process_stream`'s loop
     (`min_operands`, derived from the operand indexing each arm actually
     performs) — 3 and 4 are fork commit `312ca90`, required by review
     run3496 (see "Release-profile behavior" below).
- `crates/processing`'s dev-dependency `lopdf` (fixture builder) is 0.47 to
  match. `cargo tree -i lopdf` shows exactly two versions in the tree:
  printpdf's 0.31.0 and one shared 0.47.0 (previously 0.31/0.42/0.46).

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

## Release-profile behavior (review run3496, verified)

`crates/processing`'s per-file `catch_unwind` + `spawn_blocking` containment
only works where panics unwind. The workspace `[profile.release]` sets
`panic = "abort"` (root `Cargo.toml:48-53`), so **in shipping builds a parser
panic aborts the whole app process** — that has always been true for any
pdf-extract panic (pristine 0.12.1 over lopdf 0.42 included: a crafted Form
XObject containing a clean zero-arity `c` operator aborts the OLD parser at
the same `lib.rs:1805`), and it is why the guards below live in the fork
rather than relying on `catch_unwind`.

What the lopdf 0.46+ decode change added on top: `Content::decode` now turns
bytes that are not content streams (image XObject raster data, garbage inside
a Form XObject) into graphics operators — including zero-arity operators the
`Do`/path arms index unchecked — where lopdf 0.42 decoded those same bytes to
zero operators. Without guards, importing a previously readable document such
as the public corpus `tests/docs/alternate-color-space.pdf` (2,459,390 bytes,
sha256 `bb11084997baf86b060491b40945eb1fd141fe0e5e3b897a4ecbc8c8db81268f`)
SIGABRT-ed a release-profile process (review run3496's dual-parser probe:
old parser rc 0 / 1,997,480 chars + following-file sentinel; fork at 6cb6653
rc −6 at `src/lib.rs:1805`, no sentinel).

The fork therefore ships two narrow guards (commit `312ca90`):

- **`Do` skips XObjects whose `/Subtype` is not `/Form`.** Only Form XObjects
  carry a content stream; image streams are raster data and are never
  interpreted as operators. This restores — and pins — the lopdf 0.42 outcome
  for every real-world document that draws images: the corpus file extracts
  1,997,480 characters, the same count the 0.42-based parser produced.
- **`process_stream` skips under-arity operators** (`min_operands`, derived
  from the indexing each arm actually performs, so a spec-valid content stream
  is never skipped). Garbage bytes inside a Form XObject that decode into
  operators without enough operands are skipped instead of indexed.

Verified with a dual-parser release probe (`panic = "abort"`,
`codegen-units = 1`, LTO, `opt-level = "s"`): pristine 0.12.1/lopdf 0.42 vs
the fork, over `alternate-color-space.pdf` and three crafted XObject
fixtures —

| fixture | 0.12.1 / lopdf 0.42 (release) | fork 6cb6653 (release) | fork 312ca90 (release) |
| --- | --- | --- | --- |
| `alternate-color-space.pdf` | rc 0, 1,997,480 chars, sentinel | **SIGABRT (−6)** | rc 0, 1,997,480 chars, sentinel |
| image XObject + poison bytes | rc 0, extracted, sentinel | **SIGABRT (−6)** | rc 0, extracted, sentinel |
| Form XObject + poison bytes | rc 0, extracted, sentinel | **SIGABRT (−6)** | rc 0, extracted, sentinel |
| Form XObject + clean zero-arity `c` | **SIGABRT (−6)** (pre-existing upstream) | **SIGABRT (−6)** | rc 0, extracted, sentinel |

The committed regression for the shipping path is
`ocr::tests::release_profile_parser_batch_does_not_abort`
(`FERRISCRIBE_OCR_RELEASE_PROBE=1`): it builds
`crates/processing/examples/ocr_release_batch.rs` with the real release
profile and runs it as a subprocess over garbage-xobject, encrypted, cycle,
broken and next fixtures (plus the corpus PDF via
`FERRISCRIBE_OCR_RELEASE_CORPUS_DIR`), asserting exit code 0,
`panic_abort=true`, per-file outcomes, and the `BATCH-COMPLETE` sentinel —
a bad file fails per-file and the following file still runs. Ordinary
`cargo test` cannot substitute: cargo forces `panic = "unwind"` for test
targets, so a caught panic passes even under `--release`.

### Residual, honestly stated

The guards remove every *newly reachable* abort versus the pre-bump parser,
plus one pre-existing one (the clean zero-arity `c` case). They do NOT make
pdf-extract panic-free: other malformed inputs can still panic inside the
parser (type unwraps like `as_name().unwrap()`, `assert!`s on matrix operand
counts, font/encoding panics), and under `panic = "abort"` any such panic
aborts the app. That is the pre-existing condition of this parser in this
app — identical under pristine pdf-extract 0.12.1 / lopdf 0.42 — accepted
when the runtime parser was first adopted, not a regression introduced by
this pin. Making release-mode parser panics per-file failures (instead of
process fatalities) would require upstream hardening of every panic site or
running the parser out-of-process; both are upstream-scale work and out of
this fork's narrow scope. The `catch_unwind` containment remains valuable in
debug builds and for the unit-test contract.

## Removal trigger

Upstream ships a release with `lopdf >= 0.44` that includes both #163's
`get_page_content` fix AND a guard equivalent to ours (a non-Form XObject
check and/or operand-arity handling) — or upstream accepts the guards from
our fork branch `fix/lopdf-047-ferriscribe` (they are a single commit on top
of #163). Then drop the `[patch.crates-io]` entry and repoint to the
published version, keeping the tests: the encrypted-with-text-layer fixture,
the object-stream cycle fixture, the crafted-XObject fixture and the
release-profile subprocess probe pin the behavior regardless of which lopdf
arrives underneath. If upstream adopts #163's `0.13.0` version bump instead
of a 0.12.x release, the workspace requirement `pdf-extract = "0.12"` must
move with it in the same change.

## Verification receipts

On the task card (t_4c894cb4), attempt 3 (review run3496 rework):

- RED at the pre-guard pin (fork 6cb6653, local commit `3a3814ad`): the
  renamed crafted-XObject unit test fails (`page_count left: 0, right: 1` —
  the caught panic reports the file as corrupt); the release-profile
  subprocess probe aborts (exit-with-signal, stderr pinning the panic at
  `…/6cb6653/src/lib.rs:1805`, no `BATCH-COMPLETE` sentinel); the fork's own
  `extract_all_docs` corpus test panics (rc 101).
- GREEN at the guarded pin (fork `312ca90`): the fork's corpus suite passes
  (2/2); the unit suite passes; the release-profile subprocess probe passes
  with the corpus fixture in the batch (exit 0, `panic_abort=true`, per-file
  outcomes, `BATCH-COMPLETE`, corpus 1,997,480 chars).
- Dual-parser release matrix (old / pre-guard fork / guarded fork) over the
  corpus and three crafted XObject fixtures, as the table above.
- Full workspace build/test/clippy/fmt and `cargo tree -i lopdf` at the exact
  final HEAD: see the completion handoff.

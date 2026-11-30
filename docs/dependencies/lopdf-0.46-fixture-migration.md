# lopdf 0.46 fixture-builder migration (not a runtime parser fix)

> **Superseded on this branch** by `docs/dependencies/pdf-extract-fork-lopdf-047.md`:
> the runtime parser now runs lopdf 0.47 via the pdf-extract fork pin, and the
> dev-dependency below was realigned to 0.47. The interim-risk paragraph no
> longer describes this tree; it is kept verbatim for the historical record of
> the fixture-only migration as merged in the parent lane.

The direct `lopdf` entry in `crates/processing/Cargo.toml` is a **dev dependency**.
It builds synthetic PDF inputs for tests. Upgrading this entry from 0.42 to 0.46
replaces closed Dependabot PR #141's actual manifest change; it does not move
the production PDF parser.

The dependency graph after this migration is deliberately explicit:

- fixture generation: `medical-processing [dev] -> lopdf 0.46.0`;
- user-supplied PDF text extraction: `medical-processing -> pdf-extract 0.12.1
  -> lopdf 0.42.0`;
- write-only PDF export: `medical-export -> printpdf 0.7 -> lopdf 0.31`.

Published pdf-extract 0.12.1 requires lopdf `^0.42`. Cargo cannot unify a 0.46
fixture dependency with that semver-incompatible runtime requirement. Do not
advertise this change as delivering newer parser security fixes to user input.
Runtime parser ownership is now **t_4c894cb4 (Turing)**: Default authorized a
separately reviewed exact-revision pdf-extract fork pin targeting lopdf 0.47.
This PR remains the accepted dev-only scope; no silent lock coercion is used.

**Interim accepted risk:** user PDFs still run on lopdf 0.42, without the
recovered-user-password fix, reference-cycle/recursion bound, crafted-PDF crash
fixes or decompression bound. Input byte limits and catch_unwind do not prevent
stack overflow, memory exhaustion or silent empty text. The runtime follow-up,
not this fixture bump, owns remediation.

## Source review

Compared the published lopdf 0.42.0 and 0.46.0 source trees, not just manifests.
Relevant upstream changes include recovered user-password material for revision
2–4 owner-password key derivation, cycle-aware object-stream loading and bounded
recursion/decompression. API changes also include get_page_content's infallible
Vec return and incremental-save handling. Our fixture builders consume only
Document/dictionary/Content/Stream creation, compression and save, which remain
compatible. These source findings describe the new library, **not** the retained
0.42 production parser's behavior.

## Tests

The existing synthetic text-PDF test now requires its actual expected text,
instead of allowing an empty successful extraction, and drives the real async
`extract_text` PDF-import path with a no-op provider. A malformed PDF batch test
requires an explicit parse-failure result and successful processing of the next
text file. Both tests pass on the old 0.42 builder before the dependency change,
and on the new 0.46 builder afterward. They are compatibility/coverage checks,
not witnesses of an encryption or cycle bug fixed in production. No clinical
PDFs, provider requests, pdfium downloads or live app data are used.

The inherited frontend coverage-floor configuration repair and npm lock
composition are owned separately. A passing command on the old array threshold
shape is not proof of effective floor enforcement.

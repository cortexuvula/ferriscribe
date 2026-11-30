# Transcript layout regression gate

This is the archived c644d42 review's isolated production-component harness, reduced to the absence and blocked-copy layout contracts and made repository-relative. It imports the current `EditorTab`, `TranscriptView`, recording store, copy helper and `src/app.css`; it never copies production markup/CSS into fixtures. All content is synthetic. Native imports are aliased to failing stubs; permitted save/edit bookkeeping and clipboard writes are captured in memory. Non-loopback requests fail the test.

The draft-list IPC returns a fresh empty array, matching the backend's successful `Vec<DraftSummaryResponse>` response. The real generated-drafts store and banner remain mounted: no drafts means no visible banner or additional controls. `frontend_log` explicitly returns null and remains in the call audit (owner-selected policy); all other unlisted commands still throw, and the verifier's unknown-command assertion remains strict.

The isolated entry starts the real app-owned `editParticipant`. Only `begin_edit_session` (no arguments), `ready_edit_frontier` (the issued synthetic session) and `get_edit_content_identities` (that ready session and one synthetic recording UUID) have startup/read fixtures. Wrong scopes, extra keys and out-of-order identity reads are refused. The identity matches Rust's camelCase response and the real client validator: coherent UUIDs and all seven decimal generations, transcript `1`, empty fields `0`. Harness and bridge share the recording UUID; no production stores or readonly flags are patched.

Edit readiness is independent of diarization evidence/format-version **Copy** gates: all 144 blocked-copy cases are still editable after valid startup, as the unchanged production guard intends. The absence and version-2 cases also establish the real editable target. To prove this is not blanket enablement, `?edit=unready` deliberately omits participant startup; the gate asserts disabled Edit, no textarea, blocked Copy, no clipboard writes and no startup/identity calls at every pinned size (one size in smoke). This is a harness-only negative control, not a product mode.

The bridge contract has a standalone Node 24+ regression check (separate from the `src/` Vitest suite):

```
node --test scripts/transcript-layout/tauri.test.mjs
```

It covers the empty array response, audited logging/save/edit bookkeeping, coherent startup/identity responses and strict rejection of unlisted commands or mis-scoped startup reads.

## Run

After `npm ci`, either:

```
uv run --with playwright==1.58.0 python scripts/transcript-layout/verify.py
```

or install `playwright==1.58.0` in a Python venv and run that venv's Python. The script starts/stops its own loopback Vite server on port 14873. It uses `CHROME_PATH`, if provided; otherwise installed macOS Chrome, otherwise Playwright Chromium (`python -m playwright install --with-deps chromium`). CI provisions the venv and Chromium explicitly in `.github/workflows/ci.yml`; missing prerequisites fail, never skip.

Use `--out <directory>` for durable evidence. Default outputs go under ignored `node_modules/.cache/transcript-layout/evidence`. `--smoke` runs the original 390×800 fold-possible reproduction only. Run Python normally, never with `-O` (assertions are the gate).

## Mandatory matrix

- Blocked: 2 reasons (fold possible and unknown saved evidence) × 3 format versions (absent, 0, 1) × 2 themes × 3 modes (normal, grayscale, forced colors) × 4 viewports (390×800, 360×640, 320×640, 800×800) = 144 cases.
- Absence: completed-with-unassigned / skipped / unknown × both themes × all three modes = 18 cases at 360×640, through the production owner.
- Allowed version-2 Copy positive control: exactly one in-memory clipboard write.
- Readonly startup-negative control: disabled Edit at all four sizes (one in smoke), independent of blocked Copy.

The printed full counts are 144 blocked + 18 absence + 1 positive + 4 readonly; smoke prints 1 blocked + 1 readonly. Each ready visit asserts exactly one enabled Edit and no generated-draft banner; the unready visit asserts disabled Edit instead.

Every blocked case must retain the exact gated reason/remedy, display it without hover, disable Copy and produce zero clipboard writes. Before interaction can auto-scroll anything, measure controls, explanation and every text line against the viewport and clipping ancestors; reject overlaps and failed button hit testing. Then actually open Edit and require the textarea. Light/dark matched captures must differ in surface color and image hash. Save incremental JSON, screenshots, console exceptions and blocked requests even on failure. Counts are asserted, not inferred from screenshot filenames.

The original absence checks remain separate from blocked layout checks; a green absence gate cannot approve blocked geometry. The baseline reproduction in `docs/reviews/issue-111/before` fails for Export Audio right-edge clipping and Edit below the viewport even though document scrollWidth alone misses the defect.

## Scope

This proves synthetic Chromium component layout, not native Tauri/WebKit, database persistence, model attribution quality, actual retranscription/export, OS clipboard, full application chrome or screen-reader behavior. Existing #108 absence-state semantics are not repaired here. Keep functional, layout, native and release verdicts separate.

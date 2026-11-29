# FerriScribe 0.86.0 — DB-safety release (Stages 17–18 accepted; Stage 19 dormant)

| | |
|---|---|
| Branch | `feat/db-safety-stage17-18` off `master` @ v0.85.1 (`299f1288`) |
| Version carriers | `package.json`, `src-tauri/Cargo.toml`, `src-tauri/tauri.conf.json`, `Cargo.lock` (`rust-medical-assistant`) → **0.86.0** |
| Split audit | [`docs/release-0.86.0-split-audit.json`](release-0.86.0-split-audit.json) — every changed path classified, per-file sha256 and gating evidence |
| Changelog | [`CHANGELOG.md`](../CHANGELOG.md) |
| Scope | Local branch only. **No install, no tag, no publication** — install and release are separate owner gates. |

Owner decision (live chat, 2026-11-29 — "yes lets split it"): the already-accepted
DB-safety work ships as its own minor instead of waiting for the Stage-19
acceptance chain. Stage 19 continues on its own lane (`t_2343695f`). The split is
an **acceptance boundary, not file surgery**: Stage-19 code ships dormant behind the
off-by-default `synthetic-native` feature because it is needed later anyway.

## 1. What is in 0.86.0

### Database — schema 21 → 25 (one-way)

| # | Migration | Purpose |
|---|---|---|
| 22 | `audio_artifacts` | local-only audio evidence / capture reservations (Stage 02 B1a) |
| 23 | `content_identities` | per-field mutation identity and generations (Stage 14 E1a) |
| 24 | `recording_edit_receipts` | immutable edit-operation receipts (Stage 15 E1b) |
| 25 | `recording_generated_drafts` | encrypted, unapplied conflict drafts (Stage 17 E2) |

### Data custody, encryption and pool (DB-05/06/07, Stage 12 D2, Stage 18 F2)

- **Data-directory ownership leases** (`crates/db/src/ownership.rs`): process-death-released
  OS file locks. A second FerriScribe process (desktop app, backup sidecar, maintenance
  tooling) no longer initializes against a directory another process owns; the app logs
  *"another FerriScribe process owns the data directory; skipping initialization"*.
- **Coordinated DB file-family transitions** (`family_transition.rs`): one coordinator for
  plaintext → encrypted startup conversion, snapshot placement, parking and rollback, with a
  durably written journal under `.ferriscribe-transitions/<operation id>/` (0700) and crash
  re-entry that verifies the actual members on disk.
- **Pool / durability** (`pool.rs`, `durability.rs`): the SQLCipher key is applied before
  journal access on every physical connection; WAL, `foreign_keys=ON`,
  `busy_timeout=5000` and the requested `synchronous` value are installed per connection.
  New explicit API `create_pool_with_durability(path, key, DurabilityPolicy::{WalNormal, WalFull})`.
  The existing `create_pool` / `Database::open` stay **WAL/NORMAL** — no setting, environment
  switch or UI preference is added; the owner's default/latency selection is pending.
- **Bounded diagnostics** (`diagnostics.rs`): `DiagnosticRecord { category (closed enum), count }`
  is the only certified machine payload; legacy errors/status strings are *not* safe payloads
  and are unchanged.

### Generated-draft conflict safety (Stage 17 E2)

- SOAP, referral, letter, peer discussion, synopsis and transcription capture one coherent
  producer-start snapshot and build prompts strictly from it.
- Before the single `IMMEDIATE` CAS publish, the backend scans its edit registry and asks the
  active editor participants (bounded ≈1.8 s) whether they hold dirty or unacknowledged edits.
  Any conflict → the output is kept as an **encrypted, unapplied draft**, never auto-applied.
- `GeneratedDraftsBanner` lists kept drafts with provider/model, time and conflict reason;
  **Preview** / **Apply Draft** (revision-qualified; a silent overwrite is impossible) /
  **Dismiss** / **Retry Save Draft**. No success chime, no editor-state overwrite.
- If the draft insert itself fails, the output is held in a bounded (64) retry map and
  **close / quit / restart refuse to exit** while any output remains unpersisted
  (`RESTART_REFUSED_RETRY_DRAFTS_UNPERSISTED`). Full map → new generations are refused
  *before* inference with a `capacity` error.
- Pipeline and mobile `/v1/jobs` report `draft_retained` / `preservation_failed` as terminal
  stages; they never claim completion for non-applied output.
- Backups carry drafts; purge cascades draft rows inside the shared purge transaction.

### Edit barrier and content identity (Stages 14–16 E1)

- Every editor commit and generated publish goes through the edit coordinator / barrier with
  an immutable receipt; the frontend edit ledger/frontier keeps dirty tokens and save
  ownership outside component lifetime. Authenticated mobile `PUT`s join the same field
  admission.

### Trash, recovery and cleanup (Stage 10 C2 / DB-02, Stage 13)

- **Immutable cleanup intents + one guarded drain** (`cleanup_intent.rs`,
  `src-tauri/src/cleanup_drain.rs`): automatic retention, *Purge Now* and the boot/tick retry
  all commit individually identified intents inside the purge transaction and drain them with
  object/generation identity checks — no path-wide destructive loops. `cleanupBlocked` is
  announced honestly in the Trash panel (no automatic-completion promise).
- **Accessibility (Stage 13 / Stage 11 P6)**: Trash text and actions clear 4.5:1 on the actual
  tokens in both themes; `ConfirmDialog` is viewport-constrained and scrollable with complete
  headings at 320 px / 200 % zoom; Trash toolbar and rows wrap instead of overflowing; backup
  progress-step log contrast ≥ 4.5:1.

### Backup, restore and verification (Stages 03–07)

- One-shot target-copy verifier `ferriscribe-backup-verifier` and fail-closed launcher
  `ferriscribe-verifier-launcher` (`crates/backup/src/bin/`); API surface and consumption
  contract in `docs/remote-verifier-b2b1-b2b2-handoff.md`; offline provisioning in
  `docs/runbooks/verifier-offline-provisioning.md`; source qualification in
  `docs/runbooks/backup-source-qualification.md`.
- Restore flow with `KeyInstall::Skip` (`restore_flow.rs`), remote retention, remote source
  jobs, coverage accounting and the v4 free-space capacity gate.
- Settings → Backup pane renders *verified recovery point* / *local-only* / *DB_ONLY*
  truthfully; stale or invalid verification timestamps are never painted green.

## 2. What is deliberately NOT in it

- **Stage 19 — native interposition (`synthetic-native`).** Every Stage-19 artefact is on the
  branch but inert: `default = []` in `src-tauri`, `crates/db`, `crates/security` and
  `crates/backup`; `stage19-single-instance` is an optional dependency enabled only by that
  feature; `synthetic_native` modules are declared under `#[cfg(feature = "synthetic-native")]`;
  the `.sb` profile and the two alternate Tauri configs are read only by the synthetic harness.
  In the shared Rust files the default branches are master's/accepted code (the split audit
  records the line-by-line reading of every `synthetic-native` hunk). Nothing in Stage 19 is
  accepted or activated by this release; its flags (`t06c_authorized`, `stage19_accepted`,
  `whole_plan_accepted`) stay `false`.
- **Cargo advisories** — `libsqlite3-sys` CVE-2026-119375 and `quinn-udp` are release blockers
  on their own card and must land before the install gate; the 11 Dependabot PRs are triaged there.
- No tag, no `/Applications` install, no publication.

## 3. Upgrade and rollback posture

1. **Before upgrading**, take a verified encrypted backup from the installed 0.85.1 (DEVICE
   scope, including audio). It is the only rollback path.
2. The first launch of 0.86.0 migrates the store to **schema 25**. From then on **v0.85.1 cannot
   open it**: the old binary does not know `recording_generated_drafts` and its strict
   migration-history validation rejects forward histories.
3. **Rollback** = reinstall the matching binary *and* sidecar (0.85.1) and restore the
   matched-version verified backup — complete DB family plus required audio. Database-only
   replacement cannot recover audio that was already removed; never open a schema-25 store with
   an older binary or an external tool. (`docs/stage17-e2-runbook.md` §3, `docs/stage18-f2-durability.md`)
4. **Rollback trigger** (decided before the release, per the release-cut rule): *any* of —
   the upgraded app fails to boot, a migration/schema refusal appears in the log, or the
   ownership-lease check misfires on the target machine — within the first session after
   install. **Command**: the owner reinstalls the 0.85.1 installer and restores the pre-upgrade
   verified backup through Recovery. The owner runs it; nothing is automated here.
5. Legacy plaintext stores are converted at startup through the family-transition coordinator.
   The **original plaintext copy is retained** under `.ferriscribe-transitions/<operation id>/`
   after success and is *not* retired by this release — "fully encrypted at rest" is therefore
   not claimed while it exists. Its retirement is a separate, documented owner step.

## 4. Verification record (local, 2026-11-29, host `Andres-Mac-Studio-4180.local`)

Environment: cargo 1.99.0 / rustc 1.99.0 / node v26.8.1 / npm 11.19.0;
`CARGO_TARGET_DIR=<worktree>/target`, `CARGO_INCREMENTAL=0`. Exact commands, exit codes and
log digests are embedded in the split audit (`verification.steps`).

### Required proofs — default graph clean, dormant path compiles

| # | Command | Exit | Result |
|---|---|---|---|
| 1 | `cargo build --workspace` | **0** | round 1 compiled all 564 crates from scratch; round 2 on the final content (after the two test-only fixes below) finished `dev` in 29 s |
| 2 | `cargo test --workspace` | **0** | 58 test binaries · **2830 passed · 0 failed · 9 ignored** (identical with `--no-fail-fast`) |
| 3 | `cargo build -p medical-backup --features synthetic-native` | **0** | dormant sidecar path compiles |
| 4 | `cargo build -p rust-medical-assistant --features synthetic-native` | **0** | dormant Tauri path compiles (needs `npm run build` → `dist/`, exit 0) |

### CI-equivalent gates on the branch

| Gate | Exit | Result |
|---|---|---|
| `node scripts/check-version-sync.mjs` | 0 | `0.86.0` in sync across the 3 carriers |
| Cargo.lock is the 4th carrier (CI grep) | 0 | `Cargo.toml = Cargo.lock = package.json = tauri.conf.json = 0.86.0` |
| `cargo fmt --all -- --check` | 0 | clean |
| `cargo clippy --workspace --all-targets -- -D warnings` | 0 | clean |
| `npm run check` (svelte-check) | 0 | 0 errors, 0 warnings |
| `npm run lint` (eslint) | 0 | 0 errors (137 style warnings — `no-useless-escape`, `svelte/prefer-*` — CI does not gate on warnings; see round-1 finding 2) |
| `npx vitest run` | 0 | 130 files · **1453 passed** |
| `npm run test:coverage` | 0 | all thresholds met (63.98 % lines · 55.13 % branches · 64.06 % functions overall) |

Not run here: the Linux-only CI jobs (`local-tts` clippy leg, Linux/Windows test matrix) and
`cargo audit` (advisories are the separate blocker card).

### Round-1 findings fixed on the branch (both test-only; Codie must review them)

1. **`cargo test --workspace` failed 11 `medical-backup` tests** (round 1, exit 101): every
   TLS fixture panicked with *"Could not automatically determine the process-level
   CryptoProvider"*. Cause: workspace-wide feature unification lets `tauri-plugin-updater`
   (through `src-tauri`) add rustls' `ring` on top of the `aws-lc-rs` that reqwest/tokio-rustls
   enable; the fixtures' `ServerConfig::builder()` then has no unique default provider.
   Per-crate runs never see this (`cargo tree -p medical-backup` shows `aws-lc-rs` only), which
   is why the campaign's per-crate acceptance runs were green while CI's
   `cargo test --workspace --lib` would be red. Fix: `crates/backup/src/lib.rs::install_test_crypto_provider()`
   (`#[cfg(test)]`) called before each of the four `ServerConfig::builder()` sites. The
   production client goes through reqwest, which selects its provider explicitly. Round 2: 189/189.
2. **`npm run lint` failed with one error**: `no-useless-assignment` at
   `src/lib/stores/editorWiring.test.ts:108` (a `view = render(...)` whose value was never read).
   Fix: drop the assignment and make the first binding `const`, matching the pattern already
   used at line 136 of the same file. Re-run: 0 errors; the file's 15 tests pass.

## 5. Release-split audit

`docs/release-0.86.0-split-audit.json` (generator `scripts/release-split-audit.py`, base
`master` = `299f1288`) covers **every** path that differs from master — the 186 original
`git status` entries plus the version carriers and release artefacts expand to **230 files**
(97 modified, 133 added; the audit file itself is excluded from its own list because it cannot
carry its own digest):

| Category | Files | Meaning |
|---|---|---|
| `stage17-18` | 178 | accepted work, no Stage-19 gating |
| `stage19-dormant` | 26 | every changed line behind the feature: `#[cfg(feature = "synthetic-native")]` items, `cfg!` branches that are constant-false, modules declared under such a gate, the optional vendored dependency, the `.sb` profile and the two alternate Tauri configs |
| `shared` | 21 | accepted-work files that also carry gated statement-level probes/alternates (e.g. `src-tauri/src/lib.rs`, `state.rs`, `quit.rs`, `restart.rs`, `crates/backup/src/main.rs`) plus the five cargo manifests/lockfile |
| `release-meta` | 5 | version carriers (`package.json`, `tauri.conf.json`), `CHANGELOG.md`, this document, the audit generator |

No path is unclassified (the generator aborts on an unknown path); no file was found that
cannot stay dormant. `src-tauri/src/synthetic_native.sb` is committed byte-for-byte
(sha256 `1d351bf6…`, the digest pinned by the Stage-19 lane). The two synthetic Tauri
configs received only the version-string bump so a synthetic binary cannot report a stale
version.

### Flagged for the reviewer / owner

- `docs/stage16-e1c.md` is a **historical** candidate record whose header says
  "INCOMPLETE — do not approve or ship this source"; it describes the state of the Stage-16
  wiring round on 2026-11-12, before the later Stage 17/18 repairs and the sealed rendered-UI
  acceptance. It is kept verbatim as campaign evidence and does not describe the shipped state.
- `package-lock.json`'s root version is `0.81.0` — pre-existing drift, not a version carrier
  per `scripts/check-version-sync.mjs` / CI; left untouched exactly as the previous four
  release commits did.
- The 13 `medical-*` library crates (`version.workspace`, 0.1.x) are deliberately **not**
  bumped: they version independently of the app (root `Cargo.toml` comment).

## 6. Commit layout on the branch

Accepted work lands first in subsystem chunks, then the dormant Stage-19 sources, then the
release commit (version carriers, `Cargo.lock`, notes, audit). Mixed files stay in their
subsystem chunk; their gated hunks are listed in the audit.

## 7. Gates that remain owner-side

Codie review of this branch · advisory clearance (`t_b5ff1304`) · install gate · release /
publication gate.

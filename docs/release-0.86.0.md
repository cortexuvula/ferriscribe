# FerriScribe 0.86.0 — DB-safety release (Stages 17–18 accepted; Stage 19 dormant)

| | |
|---|---|
| Branch | PR #151 merged into `master` at `42337124`; post-merge documentation based on `0d936860` (release audit base: `82ddba78`) |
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
  branch but inert: `default = []` in `src-tauri`, `crates/db` and `crates/security`;
  `crates/backup` declares no `default` key at all, so cargo's implicit default feature
  set is empty there; `stage19-single-instance` is an optional dependency enabled only by
  that feature; `synthetic_native` modules are declared under
  `#[cfg(feature = "synthetic-native")]`; the `.sb` profile and the two alternate Tauri
  configs are read only by the synthetic harness.
  In the shared Rust files the default branches are master's/accepted code (the split audit
  records the line-by-line reading of every `synthetic-native` hunk). Nothing in Stage 19 is
  accepted or activated by this release; its flags (`t06c_authorized`, `stage19_accepted`,
  `whole_plan_accepted`) stay `false`.
- **Cargo advisories** — `libsqlite3-sys` CVE-2026-119375 and `quinn-udp` are release blockers
  on their own card and must land before the install gate; the 11 Dependabot PRs are triaged there.
- No tag, no `/Applications` install, no publication.

## 3. Upgrade and rollback posture

All 0.85.1 behaviour cited below is read from the pinned base `299f1288`
(`crates/backup/src/{main,snapshot,job,store,drill,keys}.rs`,
`src-tauri/src/commands/{backup,recovery,settings,mod}.rs`,
`src-tauri/src/commands/transcription/inner.rs`, `src-tauri/src/commands/content_sync.rs`,
`src-tauri/src/{state,sweeps}.rs`, `crates/db/src/{settings.rs,migrations/mod.rs}`,
`src/lib/components/settings/sections/RecordingStorage.svelte`). The procedure in
§3.4 is a **frozen-source trace of those command contracts, not a live rollback**:
nothing here was executed against a real installation, keychain or clinical store
(no PHI, no keychain, no install — owner gates). Dry-run it on a synthetic library
before relying on it.

### 3.1 Before upgrading (from the installed 0.85.1) — and the coverage precondition

Build a **self-contained** pre-upgrade snapshot with the sidecar's `backup`
subcommand — not only with the scheduled job (§3.3 explains why) — and prove it
with `drill`:

```sh
SIDECAR="/Applications/FerriScribe.app/Contents/MacOS/ferriscribe-backup"   # 0.85.1
DATA="$HOME/Library/Application Support/rust-medical-assistant"           # dirs::data_dir()/rust-medical-assistant
"$SIDECAR" backup                                       # → "snapshot <id> built at $DATA/backups/<id>" + "  files: N, recordings rows: R, bytes: B"
"$SIDECAR" verify --snapshot-dir "$DATA/backups/<id>"   # → "snapshot <id> verified: N files, B bytes, R recording rows"
"$SIDECAR" drill  --snapshot-dir "$DATA/backups/<id>"   # → "DRILL PASSED for <id>"
```

Record the snapshot id and the `R` figure.

**Self-contained describes the payload tree, not the library.** `backup` resolves
**one** directory — the storage path configured *at backup time*
(`main.rs::resolve_recordings_dir`, 247–275; the same resolution the app uses,
`src-tauri/src/commands/mod.rs:182–198`) — and stages the regular files directly
inside it, non-recursively (`StagingMode::Hardlink` in `main.rs::build_options_from`,
277–304; `snapshot.rs:337–364`). With the `VACUUM INTO` DB copy, `config/keys.json`
and the wrapped DB key that makes a tree in which every listed file is present and
nothing unlisted is smuggled in — nothing more. (0.86.0's own `backup` builds a v4
coverage-qualified snapshot with a per-row coverage line instead —
`StagingMode::PrivateCopy`, `crates/backup/src/main.rs:506–509` on this branch; that
accounting does not exist in 0.85.1 and cannot be applied to a snapshot 0.85.1 built.)

**What `verify` and `drill` do not check.** `verify_snapshot`
(`snapshot.rs:448–507`) proves that the receipt, the decrypted manifest and the
payload files agree. `drill` restores into a scratch directory, compares the restored
DB's `recordings` row count with the receipt's `recording_count` — both derived from
the same DB copy (`snapshot.rs:397`; `count_recordings`, 753–758, is
`SELECT count(*) FROM recordings`; `drill.rs:91–117`) — and decrypts **one** audio
file (`drill.rs:119–137`). Neither command ever compares a row with its audio file,
so `R recording rows` is a DB row count, not a count of the audio in the snapshot.
`verify` + `DRILL PASSED` therefore cannot certify that every recording row has its
audio in the snapshot.

**Why that matters for this install.** Settings → Storage can be changed or reset at
any time — the pane's own hint says *"New recordings will use this folder."*
(`RecordingStorage.svelte:4–17,32`). The 0.85.1 app saves that setting without moving
any existing audio (`commands/settings.rs:186–194` → `crates/db/src/settings.rs:87–100`),
and every row keeps the absolute `audio_path` it was saved with
(`resolve_recordings_dir(…)` + `{id}.enc` at save time, `content_sync.rs:1382–1384`);
transcription resolves the row's path first and then only the *current* folder by
file name (`transcription/inner.rs:101–146`). Source-traced consequence (not
executed): recording A saved under the default location → Storage changed → recording
B saved under the custom location → `backup` holds both rows but only B's audio, and
`verify`/`drill` pass. After §3.4, A is listed but its audio resolves nowhere — it
still exists in the preserved `$DATA.upgraded-0.86.0.<stamp>/recordings/`, so nothing
is destroyed, but the restored library is incomplete.

**Admission precondition — all of P1–P3, or STOP.**

- **P1 · single, proven location.** Every recording still in the library (Trash
  included) was saved in the folder Settings → Storage shows *now*, and that is the
  only folder audio was ever written to for those rows. The owner must be able to
  assert this from the storage history: if the folder was ever changed or reset while
  retained recordings existed, if audio was ever moved by hand, or if the history is
  unknown → **STOP**.
- **P2 · count screen (necessary, not sufficient).** The number of `*.enc` files
  directly in that folder equals `R`:
  `find "<storage folder>" -maxdepth 1 -type f -name '*.enc' | wc -l`.
  A mismatch → **STOP** — it cannot tell a real gap from a stray file or from a row
  that holds no local audio by design (e.g. a synced partner's row with an empty
  `audio_path`, `content_sync.rs:381`); resolving that is the separate procedure
  below. A match is only a screen — a stray file can mask a missing one; P1 is the
  proof.
- **P3 · the drill's sample line.** `sample recording decrypts OK (…)` must be
  present. `sample decrypt: skipped (no recording files in snapshot)` on a library
  that has audio → **STOP**.

**On STOP:** the snapshot does not qualify for §3.4 and the procedure is not
admitted. Do not upgrade on the strength of it. Mixed, historical or unknown storage
layouts, or coverage that cannot be proven, need a separately reviewed
preservation/restoration procedure (every location that ever held audio preserved,
each row's `audio_path` checked against the snapshot DB, audio restored per row) —
that procedure is **not part of this release** and is an owner decision before such
a library is upgraded.

If the daily schedule is installed
(`~/Library/LaunchAgents/com.cortexuvula.ferriscribe.backup.plist`) and
Settings → Storage points outside the data directory, write that path down: §3.4
step 4 needs it.

The keychain entries are untouched by the upgrade: 0.86.0 opens the same
`medical.db` with the same `rustMedicalAssistant` / `db-key` secret.

### 3.2 After the first 0.86.0 launch: schema 25, one-way for this install

The first launch applies migrations 22–25 **inside the same encrypted `medical.db`**.
The plaintext → encrypted family transition (§3.5) runs only for legacy plaintext
stores.

**Prohibition:** never launch v0.85.1 — or any external tool — against the schema-25
store, and never "roll back" by pointing 0.85.1 at the upgraded data directory.
0.85.1 does not know `audio_artifacts`, `content_identities`,
`recording_edit_receipts` or `recording_generated_drafts`; writes it makes are outside
the 0.86.0 integrity model, and its **startup orphan-audio sweep deletes
`{uuid}.enc` files that have no row** in the database it can see
(`src-tauri/src/sweeps.rs:690` `orphaned_enc_sweep`, run from `state.rs:913–915`
on every boot) — audio created after the upgrade has rows only in the schema-25
store.

**This is an operator rule, not something the old binary enforces.** 0.85.1 does
*not* refuse a newer schema: `MigrationEngine::migrate`
(`crates/db/src/migrations/mod.rs:180–224` at v0.85.1) reads
`MAX(version)` from `schema_version` (line 246), applies only migrations
`> current` (line 193), and returns success with nothing applied when the store is
newer than its registry (which ends at 21). The strict check that refuses a newer
recorded version — `validate_applied_history`, *"database schema version N … is newer
than this binary supports"* (`crates/db/src/migrations/mod.rs:220,336,389` on this
branch) — is **introduced by 0.86.0** and protects 0.86.0-and-later binaries. A
downgrade to 0.85.1 against the migrated store would therefore *appear to work* and
silently diverge; that is exactly why rollback means §3.4, not relabelling the
directory. (Review finding R2.)

### 3.3 Which snapshot restores

0.85.1's job picks the staging mode from its target (`job.rs:193–198`):
`Stream` for any target, `Hardlink` for local-only. A `Stream`-staged local copy has
**no recording payload files** and fails `verify` with *payload file missing*
(`snapshot.rs:469`).

| How the snapshot was made | Local copy under `<data dir>/backups/<id>/` | Restore with |
|---|---|---|
| `ferriscribe-backup backup` (§3.1), or a local-only scheduled job | self-contained | `restore --snapshot-dir <dir>` |
| scheduled job / *Back up now* with a **folder** target | `Stream` — incomplete | `restore --store-dir <folder>` (re-assembles the **newest** committed snapshot: `main.rs:455`, `id = None`) |
| scheduled job / *Back up now* with an **agent** target | `Stream` — incomplete | `pull --url URL --token T --id <id> --out DIR`, then `restore --snapshot-dir DIR/<id>` |

`restore --store-dir` cannot select an older snapshot: if a 0.86.0 job has run since
the upgrade, the newest entry is a schema-25 snapshot and the wrong rollback source.
That is why §3.1 insists on an explicit, recorded, self-contained snapshot — and
*self-contained* in that table describes the payload tree only (every manifest file
present); whether the tree also carries every recording's audio is the separate §3.1
precondition, which `verify`/`drill` cannot establish.

### 3.4 Rollback procedure — operator-run, 0.85.1 binaries

The 0.85.1 **GUI Recovery dialog is not the rollback path.** It admits only a
plaintext SQLite file and rejects an encrypted snapshot with *"Selected file is not a
plaintext SQLite database. Encrypted backups cannot be restored without the original
keychain entry."* (`src-tauri/src/commands/recovery.rs:78–89` at v0.85.1), replaces
only `medical.db`, **wipes and re-mints the keychain DB key** (lines 121–123), and
restores no audio. The rollback path is the 0.85.1 **sidecar**:
`main.rs::cmd_restore` (443–496) → `snapshot::restore_snapshot` (540–630), which
re-verifies the snapshot (548), refuses a non-empty destination (551), reconstructs
`medical.db` + `recordings/*` + `config/keys.json`, and installs the recovered DB
key with `KeyInstall::IfAbsentOrEqual` (466, 597–605).

```sh
SIDECAR="/Applications/FerriScribe.app/Contents/MacOS/ferriscribe-backup"   # the REINSTALLED 0.85.1 bundle's sidecar
DATA="$HOME/Library/Application Support/rust-medical-assistant"
```

1. **Reinstall 0.85.1** with the owner's installer (the app and its bundled sidecar).
   Confirm the bundle, do not launch it yet:
   `defaults read /Applications/FerriScribe.app/Contents/Info.plist CFBundleShortVersionString`
   → `0.85.1`.
2. **Stop every writer.** Quit FerriScribe; `pgrep -fl FerriScribe` must be empty. If
   the daily schedule is installed, remove it for the duration
   (`"$SIDECAR" uninstall-schedule` → *"removed launchd agent
   (com.cortexuvula.ferriscribe.backup)"*); `pgrep -fl ferriscribe-backup` must be
   empty.
3. **Preserve the upgraded state — rename, never delete:**
   `mv "$DATA" "$DATA.upgraded-0.86.0.$(date +%Y%m%d-%H%M%S)"`
   The schema-25 `medical.db` (+`-wal`/`-shm`), `bin/`, `logs/`, `backups/`,
   `config/` and any `.ferriscribe-transitions/` copy stay exactly as 0.86.0 left
   them. From here on
   `SNAP="$DATA.upgraded-0.86.0.<stamp>/backups/<pre-upgrade snapshot id>"`.
   Keep that directory until the owner decides (§3.6).
4. **Preserve a custom audio location too.** If Settings → Storage pointed at a
   directory outside the data directory, rename it the same way
   (`mv "<storage_path>" "<storage_path>.upgraded-0.86.0.<stamp>"`) — otherwise the
   old app's startup `orphaned_enc_sweep` (§3.2) deletes every post-upgrade
   recording in it on first launch.
5. **Verify the snapshot with the 0.85.1 sidecar** (fail-closed):
   `"$SIDECAR" verify --snapshot-dir "$SNAP"` and `"$SIDECAR" drill --snapshot-dir "$SNAP"`
   → `DRILL PASSED`. The wrapping key comes from the keychain
   (`rustMedicalAssistant` / `backup-wrapping-key`); if the keychain was lost, add
   `--escrow-file <recovery sheet | USB escrow file>` to every sidecar command.
6. **Restore into a fresh, empty data directory — never into the upgraded one, never
   with `--force`** (`--force` also switches the key install to *Overwrite*, 464):
   ```sh
   mkdir -p "$DATA"
   "$SIDECAR" restore --snapshot-dir "$SNAP" --dest "$DATA"
   ```
   Expected: `restored <id> → <DATA> (N files, db key recovered: true)` and
   `db key: AlreadyPresent — the restored database will open on this machine`
   (same machine, same keychain `db-key`). `Installed` is also correct (the keychain
   held no key; it was recovered from the snapshot). **`REFUSED: … DIFFERENT
   database key` (478, exit 1) → stop.** Do not add `--force`; find out why the
   keychain key differs from the snapshot's before touching anything. The restored
   `medical.db` is a `VACUUM INTO` copy with no WAL/SHM beside it — nothing from the
   upgraded store can be replayed into it.
7. **Put the audio where the app expects it — only under the §3.1 precondition.**
   Step 7 is admissible only if P1–P3 held for `$SNAP`: the restored
   `$DATA/recordings/` then holds exactly the audio of the folder Settings → Storage
   showed at backup time, and nothing can be moved into place that the snapshot never
   held. If P1–P3 did not all hold, stop here — the library needs the separate
   procedure (§3.1, *On STOP*), and the preserved directories from steps 3–4 stay
   untouched until then. Under the precondition:
   - Default storage path: nothing to do — `$DATA/recordings/` *is* the restored
     library and every row's `audio_path` points into it.
   - Custom path:
     `mkdir -p "<storage_path>" && mv "$DATA"/recordings/* "<storage_path>/"` — every
     row's `audio_path` is `<storage_path>/<uuid>.enc`, which exists again.
   Confirm the placed set: the number of `.enc` files in that folder equals the
   snapshot's `R`, and step 8 shows the oldest recording's audio.
8. **Start the old binary.** Launch `/Applications/FerriScribe.app`: it opens the
   restored schema-21 store with the keychain key. Check that it boots, that recent
   recordings and transcripts are visible and that Settings shows the storage path.
   Re-install the daily schedule from Settings → Backup if step 2 removed it (that
   also re-stages the 0.85.1 sidecar into `$DATA/bin/`).

### 3.5 Legacy plaintext stores

Legacy plaintext stores are converted at startup through the family-transition
coordinator. The **original plaintext copy is retained** under
`.ferriscribe-transitions/<operation id>/` after success and is *not* retired by
this release — "fully encrypted at rest" is therefore not claimed while it exists.
Its retirement is a separate, documented owner step. After a rollback that copy
sits inside the preserved `$DATA.upgraded-0.86.0.<stamp>` directory and is not
touched by §3.4.

### 3.6 What a rollback does not bring back, and what it leaves behind

- Recordings and edits made **after** the upgrade exist only in the preserved
  `$DATA.upgraded-0.86.0.<stamp>` store (schema 25) and in any 0.86.0 backups. 0.85.1
  cannot show them. Returning to 0.86.0 means renaming the preserved directory back
  (the inverse of step 3) and, if applicable, the audio directory back (step 4) —
  §3.4 never writes into either.
- The restore replaces `config/keys.json` with the snapshot's copy: provider keys
  added or rotated after the upgrade live only in the preserved directory.
- The restored library is complete only under the §3.1 precondition. Audio saved
  under any other storage location is in no snapshot the 0.85.1 sidecar builds and is
  therefore not restored; it remains in the preserved directories (steps 3–4) and
  needs the separate procedure.
- Logs, `backups/`, `bin/` and `.ferriscribe-transitions/` are not part of any
  snapshot and exist only in the preserved directory.

### 3.7 Rollback trigger (decided before the release)

Run §3.4 on *any* of the following within the first session after install: the
upgraded app fails to boot; a migration/schema refusal appears in the log; the
ownership-lease check misfires on the target machine. The owner runs the procedure;
nothing is automated.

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

### Round-2 rework after Codie's review (R1–R3, run 3408) — docs, audit generator, tests only

Review verdict at `bea11619`: R1 the documented rollback was not executable with the
prescribed backup; R2 a false "old binary refuses" claim; R3 fifteen dormant Stage-19
files audited as accepted. Fixes on the branch:

- **R1** — §3 rewritten as an operator-run, matched-version procedure traced against the
  *0.85.1* command contracts (sidecar `backup`/`verify`/`drill`/`restore`, snapshot
  kinds, keychain key install, audio placement, the startup orphan-audio sweep). The
  GUI Recovery dialog is explicitly excluded as a rollback path.
- **R2** — §3.2 and `docs/stage17-e2-runbook.md` §3 now state that 0.85.1 does *not*
  refuse a newer schema (its engine reads `MAX(version)` and applies nothing); the
  prohibition stands as an operator rule, and `validate_applied_history` is identified
  as a 0.86.0 addition.
- **R3** — `scripts/release-split-audit.py` resolves module ancestry per Rust 2018:
  sibling `foo.rs` roots, `mod.rs` roots one directory up, `#[path = "…"]` aliases by
  resolved path through a package-wide alias index, a full declaration-chain walk, and
  "dormant only if *every* declaration chain ends in a gate that compiles neither by
  default nor under `cfg(test)`". `scripts/test_release_split_audit.py` (18 unittest
  cases, stdlib only) pins those rules. Audit regenerated: exactly the 15
  `src-tauri/src/synthetic_native/*.rs` descendants move `stage17-18 → stage19-dormant`
  (163 / 41 / 21 / 6 at that round; refreshed totals in §5); no other classification changed.

Proofs for this pass (receipts embedded in the audit as steps `20-`…`23-`): the
unittest suite exits **0** on Python 3.9.6 and 3.14.10 (`18 tests … OK`); the same
suite run against the *pre-fix* generator from `bea11619` exits 1 with 15 failures and
4 errors, i.e. the tests do catch R3; and `git diff --stat bea11619 -- '*.rs'
'**/Cargo.toml' Cargo.toml Cargo.lock package.json …` is **empty** — no Rust source,
manifest, lockfile or frontend file changed in this pass, so the Rust and frontend
receipts above (steps `00-`…`15-`, run on the content of `bea11619`) still bind to this
content. The Rust build/test commands were **not re-run** for this pass.

### Round-3 rework after Codie's round-2 review (R1 follow-up: audio coverage) — docs only

Review verdict at `b8dbb178`: §3.1 promised "every recording" from a snapshot that
the 0.85.1 sidecar builds from **one** storage directory, certified by `verify` and a
one-sample `drill`. Fixes on the branch (release notes and `CHANGELOG.md` only — no
generator, test, Rust or frontend change):

- §3.1 separates the *self-contained payload tree* from *complete library coverage*,
  states what `verify`/`drill` do and do not check (with the pinned line references),
  traces the two-location counterexample, and makes the procedure admissible only
  under **P1** (single, proven storage location for every retained recording),
  **P2** (an `*.enc` count screen that can only STOP) and **P3** (the drill's sample
  line). Mixed, historical or unknown layouts, or coverage that cannot be proven →
  **STOP**, pending a separately reviewed procedure that is not part of this release.
- §3.4 step 7 carries the same precondition; §3.3 and §3.6 no longer let
  "self-contained" read as "complete".

Proofs for this pass (receipts `30-`…`33-` in the audit): the generator's own suite
still exits 0 (18 tests); `node scripts/check-version-sync.mjs` exits 0;
`git diff --stat b8dbb178 -- . ':(exclude)docs' ':(exclude)CHANGELOG.md'` is empty,
so the Rust/frontend receipts above still bind and were not re-run; and `33-`
re-reads every pinned-base line reference quoted in §3 from `git show master:<path>`
(and the two 0.86.0 references from `git show HEAD:<path>`) and asserts the quoted
token is on that exact line. No live rollback, no PHI, no keychain, no install.

## 5. Release-split audit

`docs/release-0.86.0-split-audit.json` (generator `scripts/release-split-audit.py`) uses
`master` pinned to the release merge-parent **`82ddba7887d442fb0facd041e0b307f85c5f9d1c`**,
covers **244 files** differing from that base (108 modified, 136 added), and excludes itself
from its own digest list. Regenerated after PR #151 on `0d936860`; §4 receipts are retained
as historical observations of their original rounds, not fresh post-merge execution:

| Category | Files | Meaning |
|---|---|---|
| `stage17-18` | 170 | accepted work, no Stage-19 gating; includes the transcript-layout harness and markdown-it regression test |
| `stage19-dormant` | 41 | every changed line behind the feature: `#[cfg(feature = "synthetic-native")]` items, `cfg!` branches that are constant-false, modules declared under such a gate — directly or through any number of ancestors (the 15 `src-tauri/src/synthetic_native/*.rs` descendants: `lib.rs:37–38` → `synthetic_native.rs:3–16`, with `backup_qualification.rs` reached through the `#[path]` alias at `synthetic_native/backup.rs:3–4`) — the optional vendored dependency, the `.sb` profile and the two alternate Tauri configs |
| `shared` | 21 | accepted-work files that also carry gated statement-level probes/alternates (e.g. `src-tauri/src/lib.rs`, `state.rs`, `quit.rs`, `restart.rs`, `crates/backup/src/main.rs`) plus the five cargo manifests/lockfile |
| `release-meta` | 12 | version carriers (`package.json`, `tauri.conf.json`), `CHANGELOG.md`, this document, the audit generator and its regression tests, npm-managed `package-lock.json`, two changed CI/audit workflows, `README.md`, the security exception and its guard script |

Corrected after review (R3): the first audit at `bea11619` reported 178 / 26 / 21 / 5
because the generator looked for `mod X;` only in `mod.rs`/`lib.rs`/`main.rs` and only by
file stem, so every `.rs` descendant of the `synthetic_native.rs` + `synthetic_native/`
layout was labelled "not declared under a gated module". With ancestry resolved, those
15 files remain `stage19-dormant` with their declaration chain as evidence; the original
review totals were 163 accepted / 41 dormant / 21 shared / 6 release-meta. The post-merge
refresh adds no dormant files. Each dormant entry carries `gate`, `chain`
(`module → declared_at → declaration` up to the `lib.rs` attribute) and a review note.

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
- `package-lock.json`'s root and root-package versions are **`0.86.0`**, aligned by npm
  in `b4b2dfd6`; accepted as generated, never hand-edited. It is not a version carrier
  per `scripts/check-version-sync.mjs` / CI.
- The 13 `medical-*` library crates (`version.workspace`, 0.1.x) are deliberately **not**
  bumped: they version independently of the app (root `Cargo.toml` comment).

## 6. Commit layout on the branch

Accepted work lands first in subsystem chunks, then the dormant Stage-19 sources, then the
release commit (version carriers, `Cargo.lock`, notes, audit). Mixed files stay in their
subsystem chunk; their gated hunks are listed in the audit.

## 7. Gates that remain owner-side

Codie review of this branch · advisory clearance (`t_b5ff1304`) · install gate · release /
publication gate.

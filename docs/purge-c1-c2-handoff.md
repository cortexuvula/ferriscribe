# Stage08 C1 — Purge API transactional safety handoff

**Marker:** FERRISCRIBE-DB-SAFETY-STAGE08-C1-HANDOFF-20261106  
**Baseline:** 299f12889ce288b7ddfbc27b26da6fea732af832  
**Branch:** fix/db-lifecycle-safety-20261105  
**Candidate:** Uncommitted (full manifest below)  
**Task:** t_a2dbabc0  

## Implemented APIs (Stage08 C1)

All four public purge APIs now share ONE minimal transaction core that preserves each API's exact eligibility/ledger/manual-consent contract:

| API | Eligibility | Ledger | Return type | Changes |
|-----|-------------|--------|-------------|---------|
| `purge_soft_deleted` | Passed IDs, trashed, encryption NULL/0 | No | `Vec<Uuid>` | Now uses shared core with transactional chunks + durable intent |
| `purge_soft_deleted_with_ledger` | Same explicit-ID rules | Yes (purged IDs only) | `Vec<Uuid>` | Same |
| `purge_soft_deleted_older_than_with_ledger` | Same + strict local-Trash age cutoff rechecked in tx | Yes (purged IDs only) | `Vec<Uuid>` | Same |
| `purge_soft_deleted_older_than_with_ledger_outcome` | Same as age API | Yes | `SnapshotPurgeOutcome` | NEW: richer adapter returning current (id, path) pairs + cleanup_enqueued |
| `purge_soft_deleted_snapshot_with_ledger` | Exact `(UUID, deleted_at)` identity, all ages | Yes (purged IDs only) | `SnapshotPurgeOutcome` | Now shares `merge_cleanup_intent` with other APIs |

## C1 Guarantees

1. **Transactional chunks**: RAG `document_chunks` are deleted via `VectorsRepo::delete_by_document` IN the same transaction as the row DELETE — no post-commit warn-only deletion, no searchable leftover PHI.

2. **Durable precommit intent**: The CURRENT committed audio binding is read INSIDE the deletion transaction (never a stale listing's path) and merged into `pending_file_removals` BEFORE commit. Any queue read/parse/write failure rolls the COMPLETE purge back.

3. **Shared drain**: `drain_committed_cleanup_paths` is used by BOTH the automatic retention purge and the manual Purge Now path. The intent is ALWAYS durable before this runs.

4. **Ownership recheck**: Before every unlink (immediate or retry drain), the code re-checks that no surviving row references the path. A re-bound owner wins — the file survives.

5. **No-audio no-op**: An empty/absent audio binding produces no queue read or write, preserving the existing corrupt-queue immunity for no-audio rows.

6. **FTS consistency**: `purge_row_under_predicate` re-indexes the row into `recordings_fts` with current values before the hard DELETE, so the delete-trigger's 'delete' command matches indexed state (no SQLITE_CORRUPT).

7. **Same-process retry**: After a chunk/queue/commit fault, the same connection can be used for a successful retry — the transaction rollback leaves no poisoned state.

## C1 Path-Only Limitations (explicitly OPEN for C2)

These are NOT waived or claimed as closed:

- **No immutable intent identity**: The queue still uses `Vec<String>` of raw paths — no unique operation ID, generation, or file-object identity.
- **No ABA protection**: Same-path reuse (alias, symlink, hardlink, replacement inode) is NOT detected. A stale intent can delete a newer generation sharing the same path.
- **No check→unlink atomicity**: Ownership recheck and unlink are separate operations. A concurrent publisher can re-bind between check and unlink.
- **No generation-qualified ownership**: Ownership is checked by exact path string only, not by generation/file identity.
- **C2 MUST implement**: immutable intent with generation/object identity, shared immediate+retry drain using the reviewed C1 interface, and safe drain completion.

## Changed files

### Product code (modified)
- `crates/db/src/recordings.rs` — shared transaction core (`purge_soft_deleted_core`, `purge_row_under_predicate`, `merge_cleanup_intent`, `PurgeEligibility`), richer age outcome adapter (`purge_soft_deleted_older_than_with_ledger_outcome`), snapshot purge now shares `merge_cleanup_intent`
- `src-tauri/src/sweeps.rs` — `purge_tombstone_batch` now uses richer outcome and `drain_committed_cleanup_paths`; `purge_trash_snapshot` shares `drain_committed_cleanup_paths`; removed warn-only post-commit vector deletion and failed-unlink-only enqueue
- `crates/db/src/encryption.rs` — two clippy fixes (pre-existing D1 warnings)

### Test code (new/modified)
- `crates/db/tests/purge_db02_c1.rs` — 11 tests covering L1-L6: transactional chunks/intent, fault matrix (chunk failure, corrupt queue), current-binding capture, eligibility guards, age cutoff, durable-after-commit survival, duplicate idempotency
- `crates/db/tests/purge_db02_c1_outcome.rs` — 4 tests for the richer age outcome adapter (current pairs, prequeued intent, shared-path survivor exclusion, empty-intent no-queue-touch)

### Ownership test (test-only repair)
- `crates/db/src/ownership.rs` — `process_death_releases_lease` uses deterministic channels instead of timing sleeps (L7 correction). All 16 ownership tests pass.

## Gate results (final candidate, run 2026-11-06 ~03:00 MST; raw receipts under ops stage08/raw/finalgates/)

| Gate | Command | Result | Notes |
|------|---------|--------|-------|
| Full medical-db (lib + ALL integration) | `cargo test --offline --locked -p medical-db` | 349/349 EXIT 0 | includes 11 purge_db02_c1 + 4 outcome + 16 ownership |
| Full medical-backup | `cargo test --offline --locked -p medical-backup` | 175/175 EXIT 0 | lib 168 + main 7, unchanged vs Stage07 |
| Full app lib (default concurrency) | `cargo test --offline --locked -p rust-medical-assistant --lib` | 469/469 EXIT 0 | 1 pre-existing ignore (inherited) |
| fmt | `cargo fmt --all -- --check` | EXIT 0 | |
| clippy db | `cargo clippy --offline --locked -p medical-db --all-targets` | EXIT 0, 0 warnings | 2 inherited D1 (encryption.rs) fixed this stage; 4 transient `bool_comparison` warnings in the new test file fixed before freeze |
| clippy app lib | `cargo clippy --offline --locked -p rust-medical-assistant --lib` | EXIT 0, 0 warnings in workspace crates | 1 inherited cargo future-incompat notice for dependency `block v0.1.6` (not our code) |
| Frontend | no frontend file in C1 delta | equality carry | full delta vs Stage07 = 6 backend Rust files + 3 new non-frontend files; Stage07 Vitest 1263/0 + svelte-check 0/0 carry explicitly |

## L1 baseline / L8 causal evidence (disposable executions; live candidate untouched)

- **L1 baseline RED on SEALED Stage07** (ops `stage08/raw/l1-baseline/`, sealed tree byte-exact 1350/1350 vs fc9d634b…): the three L1 tests fail at their specific defect assertions — `first_three_apis…` RED "RAG chunks deleted in the same transaction", `chunk_failure…` RED "chunk failure must fail the whole purge" (baseline purge SUCCEEDS despite the injected chunk fault), `corrupt_queue…` RED "required durable intent must fail the whole purge on a corrupt queue". TRUE exit 101, 3/3 selected. Same tests GREEN in the candidate's 349/0.
- **L8 three class-causal controls** (ops `stage08/l8-controls/`, APFS-clone disposable, fail-closed runner): (1) drop transactional chunks → RED at "RAG chunks deleted in the same transaction"; (2) drop precommit durable intent → RED at "durable intent survived the restart"; (3) stale-listing path authority reintroduced at the REAL `purge_tombstone_batch` caller → RED at "CURRENT binding wins: the stale listing's file is NEVER touched". Each: exit 101 + exactly 1 selected + expected assertion reached; exact-byte restore + fresh mtime; restored GREEN exit 0; live source byte-equal pre/post.

## Remaining open gates (from whole-plan)

- C2: immutable intent + generation/object identity + safe drains (NEXT)
- D2: family maintenance/restore
- E1/E2: edit identity and draft store
- F2: durability, cross-platform, integration
- Native app execution (build-only until Codie qualification)
- Sealed UI Consultant recheck
- Full synthetic end-to-end

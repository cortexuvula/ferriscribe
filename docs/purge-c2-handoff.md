# Stage10 C2 — Immutable cleanup intents & object/generation-safe drains: handoff

**Marker:** FERRISCRIBE-DB-SAFETY-STAGE10-C2-20261106
**Baseline (Stage09 approved):** 299f12889ce288b7ddfbc27b26da6fea732af832 (manifest 252bfbc8…)
**Branch:** fix/db-lifecycle-safety-20261105 — uncommitted candidate (see ops freeze manifests)
**Task:** t_31f7eaf8 · Written authority reconciliation for the authorized-evidence
route: `…/ops/ferriscribe-db-safety-20261105/stage10/authorized-evidence-reconciliation.md`

## 1. What C2 delivers

ONE intent-qualified cleanup protocol replaces the Stage09 path-only destructive
loops. Every purge caller — automatic retention (`purge_tombstone_batch`), manual
"Purge Now" (`purge_trash_snapshot`), and the boot/tick retry
(`pending_file_removals_sweep`) — commits immutable, individually-identified
cleanup intents in the purge transaction and drains them through the SAME guarded
implementation (`src-tauri/src/cleanup_drain.rs`). Ownership through ACTUAL
removal: qualified object identity, exact-intent conditional acknowledgment, no
path-wide effects, no permanent universal refusal for healthy work.

## 2. Actual compiled APIs (as built, not imagined)

### Queue codec (`crates/db/src/cleanup_intent.rs`)

- Same encrypted `sync_state` key `pending_file_removals`; new canonical JSON
  `{"version": 2, "intents": [...]}`. Additive strict v2 decode; legacy valid
  path-arrays decode STRICTLY as unbound intents with stable
  `legacy-sha256:<sha256(path-utf8)>` ids; missing/NULL = empty; malformed root/
  elements/unsupported version/duplicate conflicting ids/invalid proof → bounded
  PHI-safe error, exact bytes preserved. Reader never writes, never mints ids.
- `CleanupIntent { intent_id, recording_id: Option<Uuid>, path, generation:
  Option<String>, target: CleanupTarget, authorized_evidence: Option<AuthorizedEvidence> }`.
- `CleanupTarget` tagged proof:
  - `unbound` — NO destructive authority (with the one evidence-delegated
    exception in §4, forward-minted by the purge tx only);
  - `missing { canonical_parent, entry_name }` — settles only while that exact
    locator stays absent;
  - `file { canonical_parent, entry_name, platform: unix|windows, volume_id,
    file_id, content_sha256 (64 lowerhex), content_len, crypto_kind:
    finalizedAead|legacyPlaintext }` — full object+byte proof.
- `intent_id = intent:<uuid4>` (minted) / `legacy-sha256:<64hex>` (legacy decode
  only). `merge_intents` dedups equivalent obligations; RMW helpers
  (`get_/set_/update_pending_file_removals`) are serialized and typed end-to-end.

### Purge-side capture (`crates/db/src/recordings.rs`, shared body)

All four public purge APIs (`purge_soft_deleted`, `…_with_ledger`,
`…_older_than_with_ledger[_outcome]`, `purge_soft_deleted_snapshot_with_ledger`,
plus the three UUID wrapper forms) share one transaction core: guarded FTS →
row DELETE → chunks → purge_state → ledger → `merge_cleanup_intent` before COMMIT.
The CURRENT B binding (path + generation) is read BEFORE the destructive cascade;
a prepared qualified proof is revalidated against the CURRENT row path +
generation + eligibility inside the tx before it is bound to the immutable intent
(stale proof ⇒ plain unbound). DB-only wrappers without a qualified proof enqueue
explicit UNBOUND intents (no filesystem/keychain IO). When the B row is FINALIZED
with verified evidence, `AuthorizedEvidence { content_sha256, content_len,
crypto_kind }` is captured from the row pre-cascade — see §4.

### Preflight (`src-tauri/src/cleanup_drain.rs::qualify_cleanup_proofs`)

While holding the artifact Mutation guard, OUTSIDE any DB write tx, each CURRENT
candidate is qualified: absent → `missing` locator; full-AEAD-authenticated
ciphertext → `finalizedAead` file proof (FE1 magic alone NEVER qualifies);
plaintext → `legacyPlaintext` file proof; symlink/unverifiable/unreadable → no
proof (the purge enqueues an unbound intent — honest, no false completion).

### Drain (`drain_cleanup_intents`)

Per intent: acquire exclusive Mutation guard (busy ⇒ pending, never blocking);
re-read the durable queue (exact id, not path); re-check ownership (surviving
ACTIVE or TRASHED row by exact binding or canonical alias wins); qualify by kind
(pinned-parent/no-follow open, OS volume/file ids, streaming sha-256, byte
classification, generation supersession among queued destructive intents);
refuse BEFORE destructive IO on any mismatch; destroy through the pinned parent
(shred only single-link plaintext — never shared bytes; AEAD unlink); ack exactly
this `intent_id` via serialized RMW (`BEGIN IMMEDIATE` before read, outside any
open purge tx). Unlink failure leaves the exact intent; ack write/commit failure
leaves the exact intent retryable; retry revalidates fresh owner/object/generation.
Deterministic batch order: file proofs → missing → unbound.

### Outcome surfacing

`TrashPurgeOutcome { purged, protected, changed, cleanup_pending, cleanup_blocked }`
— `cleanup_pending` is true for ANY unresolved committed intent (pending OR
blocked); `cleanup_blocked` is the honest "not expected to complete
automatically" bounded category (no paths/PHI/error payloads), wired through DTO →
TypeScript (`cleanupBlocked?: boolean`) → TrashPanel announcement with a real
component test. Public counts remain actual rows deleted vs THIS invocation's
outstanding distinct obligations.

## 3. Legacy vs modern — no retroactive blessing

- Valid legacy arrays decode to UNBOUND intents, stable ids, dedup-only
  equivalence. A PRESENT legacy target is HELD: durable, visible, honestly
  blocked — never destroyed, never promoted by reading today's file.
  Demonstrably ABSENT (under the guard) settles that exact obligation.
- No code path blesses a historical entry with today's object identity. The only
  forward-minted destructive authority on an unbound intent is §4's purge-tx
  evidence, which legacy ids structurally cannot carry.

## 4. Authorized-evidence delegation (busy-preflight purges)

When the guarded preflight cannot qualify (guard busy — e.g. a live capture
window), the purge transaction captures the B row's FINALIZED verified
ciphertext sha/len into `authorized_evidence` (strict v2 field, unbound kind
only) in the SAME transaction that deletes the row. The retry drain, under the
guard and after the surviving-owner recheck, may destroy today's file ONLY if its
classification, hash and length match the authorized bytes exactly; any
difference refuses before IO. Publication-generation authority on this route is
carried by (1) the surviving-owner recheck, (2) queue supersession by generation
among DESTRUCTIVE intents — file/missing targets AND evidence-bearing unbound
intents, on both sides (Codie R1 C1 repair); plain unbound intents never destroy
and participate on neither side — (3) purge-time revalidation — never by byte-hash
equality (hash ≠ generation). Full written reconciliation + discriminating-test
index: `stage10/authorized-evidence-reconciliation.md`. PENDING/missing B evidence
⇒ plain unbound; stale qualified proofs ⇒ refused to unbound.

## 5. Identity, alias, symlink, hardlink, replacement, ABA semantics

- Ownership is object-safe, not string-count-safe: exact binding OR canonical
  alias sweep over same-basename rows (lexical `/tmp` vs `/private/tmp`,
  `dir/../dir` aliases cannot dodge).
- Symlinks are never followed or destructively opened (pinned-parent, no-follow,
  O_NOFOLLOW-class open); the target always survives.
- Hardlinked/shared plaintext objects (link count > 1) are never shredded —
  blocked with reason; ordinary single-link supported paths work.
- Replacement inode or changed bytes ⇒ identity/content mismatch ⇒ refused,
  replacement preserved, intent visible-blocked.
- Same path + same bytes + NEW publication generation is a DIFFERENT authority:
  an older intent (typed OR evidence-bearing unbound) is superseded (blocked)
  while the newer obligation holds the path — for every pairing
  file↔file/evidence↔file/file↔evidence/evidence↔evidence; completing any intent
  acks ONLY its exact id (no path-wide retain); the superseded older intent later
  settles by observed absence once the newer authority has acted (no permanent
  hold).
- Same-content in-place republish under a new generation leaves a surviving row
  binding ⇒ owner check blocks older intents.

## 6. Lock order & concurrency

Order: source role → optional job lock → artifact guard (Capture shared /
Mutation exclusive flock) → SHORT DB tx. No guard acquisition inside a tx, no
nested reacquire, no DB write transaction held across filesystem IO/network/shred
(acks use their own short serialized RMW). AppOwner excludes BackupReader.
Independent connections may enqueue distinct AND same-path/different-generation
intents without lost updates; exact conditional ack from any connection removes
only its id.

## 7. Production publisher inventory (all guard participants)

Every production binding/replacement/finalize/cleanup publisher takes the same
artifact guard (Mutation), so the check→unlink window is closed against all
cooperating writers:

| Publisher | Site | Guard |
| --- | --- | --- |
| cleanup drain + audio sweeps shred paths | `src-tauri/src/sweeps.rs` | Mutation |
| cleanup drain | `src-tauri/src/cleanup_drain.rs` | Mutation |
| import publication (`import_audio_file_inner`) | `src-tauri/src/commands/recordings.rs` | Mutation |
| stop-path in-place encryption/replacement (`encrypt_stopped_recording`), audio mutation | `src-tauri/src/commands/audio.rs` | Mutation |
| transcription artifact writes | `src-tauri/src/commands/transcription/inner.rs` | Mutation |
| sync download/relocation publishers | `src-tauri/src/commands/content_sync.rs` | Mutation |
| shared-vocabulary audio fetch/save | `src-tauri/src/sharing_vocab_api/audio.rs` | Mutation |
| backup capture (reader side) | `crates/backup/src/snapshot.rs` | Capture (shared) |
| `AudioArtifactsRepo` reserve/publish/finalize/fail/cancel/cleanup | `crates/db/src/audio_artifacts.rs` | DB-only, under caller's guard |

## 8. Threat limits (honest)

Ordinary check-then-path-unlink is NOT globally atomic; the pinned-parent +
guard strategy protects against cooperating FerriScribe writers, NOT hostile,
old, or foreign writers. Advisory locks exclude cooperating writers only. On
unsupported/ambiguous file/FS paths the drain refuses BEFORE destructive IO and
preserves recoverable bytes; it never claims universal foreign-writer protection
and never runs broad filesystem scans. Simulated crash windows in tests are
labeled as such (no power-loss claims). Windows file ids are represented
honestly (`platform: windows` proofs block on this unix build — no fake inodes).

## 9. Operator recovery notes

- A blocked intent (surviving owner / identity conflict / replacement /
  unbound-present) is VISIBLE in the queue and counted in `cleanupBlocked`;
  resolve the underlying condition (e.g. let the rebound owner's own lifecycle
  purge it) — never delete queue rows by hand to "clear" it.
- Pending intents (busy/IO) drain automatically at boot/tick or the next purge.
- A corrupt queue fails closed: untouched, no data loss; restore the DB from
  backup rather than hand-editing `sync_state`.
- Old binaries must NOT be assumed safe with a v2 typed queue: only builds with
  this drain understand v2 intents.

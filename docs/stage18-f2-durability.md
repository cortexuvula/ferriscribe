# Stage18 F2 durability and diagnostic contract

## Policy API — explicit, not a live preference

`medical_db::durability::DurabilityPolicy::{WalNormal, WalFull}` decodes only
`wal_normal` / `wal_full`. Call
`medical_db::pool::create_pool_with_durability(&path, Some(synthetic_or_authorized_key), policy)`.
The existing `pool::create_pool` and `Database::open` remain **WAL/NORMAL**.
No environment switch, persisted setting, startup wiring, IPC command, telemetry
exporter or UI preference is added. Owner latency/default selection is **PENDING**.
Stage19 may consume the explicit API only within its independently authorized scope.

The real SQLCipher key is applied before journal access on each physical manager
connection. The manager installs WAL, foreign_keys=ON, busy_timeout=5000 and the
requested synchronous value (NORMAL=1 / FULL=2). Replacements use the same captured
policy, not a checkout-only setting. Eight simultaneous physical connections,
reopened stores and an actual r2d2 retirement/replacement witness qualify this
contract. The replacement test changes only retirement detection, delegating every
physical open to the exact production manager factory. In-memory uses a single
connection and journal_mode=memory; it is NOT a WAL durability measurement.

Acknowledged here means SQLite transaction commit returned successfully.
The one-target workload includes a recording update, required identity/revision
work and its immutable receipt in one IMMEDIATE transaction. This is not a count
of just one physical SQLite row/page. The ten-row workload updates nine recording
metadata objects and inserts one encrypted generated draft, exactly ten logical
rows per commit. Cleanup/outbox appends one encoded immutable obligation to the
existing durable queue inside an IMMEDIATE transaction; it neither unlinks files
nor substitutes a completed purge integration claim. Two competing writer threads
update the same target through the receipt transaction (20 sequential warmups,
then 50 measured commits each, synchronized start). Tests use default concurrency;
only that workload creates explicit contention.

Each of 24 independent workload fixtures runs 20 warmup commits then 100 measured
commits. All measured nanosecond samples, warmup samples, PRAGMA reads, repeat
indices and refusal/error counts are retained. Percentiles use nearest rank.
Fixture values/operation UUIDs are fixed-seed; repository-generated incarnation
and draft UUIDs remain random identifiers with equivalent semantics. SQLCipher
version and encrypted-header/no-key/wrong-key controls establish actual encryption.
Actual source capture + extraction + exhaustive schema25 verification + full draft
body readback run once per writer policy. Reader-only roles are not switched to
WAL/FULL and do not acknowledge new clinical writes. Disposable restored-tree
verification keeps its existing noninitializing connection behavior; legacy
restore/migration writers retain their existing default behavior, not a newly
selected FULL policy. Source-role/maintenance/artifact ownership is unchanged.

WAL/NORMAL commits, coordinated save acknowledgments, process-crash recovery,
power-loss durability and faulty-hardware survival are **different claims**.
WAL/FULL requests SQLite's stronger commit sync behavior; these filesystem timings
are NOT power-loss experiments, fsync/F_FULLFSYNC hardware qualification, an
exhaustive crash matrix or a guarantee against failed controllers/storage. No
acceptable-latency threshold was supplied; measured overhead does not approve one.

## Safe projections, not wholesale logging sanitization

`medical_db::diagnostics::DiagnosticRecord` has exactly `category` (closed enum)
and `count: u64`. Unknown fields/labels, strings in count and overflow decode
refuse. Aggregation is category-ordered and saturates explicitly at u64::MAX.
No text/identifier/path/key/error-chain/model/provider fields can be supplied.
`DiagnosticRecord::report()` emits an explicit-root event (`parent: None`) through
the existing subscriber. The NEW diagnostic line must not inherit enclosing span
identifiers, text, paths, SQL, keys, error chains or provider/model labels. This
local emission boundary neither disables legacy context nor reconfigures logging.
`src-tauri/tests/diagnostic_output_f2.rs` qualifies all seven categories through
both production console/file formatter shapes, without a span and under nested
synthetic SOAP instrumentation. Legacy events before and after keep their span
fields as positive controls. These are library/output-boundary tests, not native
Tauri/full-application qualification.

- `IncompleteBackup`: coverage for the declared scope; DEVICE counts missing +
  unknown, LIBRARY additionally remote/pending/reservations. Honest DB_ONLY
  limited capture is not mislabelled as a failed DEVICE capture.
- `UnreadableHistory`: actual current-version inspection failure, not a fresh
  absent schema and not an inference that every migration error is unreadable.
  `current_version_diagnosed` carries a separate legacy source error;
  **only its diagnostic field** is a safe machine payload. Existing
  `current_version` unwraps the same legacy error, preserving refusal semantics.
- `CheckpointRefused`: real checkpoint row busy/noncomplete, count one refused
  checkpoint (not frames). Sidecar-unlink/open failures are not conflated with it.
- `PendingCleanup`: actual drain pending + blocked obligations, not resolved work.
- `EditBarrierRefused`: unresolved flush counts, minimum one for authentication
  refusal even when protected operation-key buckets are intentionally empty.
- `ProducerConflict`: actual durable retained-draft outcome, count one.
- `PreservationFailed`: actual failed preservation outcome, count one. Complete
  retry-memory ownership and exit refusal remain in the existing coordinator.

Only the projection is safe. Existing source errors, status structures, returned
recovery copy and legacy tracing may contain raw paths/IDs/error strings. In
particular migration history mismatch names, encryption error chains, cleanup
`error=%e`, and generation legacy IDs/error logging are not certified safe by this
change. No new sink is installed. Never serialize/debug the surrounding legacy
container as diagnostics. Tests bind projections to actual synthetic branch
outcomes, exact two-key serialization and retained recovery/refusal semantics.

## Recovery and release holds

Schema remains25. Do not run installed v0.85.1 against an upgraded schema25 store.
Rollback requires the matching application/sidecar version and a verified matched
backup, with **complete DB family plus required audio**, not DB-only replacement
or reuse of an older binary on a newer store. Database-only rollback cannot
recover already removed audio. No installed app, clinical data, real Keychain,
preferences, provider inference, native platform launch, installation, git
publication or release is authorized by this document. Stage18 technical review,
terminal acceptance, Stage19 native/integrated qualification, Stage20 final gates
and FINALOWNER_INSTALL_AND_RELEASE_GATE are distinct and remain separately gated.

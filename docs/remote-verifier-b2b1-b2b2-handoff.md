# Stage06 B2b1 → B2b2 handoff: verifier API surface and consumption notes

Scope: B2b1 delivered the independent one-shot target-copy verifier
(`crates/backup/src/verifier.rs`, `crates/backup/src/bin/verifier.rs`),
the private exact-retry journal, the additive VERIFIER-only candidate
discovery route, the secure checked transport (raw + qualified), the
fail-closed synthetic launcher (`crates/backup/src/launcher.rs`) and the
provisioning runbook (`docs/runbooks/verifier-offline-provisioning.md`).
This file is the consumption contract for B2b2 (app/sidecar source-job →
remote positive, current-status/IPC/UI, the FOUR known Stage04 rendered
findings). The Stage05→B2b handoff (`docs/remote-retention-b2a-b2b-handoff.md`)
remains in force; nothing there is retracted.

## 1. Wire surface added by B2b1 (additive, VERIFIER-only)

- `GET /v1/retention/candidates` — **verifier token only** (unauthenticated 401,
  valid append credential 403, GENUINE admin credential 403 — valid
  credential, wrong role; a wrong admin-format token is 401 — verifier
  200; `j3`). Response binds
  `target_id`, `recovery_domain`, `key_epoch`, `verifier_epoch` and lists
  eligible queued points (scope-filtered: DB_ONLY can never appear;
  context-less legacy commits are never candidates). The verifier refuses
  the whole run at `Discovery` if the response identity does not match
  its protected config.
- `GET /v1/snapshots/{id}/blobs.idx` — committed snapshot index read
  (verifier/append roles), used by the literal target pull.

No source-role (append/admin) capability changed; the source job's
temporary Agent BEFORE-upload hold in `job.rs` is **retained** and is
B2b2's to resolve.

## 2. Verifier one-shot semantics (what B2b2 can schedule/display)

Pipeline per candidate: capabilities identity check → discovery →
challenge (pins candidate + existing anchor; target revalidates the
stored envelope against its committed digest at challenge time) →
literal checked target pull into a private staging root → target-bound
envelope digest RECOMPUTED on the private copy (catches a pull channel
serving divergent bytes even when the challenge validated the true
store) → exhaustive drill on the private copy (`drill::run_drill`
core, `KeyInstall::Skip`, zero key-store access) → fixed-struct
evidence persisted BEFORE submit → submit (verifier token) → CURRENT
anchor readback with exact snapshot/envelope/commitseq/evidence/coverage
binding.

- Exit 0: `Completed`, `CompletedNoWork`, benign `Superseded`.
- Nonzero: any refused/failed candidate. `Busy` (exit 3) when another
  invocation owns the state dir.
- Lost-ACK: pinned journal resumes by EXACT original request (same
  process and after agent+verifier restart); never a second anchor bump.
- Corrupt/torn/future/foreign-identity journal: `Refused` at `Journal`,
  bytes preserved.
- The verifier never uses admin credentials, never unpins by timeout,
  never prunes others' pins; a failed drill cancels its OWN challenge.

## 3. Stable enums/schemas B2b2 may render

- `RunStatus`: `Completed | CompletedNoWork | CompletedWithFailures |
  Failed | Busy` (PHI-free JSON summary + numeric counts).
- `Stage`: `Capabilities | Config | Discovery | Challenge | Transfer |
  Envelope | Drill | Journal | Evidence | Submit | Ack | Readback`.
- `CandidateStatus`: `Current | Superseded | Refused | Failed`.
- Evidence file (fixed schema v1) under `state_dir/evidence/`:
  `<snapshot_id>-<evidence_sha256>.json`, canonical bytes; digest binds
  the exact persisted bytes; `coverage` = the actual verified
  CoverageSummary; `drill_counts` = actual full-read/auth counts.
- `--snapshot-id <UUID>` narrows a run to one eligible point (or an
  existing terminal journal for that point).

## 4. Status/IPC integration notes for B2b2

> **CORRECTED in Stage07 B2b2 (supersedes the original §4 opening).**
> The original text suggested the SOURCE sidecar should schedule the
> verifier or call its library entrypoints. That suggestion is WITHDRAWN
> and was never implemented: the source app/sidecar holds ONLY its append
> credential and its own clinical/wrapping keys. It NEVER receives the
> verifier/admin/target-state secret, NEVER accesses verifier state, and
> NEVER launches, schedules or invokes the privileged verifier (the
> Stage07 brief explicitly supersedes this section). The verifier is
> separately provisioned and invoked by its own independent operator/
> authority (see `docs/runbooks/verifier-offline-provisioning.md` and the
> confined runbook §4a procedure); the synthetic test harness may
> coordinate distinct source/target/verifier roles, but production
> source code has no verifier-call path at all. What the SOURCE does is
> a bounded CURRENT-anchor readback over its append credential
> (`medical_backup::source_remote::read_current`) — an observation of
> the independent verifier's promotion, never a wait, spawn or challenge.

- The verifier binary is finite/one-shot. It is run by its INDEPENDENT
  operator (never by the source sidecar); the source consumes no
  verifier summary directly — its readback observes the target's
  durable CURRENT anchor instead.
- `anchors` readback (existing `GET /v1/retention/anchors`) is the
  authoritative "current protection" signal for UI; a historical anchor
  with a newer successor is SUPERSEDED, never "current" and never an
  error.
- The four known Stage04 rendered findings and the future-timestamp UI
  gap are addressed in Stage07 B2b2 (unit/component level); the sealed
  rendered UI Consultant recheck remains a separate later gate.

## 5. Verification evidence for this surface

`verifier_tests` j1 (positive e2e incl. restore-with-source-removed and
zero-key-store sentinel), j2/j2b (negative copy/drill/envelope refusals
+ same-process recovery), j3 (route/identity matrix), j4 (journal
fault/restart matrix + foreign-identity refusal), j5 (real concurrency:
state-dir owner, source commits between challenge and qualify, stale
generation no-regression), j6 (REAL TLS positive + redirect/credential
refusals), j7 (protected config/secrets + narrow self-sandbox with
external synthetic sentinels); `launcher` tests (3). Five J9 causal
mutation controls prove each defense layer is load-bearing
(`stage06/evidence/j9/SUMMARY.md`, ops root).

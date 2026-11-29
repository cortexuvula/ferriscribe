# Stage05 B2a → B2b handoff: key-free remote qualification/anchor engine

Marker: FERRISCRIBE-DB-SAFETY-STAGE05-20261105 (B2a, uncommitted on
`fix/db-lifecycle-safety-20261105` @ `299f1288`). This file records the concrete
implemented API surface so B2b (terminal `t_04fbdf48`) can build the protected
one-shot verifier worker, provisioning, source-job positive, status/IPC/UI and
production transport against it without re-deriving decisions. Terminal-selected
contract in `ops/ferriscribe-db-safety-20261105/stage05-brief.md` prevails on any
conflict; this document describes what was actually built.

## What B2a implements (WORKING, tested)

`medical_backup::remote_retention` — key-free target-side durable
qualification/challenge/promotion/retention/GC state machine:

- **Config** — `AgentQualificationConfig` (strict JSON v1: `version`,
  `target_id`, `recovery_domain`, `key_epoch`, `state_key_hex`, `verifier_id`,
  `verifier_epoch`, `verifier_token`, `allowed_scopes`). Loaded only when
  `FERRISCRIBE_BACKUP_QUALIFICATION_CONFIG` (see `QUALIFICATION_CONFIG_ENV`)
  names an existing protected file (`load_from_path` / `load_from_env`); in-test
  constructors validate the same semantics. `reject_duplicate_keys` enforces
  strict-JSON duplicate refusal. Non-Unix file-backed config protection refuses
  (`r9_non_unix_remote_state_write_refuses` documents the refusal branch).
- **Root identity/lifetime** — `acquire_lifetime_owner(root)` → `RemoteRootOwner`
  (`AGENT_LIFETIME_LOCK` = `.ferriscribe-agent.lock`), canonical-root
  revalidation, explicit `unlock()`; second owner gets typed `Busy`. Marker
  `REMOTE_MANAGED_MARKER`, state file `REMOTE_STATE_FILE`, state authenticated
  with HMAC-SHA256 over literal `FBREMOTE-STATE1` (`remote_state_tag`, pub(crate)
  for test fixtures). `Env::shutdown()` is the awaited pre-close path; `Drop` is
  abort+bounded-poll fallback only.
- **Envelope** — `remote_envelope_digest` over literal `FBREMOTEENVELOPE1`,
  target/domain/keyepoch/snapshot/protocol bindings, literal receipt/manifest/
  index bytes and sorted unique blob refs. Never ranks by uploader `created_at`.
- **State** — `RemoteRetentionState` (anchors ≤1 per DEVICE/LIBRARY scope,
  outstanding challenges ≤ `MAX_OUTSTANDING_CHALLENGES` = 64, committed envelope
  records, consumed acks (persisting the FULL original request bindings —
  pre-bump `expected_anchor_generation`, `evidence_sha256`, `coverage`,
  `check_policy_version` — so lost-ACK replays are classified against what
  was actually consumed), checked u64 sequences and
  generations; `validate`/`check_bounds` refuse mixed/false anchors).
- **Engine** — `RemoteEngine::new` (holds owner + engine config),
  `capabilities()`, `anchors()`, `record_qualified_commit_locked` (TRANSPORT_
  COMMITTED_UNQUALIFIED publish, envelope/reference durability BEFORE ack, never
  prunes), challenge create/qualify/cancel under one store guard with atomic
  anchor+ack persist before any prune, generation/commit-sequence monotonicity,
  verifier-epoch adoption rules, managed prune with full survivor-index
  validation (malformed index ⇒ whole refusal, no silent skip) and GC deferral
  while any admitted incoming upload exists.
- **Wire (public routes, snake_case JSON)** — registered by
  `agent::router(cfg) -> BackupResult<Router>`:
  - `GET  /v1/retention/capabilities` (append/verifier/admin read)
  - `POST /v1/retention/challenges` (verifier only)
  - `POST /v1/retention/qualify` (verifier only; idempotent lost-ACK replay —
    exactness binds the FULL original request including the PRE-bump
    `expected_anchor_generation`, `evidence_sha256`, `coverage`, and
    `check_policy_version` persisted in the consumed ack; the retry
    re-returns the same generation/timestamp/commitseq with `pruned: []`
    because pruning happened once at first consumption; any conflicting
    replay 409s)
  - `GET  /v1/retention/anchors` (all three read roles)
  - `POST /v1/retention/challenges/{challenge_id}/cancel` (owning verifier/admin)
  - Role checks run BEFORE body JSON parse (403 regardless of body bytes);
    forged `verifier_id`/role in a body never overrides bearer scope.
- **Client** — `RemoteRetentionClient::{production, loopback_test}` with
  `TransportPolicy` (production requires HTTPS-grade endpoint policy; loopback
  is an explicit test-only seam), typed methods `capabilities`,
  `create_challenge`, `qualify`, `anchors`, `cancel_challenge`.
  `BackupClient::discover_capabilities` + `push_snapshot_qualified` (v4 commit
  with `QualificationContext {protocol_version,target_id,recovery_domain,
  key_epoch}`) implement discover-before-qualified-upload.
- **AgentConfig** gained `qualification: Option<AgentQualificationConfig>`;
  `None` ⇒ explicit `CONSERVATIVE_NO_PRUNE` protocol-0 mode (never auto-prunes).
  Old v2/v3 clients remain readable legacy/unqualified and never auto-promote.

## What B2b must build (NOT done in B2a)

1. Separately protected one-shot verifier worker that actually pulls the target
   copy and runs the exhaustive drill/restore before attesting
   (`evidence_sha256` binds real drill evidence; B2a test submissions are
   transport/state-machine fixtures only, never treated as independent
   verification).
2. Offline admin provisioning of the qualification config + verifier identity
   under protected identity; source-job → remote-positive path, current-root
   status/IPC/UI, authenticated production transport policy (TLS terminator on
   loopback; refuse unprotected non-loopback bind), native/isolation positives.
3. Remove the `job.rs` Agent BEFORE-upload/commit hold only once the independent
   verifier can actually drive qualification. The hold is intentionally kept
   unfinal in B2a.
4. Correct the Stage04-carried future-timestamp status/UI gap (retained
   deliberately through B2a; UI Consultant findings pending).
5. Carried hardening notes from the B2a review (non-blocking, recorded for
   B2b): `put_blob`'s `has_admitted_incoming()` admission check runs outside
   the op guard — residual races are fail-closed (commit-time envelope
   validation refuses on missing blobs; fresh blobs are never aged), but B2b's
   transport work should bring it under the guard. `cancel_challenge`'s
   `by_admin` is engine-ignored (authorization fully at the router); revisit
   for multi-principal B2b. `create_challenge_locked`/`qualify_locked` still
   contain a misleading non-acquiring `let _guard = self.op_guard();` no-op
   (all callers hold the real guard; the guard-parameter pattern of
   `record_qualified_commit_locked` is the safe form to adopt).

## Status vocabulary (exact strings)

`STATUS_TRANSPORT_COMMITTED_UNQUALIFIED`, `MODE_QUALIFIED_V1`,
`MODE_CONSERVATIVE_NO_PRUNE`, `PROTOCOL_VERSION`/`CHECK_POLICY_VERSION` = 1.

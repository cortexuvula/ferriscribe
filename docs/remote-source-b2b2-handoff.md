# Remote source job — Stage07 B2b2 handoff

Marker FERRISCRIBE-DB-SAFETY-STAGE07-20261106. This document describes
the SOURCE-side remote backup path as implemented in Stage07 B2b2: the
real source job → checked remote transport → independent target
qualification → bounded CURRENT readback, plus the status/IPC/UI
contract. It is the source-side counterpart of
`docs/remote-verifier-b2b1-b2b2-handoff.md` (verifier) and
`docs/remote-retention-b2a-b2b-handoff.md` (target).

## 1. Privilege boundary (fixed, not negotiable)

- The source app/sidecar holds ONLY its append credential and its own
  clinical/wrapping keys. It NEVER receives the verifier/admin/
  target-state secret, NEVER accesses verifier state, and NEVER
  launches, schedules or invokes the privileged verifier.
- The source NEVER POSTs to `/qualify`, `/challenges`, or any other
  verifier-only route (proven by real 403s in
  `job::tests::k7_wrong_ca_wrong_host_insecure_and_zero_privileged_routes`
  and the K1 zero-privilege leg).
- Remote pruning is performed ONLY by the target's verifier upon
  promotion. The source performs bounded readback
  (`source_remote::read_current`), never a prune.
- A synthetic TEST harness may coordinate distinct source/target/
  verifier roles (e.g. `k1_run_independent_verifier`); production
  source code has no verifier-call path at all.

## 2. Shared validation module

`medical_backup::source_remote` is the ONE implementation of source
qualification validation and current-anchor readback, consumed by
`job.rs`, the CLI (`main.rs`) and the app commands
(`src-tauri/src/commands/backup.rs`):

- `validate_against_local(expect, configured_url, wrapping_key)` —
  the imported qualification must match the configured target URL and
  the actual local wrapping-key recovery domain BEFORE any upload.
- `preflight_capabilities(caps, expect)` — live target capabilities
  must agree on protocol v1, QUALIFIED_V1 mode, target identity
  (target_id/domain/key_epoch), verifier epoch and allowed scope
  before any new remote blob/commit. No trust-on-first-use from
  capabilities.
- `read_current(client, expect)` — bounded CURRENT-anchor readback
  returning `CurrentRead`:
  `Current(Box<RemoteCurrentFacts>) | NoAnchor | Unavailable(msg) |
  Unqualified(msg)`. Unreachable/invalid reads are NEVER cached green.
- `classify_candidate` — pending candidate vs current vs superseded.

## 3. Source job flow (job.rs, Agent target)

1. Validate expectations + keys/domain, build the checked transport
   (`https://` only; optional admin-pinned trust root via
   `qualified_production_with_trust_root`; redirects disabled).
2. Exhaustive REAL source drill on a private staged copy before push —
   a source that cannot be restored must not commit anywhere.
3. LOCAL durable commit under the store guard, then qualified upload
   (`push_snapshot_qualified`) with `QualificationContext`. The
   returned ACK (`TRANSPORT_COMMITTED_UNQUALIFIED`) is upload
   acceptance ONLY: its identity is validated and durable pending
   candidate facts + local recoverable copy are retained.
4. Bounded CURRENT readback. A run may legitimately finish
   `awaitingVerification` — CLI exit 0 then means "queued upload",
   never "backup verified".
5. Local retention is DEFERRED until an independent promotion is
   observed; at KEEP_N=1 a pending successor cannot evict the local
   lastgood (`job::tests::k1_*` run-2 assertions, causal control K9-e).

### Fault semantics (K2/K3 fixture legs, real fault-injecting TLS proxy)

- **Lost commit ACK** (`k3_source_commit_lost_ack_…`): the target
  commits durably but the ACK is swallowed → the run FAILS honestly,
  no pending/verified facts are recorded, the local lastgood survives,
  and an exact same-state replay returns the EXISTING durable commit
  (no second bump; the target's commit route is idempotent on exact
  retry). Restart reconciliation recovers current from the live
  target.
- **Partial upload** (`k2_partial_upload_…`): a truncated upload body
  leaves NOTHING committed (verifier no-work pass proves zero
  candidates); a clean retry commits as #1 with all blobs new.

## 4. Status / IPC contract

- `BackupRunStatus` persists optional remote candidate facts
  (`target_id, recovery_domain, key_epoch, verifier_epoch, scope,
  snapshot_id, envelope_sha256, commit_sequence`) and
  `last_attempt_outcome`. Old absent fields remain unqualified, never
  synthesized healthy.
- `backup_run_now` returns camelCase
  `BackupJobResultDto {outcome: "verified"|"awaitingVerification"|
  "failed"|"skipped", statusWriteFailed: bool}` — no bool truthiness
  anywhere in the chain (Rust `JobOutcome::outcome()`, TS
  `runBackupNow()`, Backup pane, Wizard).
- `BackupStatus` adds `lastAttemptOutcome`, `remoteVerificationState`
  (`notApplicable|unconfigured|unavailable|noAnchor|unqualified|
  current` — Stage09 P2 adds the exact additive `noAnchor`: an
  authenticated no-same-scope-anchor-yet reply, kept distinct from
  `unqualified`, which remains ONLY a genuine identity/contradiction
  refusal) and `remoteCandidateState` (`null|awaitingVerification|
  current|superseded`). Current verified anchor and pending candidate
  are rendered as TWO facts.
- `isProtected` accepts an attached/current qualified FOLDER or a
  correctly bound CURRENT AGENT point with freshness `0 <= age < 48h`
  (shared `isFreshVerification` helper; future, invalid, absent,
  exactly-48h and stale never protected).

## 5. Configuration

- `medical_core::types::settings::BackupSourceQualification` —
  nonsecret typed admin trust export, snake_case JSON v1, unknown/
  duplicate fields denied, persisted as `AppConfig
  .backup_source_qualification` alongside the encrypted append token.
- `backup_configure_agent(url, token, qualification_json)` persists
  destination + expectations in ONE SettingsRepo transaction.
  Folder switch clears remote expectations; same-target time-only
  reinstall preserves them; partial invalid updates leave old config
  intact; URL switches require a new token + expectations.
- The Wizard's "Save target configuration" works WITHOUT installing
  any schedule; the CLI consumes the SAME saved config read-only under
  the existing-only key + BackupReader lease (no migration, no key
  minting).

## 6. Where native execution stands

Native binaries/app remain BUILD-ONLY to the writer until independent
Codie exact-byte launcher/policy/source/build qualification. The
supported confined verifier procedure is still runbook §4a
(`docs/runbooks/verifier-offline-provisioning.md`); the launcher-EXEC
no-root path remains fail-closed by design. See the Stage06 review R3
record for the precise boundary.

## 7. Evidence pointers

Raw receipts: `ops/ferriscribe-db-safety-20261105/stage07/raw/`
(k1/k2/k3/k4/k5/k7/k8 groups, fault legs, K9 causal controls, full
gates). Clause→test map: `ops/…/stage07/stage07-report.md`.

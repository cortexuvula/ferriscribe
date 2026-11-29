# FerriScribe Stage 17 (E2) — Producer Conflict Safety, Conflict Drafts & Recovery Runbook

Marker: `FERRISCRIBE-STAGE17-E2-DRAFTS-20261113`
Scope: operator/user runbook for the Stage 17 Batch E2 runtime behaviors — producer conflict safety, encrypted conflict drafts, preservation-failure retry, and the close/quit/restart barrier. Synthetic/local verification state only; no production deployment is claimed by this document.

---

## 1. What changed in Stage 17 (schema 25)

1. **New encrypted table `recording_generated_drafts` (migration 25).** Every generated output that cannot be safely auto-applied is stored as a **linked, encrypted conflict draft inside the clinical database** (`draft_id`, `job_id UNIQUE`, `recording_id` FK `ON DELETE CASCADE`, `incarnation`, `field`, `doc_type`, `body`, `bound_metadata_json`, `captured_target_generation`, `captured_inputs_json`, `observed_target_generation`, `provider_name`, `model_name`, `conflict_reason`, `lifecycle_state` `unapplied|applied|dismissed`, `created_at`, `resolved_at`, `applied_operation_id`, `applied_result_generation`). Drafts are never written to plaintext files, `localStorage`, or settings.
2. **Coherent producer start capture.** SOAP, referral, letter, peer discussion, synopsis, and transcription capture one coherent snapshot (`Active` recording row + all `ContentIdentityRepo` field generations) at real execution start and build prompts strictly from that snapshot. Trash/missing recordings fail closed at capture.
3. **Live-editor publication rendezvous.** After inference, and before the single `IMMEDIATE` CAS transaction, the backend (a) scans its own edit registry for unresolved operations on the target/input fields and (b) asks active frontend participants (bounded ~1.8 s, event `producer-publish-rendezvous` / acknowledgement command) whether they hold dirty or unacknowledged edits. Any dirty, unregistered, unresponsive or unready participant state classifies the frontier as dirty/uncertain → the output is **retained as a draft, never auto-applied**.
4. **Atomic conflict rules (SQLite `IMMEDIATE`).** Clean publish and explicit Apply install body + all bound payload (transcript segments, diarization, `transcript_format_version`, `metadata_remove`, `stt_provider`, `metadata_patch` including ICD codes, sibling-preserving one-level `generation_stats` merge, synopsis) plus the mandatory LWW revision row, provenance, identity advance, and — for STT — the `processing_status` back to `Completed` **in the same transaction**. Every error path rolls the transaction back; only a complete `Applied` write or a complete `DraftRetained` insert ever commits.
5. **Preservation-failure retry memory + shutdown barrier.** If the draft INSERT itself fails, the full output is held in a bounded (64) process-owned retry map, surfaced as a typed `preservation_failed` outcome with a **Retry Save Draft** action, and close/quit/restart run a final live check **after** pipeline/sharing settling and **refuse exit** while any output remains unpersisted. There is no plaintext fallback path for producer persistence failures.

## 2. User-visible behaviors

- **Conflicting generation → banner, no overwrite.** When a clinician edit (typed during inference, or held un-debounced/pre-Done in the editor, or made from a mobile `PUT`) conflicts with a finished generation, the output is kept as an unapplied draft. `GenerateTab` / `EditorTab` show an accessible banner (`GeneratedDraftsBanner`): "Clinician edits were kept", a truthful toast, **no** success chime, no `"generated"` toast, and no editor-state overwrite.
- **Review surfaces.** The banner lists kept drafts for the Active recording (drafts while the recording is in Trash are hidden from review but retained on disk; restore re-reveals them). Each draft shows provider/model, timestamp, and conflict reason:
  - `target_modified_since_start` — the target field advanced after capture;
  - `input_modified_since_start` — an input field (e.g. the transcript while a SOAP note was generated) advanced after capture;
  - `frontier_dirty_or_uncertain` — the live-editor rendezvous saw dirty/unregistered/unresponsive participant state.
- **Actions.** **Preview** opens a labelled dialog comparing current clinician text with the generated draft ( Escape closes; all controls are keyboard-reachable with ARIA roles/labels). **Apply Draft** is revision-qualified: if an intervening edit landed since the draft was inspected, the user gets a typed conflict message and a refresh — never a silent overwrite; apply is idempotent for a retried request with the same `operationId`. **Dismiss Draft** marks the draft dismissed (repeating dismiss on the same Active draft is idempotent). **Retry Save Draft** appears for session-memory `preservation_failed` entries.
- **Privacy notice (shown verbatim in UI):** conflict drafts are stored encrypted on this device (and included in encrypted backups); they are never synced automatically to other devices.
- **Shutdown refusal.** While an unpersisted generation remains in retry memory, closing the window via the edit barrier, menu quit, or restart is refused with an actionable message naming the draft and the Retry Save Draft path; after a durable retry save the same exit succeeds. (Bounded, session-scoped: memory is explicitly NOT a crash/force-kill recovery mechanism — an OS force-kill can still lose an unpersisted retry entry; the encrypted DB is always the durable home.)
- **Pipeline truthfulness.** Pipeline Stage 1 that retains a draft (or fails preservation) stops before Stage 2 and reports `draft_retained` / `preservation_failed` as terminal stages — it never claims `completed`/`pipeline-complete` for non-applied output. Mobile `/v1/jobs` reports the same truthful stages; terminal-stage sweeps prune them like `completed`/`failed`.
- **Capacity refusal.** If the retry map is full (64 pending unpersisted outputs), new producer starts are refused **before inference** with a `capacity` error (never by evicting an unpersisted draft). Resolve by saving (Retry Save Draft) or dismissing pending targets, then retry generation.

## 3. Backup, restore, and purge semantics

- **Backups include drafts.** Schema-25 snapshots carry `recording_generated_drafts`; the enabled `verify_restored_tree` verifier validates every row (UUIDv4 identity columns, RFC3339 timestamps, closed enums, JSON object payloads, FK/incarnation linkage, lifecycle invariants, non-null bodies — a contract-valid **empty draft body is allowed**) and fails closed before promotion or key writes on any defect.
- **Alternate `KeyInstall::Skip` restore** preserves `unapplied`, `applied`, and `dismissed` drafts byte-for-byte with zero live-keychain writes.
- **Purge.** All four production purge APIs (`purge_soft_deleted`, `purge_soft_deleted_with_ledger`, `purge_soft_deleted_older_than_with_ledger`, `purge_soft_deleted_snapshot_with_ledger`) cascade draft rows atomically inside the shared purge transaction; an outbox/chunk fault rolls the recording, its identities, edit receipts, and drafts back together. Soft-delete (Trash) retains drafts untouched; `restore_from_trash` re-reveals them. Same-UUID reinsert after hard purge yields a fresh `incarnation`; any stale producer/apply referencing the old incarnation refuses.
- **⚠ Matched-version downgrade restriction.** A database migrated to **schema 25** cannot be safely opened by an older FerriScribe binary (e.g. **v0.85.1**): the old binary does not know `recording_generated_drafts` and its strict migration-history validation rejects forward histories. To roll back, restore the **matched-version encrypted backup** taken by the binary you intend to run. Do NOT manually open or migrate a schema-25 store with an older binary or external tooling — drafts and edit receipts are part of the encrypted clinical state and are not a recoverable side-channel.

## 4. Troubleshooting / diagnostics boundaries

| Symptom | Meaning | Action |
|---|---|---|
| "output could not be preserved" + Retry Save Draft | Draft INSERT failed; output held in process retry memory | Retry Save Draft; exit remains refused until the draft is durable |
| Refused at close/quit/restart naming a draft | Final post-settle retry check found an unpersisted output | Retry Save Draft (or dismiss after review), then exit again |
| "capacity" refusal starting a generation | Retry map full (64) | Save or dismiss pending entries, retry |
| Draft shows `frontier_dirty_or_uncertain` | Editor participant was mid-edit/unresponsive at rendezvous | Review draft in the banner; Apply once the editor is settled, or Dismiss |
| Draft shows `input_modified_since_start` | The note's source (e.g. transcript) changed while generating | Re-generate from the new content, or Apply anyway if intended |
| Transcription ends `draft_retained`, recording not stuck in Processing | Conflict tx also restored `processing_status` to `completed` (same tx) | Review the kept transcript draft |

**Not claimed by this stage (verified boundaries):** no real clinical database, `~/Audio`, Keychain `rustMedicalAssistant`, production app install, real STT/LLM inference, native Tauri window lifecycle run, Windows/Linux hosts, or any release/deployment. All failures above were exercised against synthetic encrypted stores, mock providers, and injected faults per the Stage 17 evidence package.

## 5. Wire/receipt cross-references

- Runtime contract: `selected-e2-runtime-contract.md` (schema, rendezvous, typed outcomes, purge/backup semantics).
- Acceptance inventory E17-1..E17-10: `stage17-brief.md` §4 with receipts under `stage17/r3-completion/` (`regression-ledger.json`, `raw/`, `causal/`, `package/`).
- Writer identity freeze: `stage17/r3-completion/freeze/source-post.json` + `freeze-receipt.json` (historical; final effort6 evidence is below).

## 6. Final effort6 boundary corrections (independent acceptance pending)

- Clean publication ACK now synchronously seals only the relevant recording/incarnation/target-and-input fields. The backend owns that short nonce until the actual publish/Apply worker commits or rolls back; typing is not locked for inference. Editor admission refuses post-ACK input instead of accepting text that can be overwritten. Overlapping nonces cannot release each other.
- Apply requires an explicit successful full Preview. Clinician text and its adopted identity are captured together; unsaved local work must be saved/reconciled first. No draft-observed-generation fallback authorizes Apply. A conflict invalidates the inspection: refresh/re-adoption or another Apply click is not re-review; Preview again. Unknown/lost ACK retries preserve the exact request tuple and operation ID.
- The preview closes on selection, incarnation or frontier changes, including already-open drawers. Both full generated and clinician columns are snapshots, not live mixtures. Detail failures remain visible; truncated previews never substitute for full bodies.
- Pipeline Retry Save resolves retained jobs by the pipeline recording, even when another recording is selected. It saves existing output without another inference call. No held job produces explicit “Nothing was saved” feedback, never success.
- Permanent synthetic regression journeys cover all five generation families plus the actual STT post-inference publication/metadata core, cancelled callers, sibling reservations, full capacity, INSERT failure and retry. Real STT conflict output and Retry Save pass through encrypted backup/Skip restore with all draft columns and all three lifecycle states compared exactly. Synthetic STT/LLM outputs replace inference only; native IPC and clinical/audio acceptance are not claimed.
- Final author evidence: `stage17/r6-completion/` (seven-item regression ledger, finite-env RAW/true exits, strict named-nonzero causal collector/calibrations, all four successor mutation cycles, literal snapshot/Stage16-delta packages and exact source/test freeze). Prior evidence remains historical and immutable. SAME-card Codie R7 and sealed rendered UI acceptance are separate, still-required gates; no installation or release is authorized here.

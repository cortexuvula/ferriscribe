# Changelog

All notable changes to FerriScribe are documented here. The format follows
Keep a Changelog. The application version is the one carried by
`src-tauri/Cargo.toml`, `package.json`, `src-tauri/tauri.conf.json` and the
`rust-medical-assistant` entry of `Cargo.lock` (kept in sync by
`scripts/check-version-sync.mjs` and the CI lock check); the 13 `medical-*`
library crates version independently and are not bumped with app releases.
Releases before 0.86.0 were recorded only as version-bump commits (e.g.
`chore(release): vX.Y.Z`) — see `git log --oneline --grep='release' --grep='bump version'`.

## [0.99.2] — 2027-01-01 — Purge Now pipeline hardening

Hardens the manual "Purge Now" and Trash cleanup pipeline end-to-end across
database storage, file shredding, cleanup draining, multi-peer sync, shutdown
coordination, and Trash UI accessibility:

### Security
- **Unlink-before-overwrite shredding & interrupted-shred recovery (`crates/db/src/file_identity.rs`, `src-tauri/src/cleanup_drain.rs`):**
  Switched `PinnedFile::shred_and_unlink` on Unix (`unlinkat` + link-drop check) and Windows (`FileDispositionInfo`) to unlink before zero-filling so transient unlink failures or unexpected exits never mutate file bytes in place and permanently brick `FileTarget` intents with `content_mismatch` (stranding plaintext PHI). Added safe unlink-only recovery for single-link all-zero legacy plaintext files whose identity still matches the committed proof.
- **Hardened `orphaned_enc_sweep` & `CleanupIntent` codec (`src-tauri/src/sweeps.rs`, `crates/db/src/cleanup_intent.rs`):**
  Excluded all `pending_file_removals` intents in `orphaned_enc_sweep` (failing closed on corrupt queues and skipping symlinks via `symlink_metadata()`), enforced the structural ban on destructive authority/evidence/metadata for `legacy-sha256:` intents in `Deserialize` and `merge_intents`, rejected path separators/`..`/NULs in `entry_name`, and deduplicated legacy array queue entries.
- **PHI & memory hygiene (`src-tauri/src/cleanup_drain.rs`, `src-tauri/src/sharing_vocab_api/audio.rs`, `crates/db/src/ownership.rs`, `crates/db/src/lib.rs`, `src/lib/stores/{pipeline,generatedDrafts}.svelte.ts`):**
  Wrapped AEAD verification plaintexts in `Zeroizing`, removed `PathBuf` interpolation from `OwnershipError`/`ArtifactGuardError` `Display`, added `DbError::CleanupQueue`, sanitized raw error logging in `sharing_vocab_api/audio.rs`, and evicted purged/trashed clinical drafts and pipeline state from frontend memory on purge.

### Fixed
- **Preflight deferral & canonical-alias ownership (`src-tauri/src/cleanup_drain.rs`, `src-tauri/src/sweeps.rs`, `crates/db/src/recordings.rs`):**
  Filtered purge preflight strictly by tombstone eligibility (`deleted_at` + `encryption_pending = 0`), deferred legacy/non-finalized rows on transient guard/mount/IO/keychain failures instead of downgrading them to permanently blocked `Unbound` intents, passed canonical-alias surviving owners into the purge transaction, and broke same-path drain sort ties newest-first so same-batch shared-path purges settle in one pass without spurious `cleanupBlocked` alerts.
- **Offline `PurgedRef` sync propagation & ledger reconciliation (`crates/db/src/migrations/m028_purge_indexes_and_ledger_watermark.rs`, `crates/db/src/content_sync.rs`, `crates/db/src/recordings.rs`, `src-tauri/src/{sharing_vocab_api,commands}/content_sync.rs`, `src-tauri/src/sweeps.rs`):**
  Added a local/server `purged_recordings.recorded_at` arrival watermark (`purged_since_recorded`) and clamped `PURGED_PUSH_CURSOR_KEY` to `Utc::now()` so delayed offline purges propagate reliably and fast-clock peers cannot starve pushes; blocked remote resurrection of ledgered tombstones; reconciled the local ledger on explicit Restore; and broadcast SSE `notify_content_changed("*")` after server retention sweeps.
- **Shutdown gate & sweep serialization (`src-tauri/src/{state,commands/{recordings,quit,restart,edit_barrier}}.rs`, `src/lib/stores/updater.svelte.ts`):**
  Gated `purge_trash_now` on `exit_committed()`, tracked in-flight purges via `ActivePurgeGuard` in quit/restart preflight (`QuitRefusal::PurgeInFlight` / `RESTART_REFUSED_PURGE_IN_FLIGHT`), serialized purges with `file_sweep_lock`, cancelled active work for purged/auto-trashed recordings, allowed `/var/home` on Fedora Silverblue/Ostree, and formatted purge-in-flight restart refusals cleanly in the updater store.
- **Trash UI focus, protected reporting & state sync (`src/lib/components/{TrashPanel,ConfirmDialog,RestoreByDateDialog}.svelte`, `src/lib/stores/{recordings,audio}.svelte.ts`, `src/lib/utils/sanitizedErr.ts`):**
  Restored focus reliably on Cancel, Escape, preview/purge errors, and empty Trash; reported already-encrypting (`remainingProtected`) rows and PHI-safe `blockedByCategory` counts honestly; eliminated `loadTrashed()` supersede races and mid-purge unmount drops; added synchronous double-activation guards, clean post-purge `undoMoveAll()`, and `RestoreByDateDialog` Escape/unmount/last-row guards; allowlisted static `AppError::Security` in `sanitizedErr`; and aligned `list_trashed` with `list_soft_deleted_snapshot`.

### Performance
- **Faster bulk purges (`src-tauri/src/cleanup_drain.rs`, `crates/db/src/recordings.rs`, `crates/db/src/migrations/m028_purge_indexes_and_ledger_watermark.rs`):**
  Added a streamed SHA-256 fast path in `qualify_one` for `FINALIZED` recordings (avoiding full-file WAV decryption in RAM), added partial index `idx_recordings_audio_path`, cached per-row purge statements, indexed proofs via `HashMap`, and gated `chunks_fts` `'optimize'` on actual chunk deletions.

## [0.99.1] — 2027-01-01 — OCR, Translate/TTS, Corpus Export, FHIR R4, Lifecycle & Security hardening

Hardens six FerriScribe subsystems across OCR, Translate & Local TTS, Training
Corpus Curation & Export, Lifecycle & UX, Document & Audio Export, and
Specialty Packs / Support / Model Management:

### Security
- **Canadian PHI identifiers & Aggressive redaction (`crates/security/src/phi_redactor.rs`, `src-tauri/src/corpus_export/{mod,jsonl_writer,manifest,readme}.rs`, `src-tauri/src/commands/training_corpus_export.rs`):**
  Added MOD-11 validated BC Personal Health Number (`[PHN]`) and Luhn + prefix validated Canadian Social Insurance Number (`[SIN]`) detection by default, implemented `RedactionStrictness::Aggressive` (`[FACILITY]`, `[LOCATION]`, `[PROVIDER]`, Canadian postal codes, Unicode/French names, and bare ambiguous patient surnames while preserving clinical TNM/OB codes and diarized `Provider:`/`Clinician:` utterances), redacted patient names stored in `recordings.metadata` (`patient_context.patient_name`) and `generations.input_context_json`, scrubbed user-supplied prompts before `SAFETY_BLOCK` assembly, recorded PHI-free `EXPORT_RUN` HIPAA audit entries while holding `FileExportGuard`, and switched corpus exports (`train.jsonl`, `manifest.json`, `README.md`) to atomic `0o600` writes with `0o700` leaf directories.
- **Atomic `0o600` unencrypted WAV & document exports (`src-tauri/src/commands/export.rs`):**
  Refactored `export_audio` (and document exports) to stream into exclusive sibling temp files (`0o600` on Unix), finalize `hound::WavWriter`, flush + `fsync`, close handles before `rename`, and shred-and-unlink partial temp files via RAII on any error or panic.
- **Specialty pack symlink & junction containment (`crates/processing/src/specialty/mod.rs`):**
  Blocked symlink escapes, directory traversal, and Windows NTFS reparse points across pack roots, directories, intermediate subdirectories, `manifest.json`, and prompt artifacts using `symlink_metadata`, `open_readonly_nofollow`, canonical containment, and bounded reads.
- **Support bundle privacy (`src-tauri/src/commands/support.rs`):**
  Scrubbed runtime and cross-platform OS usernames, home directories (including spaced usernames and Windows UNC paths), and macOS `/var/folders` temp paths from support bundles, skipped symlinks in `log_dir`, used basename-only headers, and wrote bundles atomically with `0o600` permissions.
- **Hardened `delete_local_model` (`src-tauri/src/commands/models.rs`, `crates/stt-providers/src/{diarization,community1}.rs`):**
  Added strict catalog/ID validation, `exit_committed()` shutdown gating, active recording/pipeline/translation/diarizer-pool guards, per-model download/delete mutual exclusion, pre-unlink Whisper & ONNX cache eviction, and symlink/reparse-point + canonical `models_dir` containment checks.
- **TTS silence on exit (`crates/tts-providers/src/{local_tts,linux_tts}.rs`, `src-tauri/src/{commands/quit,commands/translation,lib}.rs`):**
  Stopped initialized local TTS in `settle_recoverable`, sealed `LocalTtsProvider` via `stop_and_seal_blocking` on `RunEvent::Exit`, skipped buffered `Speak` commands on `Drop`, gated `translation_speak`/`get_or_init_tts` on `exit_committed()`, and ensured Linux `espeak-ng`/`spd-say -C` teardown completes cleanly without affecting idle systems.

### Fixed
- **OCR pipeline (`src-tauri/src/commands/{mod,ocr,screenshot_ocr,quit}.rs`, `src-tauri/src/screen_capture.rs`, `crates/processing/src/ocr/{pdf,office}.rs`, `src/lib/{api/ocr,composables/useOcr.svelte}.ts`):**
  Allowed macOS drag-and-drop files under the current user's canonical Darwin `/private/var/folders/.../{T,C}` roots (while blocking `/var/folders/zz/**` and other users), scoped OCR cancellation per batch ID with short-TTL pre-registration tombstones to prevent cross-tab cancellation, enforced early stop at the 50-page vision limit and 500-page hybrid PDF cap with accurate truncation notices, formatted Excel serial dates/datetimes/times/durations cleanly across 1900 and 1904 epochs, and tracked/cancelled/drained screenshot OCR (including macOS/Wayland subprocess reaping and temp PNG shredding) during application shutdown.
- **Translate & Local TTS (`crates/tts-providers/src/{local_tts,linux_tts}.rs`, `src-tauri/src/{state,commands/translation,commands/audio,commands/quit}.rs`, `src/lib/{api/translation,stores/translation.svelte,pages/TranslateTab}.*`):**
  Refreshed OS voice lists live without restarting FerriScribe, introduced explicit `Processing` and `StoppedPendingRetry` capture states so throwaway WAVs survive offline/missing-model/Open-Settings errors with Retry/Discard UI without blocking quit (while shredding on cancel, discard, and shutdown), and closed startup-cancellation races with atomic `Starting` claim, `StartingCaptureGuard`, `captureEpoch`/`sessionEpoch` fencing, and cancel-safe WAV cleanup.
- **Training corpus JSONL prompts (`src-tauri/src/corpus_export/{mod,jsonl_writer}.rs`):**
  Resolved the actual clinical system prompt per `output_type`, template, and specialty pack instead of emitting the literal string `"soap"`.
- **FHIR R4 document conformance (`crates/export/src/fhir.rs`):**
  Aligned exported bundles with HL7 FHIR R4 v4.0.1 (`Bundle.identifier`, `Composition` as `entry[0]` with LOINC SOAP sections ignoring markdown bullet vitals, `urn:uuid` `fullUrl` + internal reference resolution, R4 `terminology.hl7.org` URIs, `Condition`/`AllergyIntolerance`/`MedicationStatement`/`DocumentReference` resources, XML-escaped XHTML narratives, and zero null/empty JSON values).
- **Lifecycle, Editor, Onboarding & Windows Updater (`src/lib/components/{RichEditor,rich_editor/FindPanel,onboarding/StepProvider,onboarding/StepLanguage,GeneratedDraftsBanner,UpdateBanner,settings/About,settings/Prompts}.svelte`, `src/lib/stores/{generatedDrafts,updater}.svelte.ts`, `src-tauri/src/{edit_coordinator,live_diarization,lib,commands/{restart,quit,edit_barrier,generated_drafts,specialty,generation/*}}.rs`):**
  Switched Editor Find to literal search (`disableRegex: true`) so clinical punctuation never crashes Find; wired frontend `discard_retry_generated_draft` UI and hardened atomic retry-draft commit/discard/bounded-drain shutdown paths; saved onboarding provider API keys to canonical keychain slots (`lmstudio_api_key`, `ollama_api_key`, `omlx_api_key`); routed Windows updates through `prepare_external_install` (`edit_barrier::prepare_restart`) before `update.install()` with reload/quit/rollback recovery and `LiveDiarizationManager::resume()`; and refreshed custom specialty packs on focus/manual refresh while hashing user-pack prompt digests for immediate staleness detection without invalidating pre-upgrade bundled-specialty notes.

## [0.99.0] — 2026-12-31 — Backup & disaster-recovery hardening

Hardens the Backup & Disaster-Recovery pipeline across clean-machine restores,
custom `storage_path` configurations, partial Restore Wizard inspection, and
escrow-backed wrapping-key initialization (#227):

### Security
- **Escrow-backed wrapping-key initialization (`crates/security/src/keychain.rs`, `crates/backup/src/{escrow,keys,main}.rs`, `src-tauri/src/commands/backup.rs`):**
  Serializes fresh backup wrapping-key creation across process-local and cross-process locks, writes recovery artifacts (`recovery-sheet.txt` + `.escrow` file) before committing the key to the OS keychain, validates readback, and performs atomic rollback (preserving pre-existing recovery artifacts and rolling back newly written keys on readback failure) so scheduled and CLI backups cannot create an un-escrowed wrapping key.
- **Dependency security update (`Cargo.lock`):**
  Updated `zbus` and `zbus_macros` from `5.19.2` to `5.19.3` to address `RUSTSEC-2026-0752`.

### Fixed
- **Clean-machine keystore restore safety (`crates/security/src/key_storage.rs`, `crates/backup/src/{snapshot,restore_flow}.rs`, `src-tauri/src/commands/recovery.rs`):**
  Detects when a restored snapshot's `config/keys.json` cannot be decrypted under the destination machine's credential key, skips writing undecryptable legacy `keys.json` files instead of corrupting fresh keystore state, surfaces `keystoreSkipped` to the Restore Wizard, and ensures post-restore `KeyStorage::open` succeeds cleanly.
- **Custom `storage_path` alignment for scheduled backups & restores (`crates/backup/src/{main,restore_flow,schedule}.rs`, `src-tauri/src/commands/{backup,settings}.rs`):**
  Resolves recordings paths dynamically from persisted `app_config` across GUI, CLI, and scheduled backups, resets machine-specific `storage_path` cleanly during cross-machine restore, synchronizes legacy macOS launchd plists atomically with `save_settings` (rolling back on failure while preserving CLI-managed schedules), and rejects symlink escapes during folder scans.
- **Resilient Restore Wizard inspection & fail-closed drills (`crates/backup/src/{store,restore_flow,main}.rs`, `src-tauri/src/commands/{backup,recovery}.rs`, `src/lib/{api/restore.ts,components/RestoreWizard.svelte}`):**
  Skips individual unreadable/wrong-key/corrupt snapshots during folder and server restore inspection instead of blocking access to healthy snapshots, surfaces skipped-snapshot warnings and `keystoreSkipped` notices in `RestoreWizard.svelte` (with fixed scroll containment and server back-navigation), and makes backup verification drills fail closed whenever the newest committed snapshot or receipt is unreadable.

## [0.98.0] — 2026-12-31 — Office Sharing pinned TLS, real-time sync & Mobile API hardening

Encrypts Office Sharing LAN and Tailscale traffic with pinned self-signed HTTPS
by default, hardens real-time sync delivery and device revocation teardown,
exposes custom dictionary sync in Settings, and closes security and atomicity
gaps in the Mobile API and content-sync paths (#225):

### Security
- **Default-on pinned self-signed TLS across Office Sharing (`crates/core/src/{tls_pin,types/endpoint}.rs`, `crates/sharing/src/{tls,mdns,orchestrator}.rs`, `crates/{ai-providers,stt-providers,rag}/`, `src-tauri/src/{office_api_client,commands/sharing/*,commands/providers,commands/chat_docs/embeddings}.rs`):**
  Enabled pinned self-signed TLS (`app_data/tls`) by default on Office Server listeners (retaining `FERRISCRIBE_OFFICE_TLS=0`/`false` as an emergency plaintext opt-out and legacy HTTP client fallback when no fingerprint is stored). Consolidated certificate-pinning and leaf-capture primitives in `medical_core::tls_pin`, advertised `tf=<sha256:...>` in mDNS TXT records (rejecting malformed pins rather than downgrading), verified leaf certificates against `/info.tls_fingerprint` during Tailscale discovery (refusing plaintext fallback after HTTPS identity rejection), and wired pinned HTTPS across pairing, `OfficeApiClient` (JSON + SSE), AI/STT proxies, embeddings, health probes, `backfill_tailscale`, and pair-time provider probes.
- **Immediate SSE teardown on device revocation & unpair (`crates/sharing/src/token_store.rs`, `src-tauri/src/sharing_vocab_api/{content_sync,condition_chips,user_dictionary,mobile}.rs`, `src-tauri/src/commands/{sharing/pairing,sse_sync}.rs`):**
  Added live revocation broadcasting to `TokenStore::revoke` and wired all four SSE endpoints (`/v1/content/events`, `/v1/condition-chips/events`, `/v1/user-dictionary/events`, `/v1/jobs/{id}/events`) to subscribe before checking active status and close streams immediately upon revocation without disrupting other peers. `unpair_inner` cancels all local SSE subscribers and `start_sse_subscriber` serializes against pair/unpair mutations to prevent concurrent re-subscription races.
- **Mobile API & `/pair/enroll` hardening (`src-tauri/src/sharing_vocab_api/mobile.rs`, `crates/sharing/src/{token_store,pairing,orchestrator}.rs`):**
  Canonicalized UUID aliases for `JobRegistry` deduplication (`409 Conflict` on duplicate in-flight generations), added RAII `GenerationClaim` cleanup so panicked or abandoned dispatches settle and release slots, replaced unstructured error strings in mobile job snapshots with fixed safe labels, enforced `patient_name` (256 chars) and `GenerateRequest` caps, moved mobile recording creation into `BEGIN IMMEDIATE`, and trimmed/rejected empty `/pair/enroll` labels with 80-char Unicode truncation offloaded to `spawn_blocking`.
- **Audio sync safety parity (`src-tauri/src/commands/content_sync.rs`):**
  Validated and canonicalized UUIDs at the entry of `fetch_audio_from_server` before target lookup or directory resolution, and unified `upload_audio_to_server` with `read_local_audio` on active-row checks, `ArtifactAccess::Capture` guards, recordings-dir containment, `read_file_nofollow`, finalized-ciphertext SHA-256 verification, and no-plaintext-downgrade protection.

### Added
- **Sharing Settings UI & TLS fingerprint confirmation (`src/lib/components/settings/{Sharing,sharing/UserDictionarySync,sharing/ConditionChipSync,sharing/ClientPair}.svelte`, `src/lib/composables/usePairing.svelte.ts`, `src/lib/{types/index.ts,stores/settings.svelte.ts}`):**
  Added `UserDictionarySync.svelte` (`sync_user_dictionary` toggle with rollback and live SSE lifecycle), wired `subscribe_condition_chips` on enable/disable in `ConditionChipSync.svelte`, added `onStatusChange` refresh between `ClientPair.svelte` and `Sharing.svelte`, and parsed/validated `tf=` pairing URLs while displaying a short human-verifiable TLS fingerprint snippet alongside the 6-digit PIN input.

### Fixed
- **Server-local SSE broadcasts, lag recovery & condition-chip sync (`src-tauri/src/{edit_coordinator,state,sharing_vocab_api/*,commands/*}.rs`, `crates/db/src/condition_chips.rs`):**
  Added `SharingChangeNotifier` and a post-commit `EditCoordinator` hook (covering ordinary saves and backend-owned flushes strictly after `tx.commit()`, suppressed on replay/conflict/rollback) plus post-commit broadcasts across recording, draft, producer, condition-chip, and user-dictionary mutations. Lagged content/condition-chip SSE streams now emit a coalesced `changed` notification; condition-chip sync ignores expired incoming tombstones (`>365d`), suppresses no-op broadcasts, and pushes tombstones on add/increment.
- **Single-transaction content-sync merge+purge & sparse-field `null` clear propagation (`crates/db/src/content_sync.rs`, `src-tauri/src/{sync_sparse_fields,sharing_vocab_api/content_sync}.rs`):**
  Merged `merge_incoming` and `apply_purged_refs` into one `BEGIN IMMEDIATE` transaction (`merge_incoming_and_apply_purged_refs`) tracking both newly tombstoned rows and purge-ledger insertions/advances so first delivery broadcasts while identical replays suppress SSE. `build_sparse_fields` now emits `Value::Null` for cleared nullable text fields with revisions (preserving `rev.updated_at` without `row_ts` inflation), and `apply_field` guards non-nullable `tags`/`metadata` against `Value::Null`.

## [0.97.0] — 2026-12-30 — Local model concurrency resilience & busy-state UX

Improves FerriScribe's resilience and user feedback when local AI or STT
inference servers are busy — both when another application on the same machine
is using the model and when multiple paired FerriScribe clients submit requests
concurrently through Office Sharing (#223):

### Added
- **Cancellable busy-wait retries & absolute per-feature deadlines (`crates/ai-providers/src/{http_client,openai_compat/methods}.rs`, `crates/stt-providers/src/{client,remote_provider}.rs`, `src-tauri/src/state.rs`):**
  Added a dedicated 90 s cancellable retry budget for HTTP `429`/`503` responses (jittered `2s → 4s → 8s → 10s` cap, honoring `Retry-After` up to 30 s) across AI providers and Remote STT, disabled when `auto_retry_failed=false` across both stacks. Non-streaming calls enforce a single absolute feature deadline (`request.timeout`) across retries, sends, and response-body reads, while `500`/`502`/`504` keep short retries and timeouts remain non-retryable.
- **Office Sharing `auth_proxy` bounded FIFO queueing & incremental `POST` streaming (`crates/sharing/src/{auth_proxy,orchestrator}.rs`):**
  Bounded concurrent `POST` inference per proxy (`oMLX`=4, `Ollama`=2, `LM Studio`=2, shared `Whisper`/`Cohere` STT=1; FIFO wait queue depth 16 overflowing immediately with `503` + `Retry-After: 5` + `x-proxy-reason: queue-full`), bypassed queueing for `GET`/`HEAD`/`OPTIONS` probes/metadata, and streamed non-idempotent `POST` bodies incrementally directly to upstream while enforcing the 256 MiB cap (`413`) without full-body RAM buffering.
- **PHI-safe busy/waiting status UI & Settings concurrency hints (`src-tauri/src/commands/*`, `src/lib/stores/{providerBusy,chat,pipeline,letterWriter}.svelte.ts`, `src/lib/pages/{ChatTab,record/PipelineStatus}.svelte`, `src/lib/components/settings/{AiRemoteSection,sharing/ServerStatus}.svelte`, `src/lib/utils/providerHints.ts`):**
  Emitted PHI-safe waiting status updates and `"ai-server-busy"` contention signals across Generation, Pipeline (remote STT `waiting` stage + SOAP waiting status), Letter Writer, Chat (resetting Chat's 5-minute safety watchdog on `chat-waiting` heartbeats), Translation, Document OCR, and Screenshot OCR. Added a static Office Sharing host concurrency tip in Settings → Sharing and a conditional, dismissible provider-specific tuning callout in Settings → Models backed by an in-memory session store.

### Changed
- **Aligned 600 s streaming header & first-chunk deadline (`crates/ai-providers/src/openai_compat/methods.rs`, `src-tauri/src/commands/{generation,chat}/stream.rs`):**
  Raised `STREAM_HEADER_TIMEOUT` from `120s` to `600s` via an outer timeout around sends/backoff while preserving the 1-hour `STREAM_TOTAL_TIMEOUT` for actively progressing SSE streams, and enforced a single shared first-chunk deadline spanning header wait and first-chunk wait in both stream drivers.
- **Load-tolerant remote command preflight (`crates/core/src/preflight.rs`, `src-tauri/src/commands/providers.rs`):**
  Raised `PROBE_TIMEOUT` from `3s` to `5s` with a `3s` TCP `connect_timeout`; command preflight (`preflight_with_bearer`, `preflight_ai_dispatch`) proceeds with a PHI-safe warning on post-connect HTTP response timeouts while keeping `EndpointOffline` on `ConnectionRefused`/`DnsFailure`/`TlsFailure`/connect-timeout and keeping direct health probes strict.

### Security
- **Resolved `cargo-audit` advisories (`Cargo.toml`, `Cargo.lock`, `crates/ai-providers/Cargo.toml`, `crates/ai-providers/src/sse.rs`):**
  Updated `zbus` (`5.18.0 → 5.19.2`, fixing `RUSTSEC-2026-0724` and `RUSTSEC-2026-0740`) and `zvariant` (`5.13.1 → 5.15.2`, fixing `RUSTSEC-2026-0741`), and replaced `eventsource-stream 0.2.3` (`RUSTSEC-2026-0733`) with an in-crate WHATWG-compliant, UTF-8-BOM-safe incremental SSE parser.

## [0.96.7] — 2026-12-25 — Transcript pipeline hardening (end-to-end audit)

Addresses all verified findings from a full end-to-end audit of FerriScribe's
transcript pipeline across audio capture/STT providers, diarization/merge,
transcript post-processing, Tauri orchestration/DB/edit coordination, and the
Svelte 5 frontend:

### Security
- **Prevent cross-patient clinical context PHI bleed on `RecordTab` (`src/lib/pages/RecordTab.svelte`):**
  Tracked `ownedEncounterId` (`activePipelineRecordingId ?? audio.state.lastRecordingId ?? importedRecordingId`) so remounting `RecordTab` never hydrates a different `recordings.selectedRecording`'s medications/allergies/conditions/notes into the active encounter, and guarded `handleProcessRecording`, `handleRetry`, `handleRegenerateSoap`, and `maybeLaunchPipeline` against foreign hydrated context.
- **Fail-closed audio encryption verification & PHI-safe error propagation (`src-tauri/src/commands/{transcription/{inner,helpers},pipeline,audio}.rs`, `src-tauri/src/sweeps.rs`, `src-tauri/src/sharing_vocab_api/mobile.rs`, `crates/audio/src/convert.rs`, `crates/stt-providers/src/remote_provider.rs`, `src/`):**
  Closed stale-path relocation plaintext fallback by checking prior `Finalized` artifact state and verifying full AEAD before relocation; made `sweeps::verify_and_ensure_evidence` return `false` on `AudioArtifactsRepo::{state, finalize}` errors so `encryption_pending_sweep` never strands rows in `PENDING`; stopped `RemoteSttProvider::new_with_endpoint` from leaking `static_api_key` onto bearer-less `RemoteEndpoint`s; stripped file paths from `convert.rs` errors and `commands/audio.rs` logs; sanitized raw errors in `transcription/helpers.rs`, `pipeline.rs`, mobile `JobRegistry` forwarders, and frontend toasts/banners; zeroized `RetryDraft` on drop and pruned superseded acknowledged plaintext from `editLedger`.

### Fixed
- **Quit/Close/Restart deadlocks & sticky edit frontiers (`src-tauri/src/{edit_coordinator,sweeps}.rs`, `src-tauri/src/commands/{generation/{e2_publish,helpers},generated_drafts,recordings,transcription/inner}.rs`, `src/lib/stores/{recordings,editLedger}.svelte.ts`, `src/lib/stores/editorFrontier.ts`, `src/lib/pages/EditorTab.svelte`):**
  Excluded terminal lifecycle refusals (`not_active`, `incarnation`) from `retry_drafts`, required `deleted_at IS NULL` in `retry_preserve_draft`, evicted superseded incarnations, and added `discard_retry_generated_draft`; unified `RetryState` admission/seal under one mutex; updated `retire_session` and `producer_frontier_{check,recheck}` to consult `max_applied_seq` so recovered `Conflict`/`Failed` ops no longer poison future generations; evicted drafts and timers on Move-to-Trash and retention auto-trash (adding `trashedIds` to `recordings-retention-updated`); serialized `editorFrontier.retry()` onto `this.saves` while cancelling pending debounce timers; enforced `publicationSealed` in `editLedger.commit()` and `EditorTab`; cancelled active pipelines/generations on soft-delete; and preserved `Completed` status + LWW revisions in `fail_stuck_processing` and `mark_recording_failed_db_only`.
- **Diarization performance, accuracy, memory & shutdown safety (`crates/stt-providers/src/{vbx,community1,streaming_diar,diarization,merge}.rs`, `src-tauri/src/live_diarization.rs`, `crates/processing/src/diar_refine.rs`):**
  Optimized `vbx::ahc_cluster` from `O(N³·D)` to `O(N²·D)` via cached Lance-Williams updates (eliminating `stop_recording` freezes on 30–60 min visits); pruned zombie VBx components that bypassed `max_speakers`; moved `community1` Stage 2 fbank extraction on-demand (~1.12 GB → ~2 MB RAM), added zero-copy `f32` diarization, and joined scoped threads cleanly; made `LiveDiarizationManager::finish_and_store` cancellable during quit with post-shutdown cache guards and pre-join cancel on `dropped_chunks > 0`; fixed `diar_refine::apply_seam_decisions` cascading shifts, CJK/Cohere whitespace preservation, excerpt-only role speakers, `SPEAKER_UNASSIGNED_MARKER`, and JSON preamble extraction; guarded non-finite powerset logits and VBx logsumexp underflow; aligned streaming quiet-audio fallback, linear phase accumulation, `community-1` → `pyannote-3.0` fallback, upfront PLDA loading, and `merge.rs` resync/abbreviation rules.
- **Audio capture, audio prep & Whisper/Cohere/Remote STT reliability (`crates/audio/src/{capture,convert,device,waveform}.rs`, `crates/stt-providers/src/{audio_prep,whisper,local_provider,cohere_provider,remote_provider,client,models}.rs`, `src-tauri/src/commands/audio.rs`):**
  Eliminated Cohere receipt-file race under `COHERE_LOCK.read()` and redundant hashing; guarded `run_microphone_probe` with RAII `ProbeSlotGuard`, isolated probe tracking, and bounded timeouts; reassembled multi-byte UTF-8 BPE token bytes in local Whisper (fixing multilingual word-level diarization), wired ggml abort callbacks + `n_threads` + auto-detected language; switched `boost_quiet_audio` to p95 active 1 s windows and aligned `SILENCE_RMS` (`0.001`); threaded `best_of`/`no_context` into `RemoteSttProvider`; enforced 4 GiB RIFF cap, channel preference, RT overrun counters, `NaN`/`Inf` sanitization, Cohere exit-status checks before `BrokenPipe`, duplex output device enumeration, and `spawn_blocking`/cancel-aware model publishing.
- **Clinical post-processing & Translate gating (`crates/processing/src/{vocabulary_corrector,transcript_post,sanitize,edit_distance,batch,ocr/clean}.rs`, `src-tauri/src/commands/{vocabulary,translation}.rs`):**
  Replaced cascading multi-pass `vocabulary_corrector` mutation with single-pass span-splicing + contraction guard + trimmed/sanitized vocabulary inputs and segment-derived `transcript.text`; made `filter_cross_segment_repetitions` speaker-aware and retain the first copy of substantive echoes; un-anchored `try_collapse_pattern`; fixed `sanitize_prompt` punctuation deletion and clinical false positives (`New instructions:`, `cardiopulmonary bypass filter`, `$(50.00)`); gated `is_repeated_phrase_hallucination` in Translate so emphatic non-silent/Cohere utterances are never dropped; added banded `word_edit_distance_bounded` for OCR echo cleaning.
- **Frontend state coherence & UX (`src/lib/pages/{RecordTab,EditorTab,GenerateTab,RecordingsTab}.svelte`, `src/lib/pages/record/PipelineStatus.svelte`, `src/lib/components/{GeneratedDraftsBanner,GenerateControls,RecordingHeader,Waveform}.svelte`, `src/lib/stores/{pipeline,audio,recordings,generatedDrafts}.svelte.ts`):**
  Wired scoped `transcription-stage` progress events in `PipelineStatus` and live progress + Cancel for `RecordTab` SOAP Regenerate; preserved mid-stop `auto_generate_soap`/silence warnings across tab switches; refreshed selected recordings on background pipeline completion; reset `EditorTab` error/copy state on recording switch; closed `GeneratedDraftsBanner` preview on dismiss; guarded `RecordTab` Space shortcut and `RecordingHeader` busy states; disabled Generate during in-flight OCR or active pipelines; split `waveformData` into its own reactive signal and cached theme colors in `Waveform`.

## [0.96.6] — 2026-12-25 — Record pipeline hardening (22 audit fixes)

Addresses all 22 verified findings from a full end-to-end audit of the Record
pipeline across audio capture/storage/recovery, STT/diarization/SOAP
post-processing, edit-coordinator purge/PHI logging, and the RecordTab frontend:

### Security
- **Private `0600` capture & import WAVs, failed-import shredding, and cancelled-WAV cleanup (`crates/audio/src/{capture,convert}.rs`, `src-tauri/src/commands/{audio,mod}.rs`):**
  Enabled `0600` `O_CREAT | O_EXCL` regular-file WAV creation (refusing symlinks and truncation) for both live capture and converted non-WAV imports, tightened default `recordings/` directory creation to `0700` on Unix, added an 8-hex UUID suffix to `capture_wav_filename` (eliminating DST fall-back collisions), added zero-overwrite + `sync_all` in `convert::PartialOutputGuard::drop`, and enqueued qualified `pending_file_removals` cleanup intents when `discard_cancelled_recording` encounters `ArtifactAccess::Mutation` `Busy` so cancelled plaintext PHI WAVs are deterministically shredded rather than preserved on reboot.
- **PHI-safe logging across pipeline, SOAP training capture, edit save, and import cleanup (`src-tauri/src/commands/{generation/soap,recordings_edit,pipeline,recordings}.rs`):**
  Replaced 10 raw `error = %e` `tracing::warn!` sites with `crate::phi_safe_log::*` error-kind/code helpers and added source/runtime regression guards.

### Fixed
- **Audio capture slot lifecycle, pause health & restore frontier (`src-tauri/src/commands/{audio,recovery}.rs`, `crates/audio/src/capture.rs`):**
  Held `recording_active` via RAII `RecordingSlotGuard` through `CaptureHandle::drop`, `live_diarization.finish_and_store`, DB insert/reserve, and `publish_binding` (and through `live_diar.cancel()` + WAV cleanup on cancel) with unconditional release on `JoinError`/errors; added pre-init ownership registration and post-init re-verification so slow/cancelled/exiting inits cannot publish unguarded captures or clobber active takes; subtracted pause intervals from `CaptureHealth` elapsed/signal/staleness metrics to eliminate false silence alerts on resume and inflated `signal_secs` in `verdict_is_silent`; offloaded `enter_restore_mode` sentinel writes to `spawn_blocking` with `ClosingLease::resume().await` on failure.
- **Streaming `community-1` PLDA parity, mid-STT cancellation, SOAP formatting, ICD-9 extraction & blank prompts (`crates/stt-providers/src/streaming_diar.rs`, `src-tauri/src/commands/{transcription/inner,settings}.rs`, `crates/processing/src/{soap_generator/{postprocess,prompt_template},peer_discussion/prompt_template}.rs`):**
  Stopped L2-normalizing raw x-vectors before `PldaModel::transform()` in live streaming `community-1` diarization (matching offline `community1.rs`); propagated `AppError::Cancelled` cleanly across both pass-1 and beam-search retry `stt.transcribe` error paths; prevented `format_soap_paragraphs` from splitting routine clinical bullets/prose ending in `plan`/`follow-up`/`assessment`; tightened `ICD9_CODE_TOKEN_RE` (100% coverage of all 7,122 BC MSP codes) and separator matching so numeric ranges/ratios after commas never fabricate bogus ICD-9 codes; trimmed whitespace-only custom SOAP/Peer Discussion prompts so they fall back to specialty/default + `SAFETY_BLOCK` and persist as `None`.
- **Purged edit-operation quit deadlock & RAM PHI eviction (`src-tauri/src/{edit_coordinator,sweeps}.rs`, `src-tauri/src/commands/recordings.rs`):**
  Added async `EditCoordinator::evict_purged_edit_operations` pruning all registry and admission maps (triggering `OpEntry::drop` PHI zeroization) and wired it into both `purge_trash_now` and `post_retention_purge_cleanup` so purging a recording with unsettled edit ops no longer deadlocks Quit/Close/Restart.
- **RecordTab, Recordings, GeneratedDrafts & AudioStore state coherence (`src/lib/pages/RecordTab.svelte`, `src/lib/pages/record/{PipelineStatus,RecordingStateCards}.svelte`, `src/lib/stores/{pipeline,recordings,generatedDrafts,audio}.svelte.ts`, `src/lib/components/settings/Prompts.svelte`):**
  Aborted all 5 RecordTab pipeline/regeneration callers when combined notes + OCR exceed 50,000 chars; refreshed `selectedRecording` on `handleRegenerateSoap` `applied` (preventing silent V2 overwrite in `EditorTab`), guarded `Cmd+Enter` during active pipelines, and surfaced regenerate errors via toast; stopped `syncNow()` from suppressing `recording-updated` refreshes; detected soft-deleted auto-trashed recordings in `handleRetentionUpdated`; restricted `handleRemoteUpdate` selection-clearing to true missing/trashed errors; added busy guard + `preservation_failed` → `draft_retained` transition on Retry Save Draft; eliminated post-upload and `auto_generate_soap` cancel dead-ends; fenced `generatedDrafts.apply()` against mid-apply patient switches; gated `AudioStore` transitions with `_busy` + monotonic `transitionEpoch` + post-init `listenerEpoch`.
- **CI & dependencies:** Fixed Linux `posix_fsync` dead-code lint, serialized `vocabulary_corrector` cache tests, added `ETXTBSY` spawn retry in `cohere_provider`, and updated `windows-sys` (`0.101.0`), `lopdf` (`0.48.0`), and Cargo/GitHub Actions dependencies.

## [0.96.5] — 2026-12-24 — Linux local OS read-aloud TTS in Translate

### Added
- **Runtime-probed Linux local OS speech synthesis (`crates/tts-providers/src/linux_tts.rs`, `crates/tts-providers/src/local_tts.rs`, `crates/tts-providers/Cargo.toml`, `src-tauri/Cargo.toml`):**
  Enabled `local-tts` on Linux builds without pulling in `tts` or `libspeechd` (`speech-dispatcher-sys`) at compile or link time (keeping Linux builds and AppImages portable). Probes installed local speech engines at runtime in order `spd-say` → `espeak-ng` → `espeak` (with bounded 5 s probe timeouts), parses voice tables and normalizes Mandarin (`cmn`/`zh-cmn` → `zh-CN`) for strict matching across all 16 Translate languages, delivers text strictly via `stdin` (never CLI argv) with `stdout`/`stderr` redirected to `/dev/null` and `spd-say -e` inline `!-!` SSIP escapes neutralized, supports non-blocking playback with instant `stop()` / `Drop` cleanup, and returns an actionable install hint (`espeak-ng` or `speech-dispatcher`) when no Linux engine is present without caching initialization failure.

### Fixed
- **Translate tab Linux read-aloud UI (`src/lib/pages/TranslateTab.svelte`, `src/lib/pages/TranslateTab.test.ts`, `src/lib/stores/translation.test.ts`):**
  Removed the obsolete Linux suppression of the `" (or hear, with 🔊)"` welcome hint, improved `.error-banner` wrapping for multi-line missing-engine install instructions, and added unit tests covering Linux read-aloud rendering and error/retry recovery.
- **CI Linux TTS lint coverage (`.github/workflows/ci.yml`):**
  Removed the obsolete `libspeechd-dev` install from the Linux `lint` job and lint-gated both the default stub and `--features local-tts` builds of `medical-tts-providers`.

## [0.96.4] — 2026-12-24 — Codebase-wide stability hardening

Addresses all 41 verified findings (plus 2 library-only items) from a full
stability audit across storage/backup, audio/AI/STT providers, Office Sharing
and SSE sync, Tauri app lifecycle/subprocesses, and the Svelte 5 frontend:

### Fixed
- **Content sync, Office Sharing, SSE & Tailscale resilience (`src-tauri/src/commands/content_sync.rs`, `sse_sync.rs`, `office_api_client.rs`, `sharing_vocab_api/`, `commands/sharing/`, `crates/sharing/`):**
  Eliminated infinite tight pull/push sync loops and SSE broadcast storms under clock skew by reporting clamped cursors from `advance_cursor` and capping pages per round; committed `set_pending_audio_uploads` and `set_push_cursor` atomically in a single `IMMEDIATE` transaction; fixed `content_audio_get_handler` re-entrant `r2d2` pool checkout and dropped the DB connection before disk I/O and decryption; hardened `content_audio_put_handler` with `sync_file` before rename, atomic reservation scoping, and HTTP 503 on busy; bounded `tailscale status --json` subprocesses with timeouts and `.kill_on_drop(true)` without holding `readiness`/`info`/`sharing` locks across awaits; fixed `parse_tailscale_status_peers` for empty `DNSName` / address-less peers; derived `WhisperSupervisor::reclaim_port` process filters from `cohere_binary` with `-n -P` / bounded subprocesses / SIGKILL escalation; added 45 s `read_timeout` and post-reconnect catch-up sync to SSE sync plus lag recovery in mobile job events; switched `context_templates` RMW to `IMMEDIATE` transactions; added partial-start cleanup in `SharingService` and `Drop` + pre-unregister `ServiceInfo` construction in `MdnsAdvertiser`.
- **SQLite pool, transactions, migrations & crash-safe backup durability (`crates/db/`, `crates/backup/`, `crates/rag/`):**
  Moved `PRAGMA busy_timeout=5000` ahead of `PRAGMA journal_mode=WAL` in `apply_pragmas`; replaced raw `BEGIN`/`SAVEPOINT` blocks in `recordings.rs`, `migrations/mod.rs`, `commands/audio.rs`, and `commands/recordings.rs` with `unchecked_transaction_immediate` / RAII rollback drop guards (and `.optional()?` in `RecordingsRepo::update`) to eliminate `r2d2` pool poisoning and `SQLITE_BUSY_SNAPSHOT`; made backup `agent.rs`, `status.rs`, `store.rs`, `source_remote.rs`, and `remote_retention.rs` writes crash-safe via temp + `sync_file` (`F_FULLFSYNC` -> `fsync` fallback for macOS SMB/external mounts) + rename + dir sync with RAII temp cleanup; propagated errors in migrations `m016` and `m010`; replaced `OnceLock` error latching in `GraphSearch::ensure_tables` with retryable initialization.
- **Audio capture/conversion, AI streaming timeouts, diarizer caches & Whisper FFI (`crates/audio/`, `crates/ai-providers/`, `crates/stt-providers/`, `crates/processing/`, `crates/agents/`, `src-tauri/src/commands/transcription/inner.rs`):**
  Stored `cpal::Stream` as `Option` in `CaptureHandle` and paused/dropped it before `stop_flag` + `drain_thread.join()` to eliminate stop/cancel/quit livelocks and trailing-audio loss; removed blocking locks and logging from real-time `cpal` callbacks and replaced the probe `mpsc` with a bounded ring buffer; rewrote `convert_to_wav()` to stream directly to `WavWriter` in O(1) RAM with positive rate/channel validation and a 4 GiB RIFF ceiling; fixed `ThinkStripStream` to pass intermediate `StreamChunk::Usage` frames without disabling `<think>` stripping and bounded `Undecided` / `PrefillRetryStream` whitespace buffers; added explicit timeouts to `list_models`, `complete_stream` headers, and `diar_refine` (with cancellable P5 refinement entrypoints wired to `cancel_token`); mirrored `Arc::strong_count` idle-eviction and cold-load coalescing in diarizer ONNX caches; checked negative `full_n_segments()` in `WhisperTranscriber`; bounded `top_k` and offloaded sync search via `spawn_blocking` in `RagSearchTool`.
- **Tauri lifecycle, subprocesses, cancellation & edit coordinator (`src-tauri/src/screen_capture.rs`, `edit_coordinator.rs`, `edit_frontier.rs`, `commands/{models,quit,pipeline,generation/soap,edit_barrier,audio,translation}.rs`):**
  Released `sharing_lifecycle` before Cohere download/extraction, moved owned download slot guards into the spawned task, and cancelled active model downloads and letter writers in `quit::settle_recoverable`; added `.kill_on_drop(true)` to `screencapture`/`slurp`/`grim` and awaited `child.kill()` before shredding macOS capture files; wrapped the X11/Windows selection overlay in an RAII `Drop` guard with stale-window cleanup and `spawn_blocking` monitor enumeration; drove Stage 2 SOAP via `generate_soap_with_cancel` instead of dropping the future in `select!`; zeroized/cleared settled plaintext payloads and indexed target sequences in `EditCoordinator`; awaited `ClosingLease::resume()` before releasing `ExitGate` and delayed `LOG_GUARD` flush until `window.destroy()` succeeds; re-checked `exit_committed()` under `recording_active` and offloaded `resolve_recordings_dir` to `spawn_blocking`.
- **Frontend state resilience, lifecycle & race safety (`src/lib/stores/settings.svelte.ts`, `src/lib/pages/RecordTab.svelte`, `src/lib/components/`):**
  Preserved live app state on post-boot `settings.load()` errors (setting `loadError` only during initial boot) and fenced `load()`/`applyCommitted()` against queued `save()`/`updateField()` writes via `loadEpoch`; fixed `BackupWizard` `printBusy` wedge, re-entry, and listener cleanup; fenced `RecordTab` SOAP regeneration (`runId`, `destroyed`, `activePipelineRecordingId`), auto-SOAP `processLaunching`, and `handleUploadAudio` (`importing`, active capture, `encounterEpoch`); fixed `spellchecker.ts` post-crash worker recovery and `onmessageerror`; fixed listener/timer leaks, stale async races, and unhandled rejections in `ClientPair`, `VocabularyDialog`, `ConditionChips`, `ServerStatus`, `RsvpReader`, `About`, `SttRemoteSection`, `RecordingStorage`, and `TranscriptionLanguage`.

## [0.96.3] — 2026-12-24 — Chat, chart-review RAG, OCR & UI hardening

Addresses all verified findings from an end-to-end security, clinical-safety,
backend-streaming, chart-review RAG, OCR-ingestion, and frontend-UX audit of
FerriScribe's Chat pipeline (PR #214):

### Security
- **Untrusted-document prompt sanitization & authority framing (`src-tauri/src/commands/chat/prompt.rs`, `chat_docs/query.rs`):**
  Sanitized attached document contents via `sanitize_prompt`, stripped control/delimiter characters from filenames, neutralized close tags case-insensitively (`</untrusted_document>` / `</untrusted_document_excerpt>`), and appended trailing authority guardrails after all document sections in both stuffing and chart-review retrieval modes.
- **PHI-safe tracing & in-memory index lifecycle (`crates/processing/src/ocr/`, `src-tauri/src/commands/chat/`, `chat_docs/`):**
  Eliminated raw parser, OS path, and panic `Display` strings from OCR and chat tracing logs (logging static error categories, counts, and lengths only); added monotonic epoch + install-generation guards (`clear_doc_index`) so clearing chat or removing document chips immediately drops PHI indexes and prevents stale in-flight builds from overwriting or resurrecting cleared indexes.
- **Safe zero-HTML Markdown rendering (`src/lib/components/SafeMarkdown.svelte`):**
  Added a zero-dependency, AST-rendered Svelte Markdown component for assistant replies using plain Svelte nodes with zero `{@html}`, raw HTML rendered as literal text, and `javascript:`/`data:` links and remote images neutralized to preserve strict CSP and zero phone-home.

### Fixed
- **Backend chat streaming, timeouts, cancellation & provider dispatch (`src-tauri/src/commands/chat/`, `providers.rs`, `quit.rs`, `state.rs`, `crates/ai-providers/`, `crates/agents/`):**
  Eliminated duplicate `chat-done` emissions, preserved actual `finish_reason` via `StreamChunk::FinishReason` (flagging `"length"` truncations), scoped `chat_cancel_stream` by `stream_id` with monotonic `u64` slot ownership and RAII cleanup guards, added first-chunk (`600 s`) and mid-stream idle (`120 s`) stream timeouts plus throttled PHI-safe `chat-thinking` / `chat-indexing` / `chat-retrieval-mode` / `chat-reset` events, fixed `list_models(Some(provider))` and chat commands to use `capture_exact_ai_dispatch` (no silent active-provider fallback), locked `set_active_provider` under `cohere_settings_lock` + `ai_generation`, fixed `trim_history` to drop orphaned leading `assistant` turns, wired `AgentOrchestrator` cancellation and tool-output caps, offloaded `IcdLookupTool` via `spawn_blocking`, and modularized `commands/chat/`.
- **Chart-review RAG & batched embeddings (`src-tauri/src/commands/chat_docs/`, `crates/rag/`, `crates/db/src/vectors.rs`):**
  Fixed Turn 2+ BM25 topic-switch burial with weighted RRF and Unicode `to_lowercase()`, batched `/v1/embeddings` requests (32/POST with single-item fallback) and progress callbacks, scoped `chunks_fts_update` and added `VectorsRepo::update_embeddings` to avoid redundant FTS re-indexing, added `bm25_only` cooldown reuse + in-place recovery probe + SHA-256 bearer-token rotation invalidation, moved chunking into `spawn_blocking`, fixed `dedupe_names` suffix collisions and `compose_retrieval_query` current-question budgeting, and modularized `commands/chat_docs/`.
- **OCR ingestion, bounds & lazy rendering (`crates/processing/src/ocr/`, `src-tauri/src/commands/ocr.rs`):**
  Added `path` and `error` fields to `OcrPageResult` with accurate failed-page accounting, short-circuited and propagated `AppError::EndpointOffline` on scanned PDF/TIFF loops, added `ocr_cancel` + quit cancellation, switched PDF/TIFF pages to lazy single-page in-RAM rendering with 4096 px / 20 MP rasterization bounds, moved file validation/reads to `spawn_blocking` using `open_readonly_nofollow` + bounded reads, added XLSX zip-bomb/output caps, handled DOCX `<w:br/>`/`<w:cr/>`/`<w:tab/>`, validated/downscaled non-TIFF image headers before base64 encoding, and modularized `ocr/` delegating private FS ops to `medical_security::secure_fs`.
- **Frontend Chat & OCR UX, reliability & accessibility (`src/lib/pages/ChatTab.svelte`, `src/lib/stores/chat.svelte.ts`, `src/lib/composables/useOcr.svelte.ts`, `src/lib/components/{ChatMessage,OcrDropZone}.svelte`, `src/lib/api/{chat,ocr,invokeWithOfflineHandling}.ts`):**
  Propagated edited `ocrTextOverride` edits/redactions into `ChatStore.documents`, wired chip `×` removal to `chatClearDocuments()`, decoupled local teardown from `chat_cancel_stream`, added Stop button + overlay-aware `Escape` cancel + editable textarea during streaming, preserved active streams across tab switches, fixed `OcrPageResult` path matching (eliminating same-basename batch drop collisions), fixed `EndpointOfflineDialog` `{ recordingSaved: false }` and Retry abort queue, fixed UTF-8 byte threshold parity, >200k history sliding window, IME `Enter` guard, `rAF` auto-scroll, and ARIA accessibility (`role="log"`, `aria-busy`, labels, `prefers-reduced-motion`).

## [0.96.2] — 2026-12-23 — Backup capacity probe on >4 TiB macOS SMB shares & DB-scoped audio sizing

### Fixed
- **macOS 64-bit free-space probe (`crates/backup/src/coverage.rs`, `src-tauri/src/commands/backup.rs`):**
  Replaced `fs2::available_space()` (POSIX `statvfs`, whose 32-bit `f_bavail` on macOS silently wraps modulo 2^32 on >4 TiB SMB/NAS shares with 1 KiB block sizes) with `medical_backup::coverage::available_space()`, using 64-bit `libc::statfs` (`f_bavail * f_bsize` with checked arithmetic) on macOS and delegating to `fs2::available_space()` on other platforms. Wired both `FsCapacityProbe` and the Backup UI destination probe (`probe_destination_inner`) to the shared helper.
- **DB-scoped audio capacity estimation & per-copy accounting (`crates/backup/src/snapshot.rs`):**
  Kept fail-fast probe and DB-only capacity gating before `VACUUM INTO`, then scoped audio capacity estimation to DB-referenced `want_capture` rows via a shared `MembershipRow::capture_path` resolver instead of summing every unreferenced file in `recordings_dir`. Added retained-blob + next-copy capacity accounting inside the capture loop so externally grown or same-length replaced shared-path files cannot bypass the budget while preserving unchanged shared-path deduplication.

## [0.96.1] — 2026-12-23 — Translation pipeline hardening (PHI safety, clinical accuracy, capture lifecycle, sharing & UX)

Addresses all verified findings from an end-to-end security, clinical-accuracy,
backend-lifecycle, and frontend-UX audit of FerriScribe's live translation
pipeline:

### Security
- **Suppress `tts` crate trace logging (`src-tauri/src/lib.rs`):**
  Added `build_env_filter_from` to strip explicit `tts`/`tts::*` overrides from `RUST_LOG` and unconditionally append `tts=off`, preventing upstream `tts-0.26.3`'s `log::trace!("speak({}, {})", ...)` from writing spoken PHI to logs even under `RUST_LOG=trace`.
- **Private `0700`/`0600` utterance WAV handling & sweep durability (`crates/audio/src/capture.rs`, `src-tauri/src/commands/translation.rs`, `src-tauri/src/sweeps.rs`):**
  Created `data_dir/translation` via `ensure_private_dir` (`0700`) inside `spawn_blocking`, added `start_capture_private` (`0600` + `O_CREAT | O_EXCL` refusing existing files and symlinks), held `recording_active = true` and `active_translation_wav` until *after* `spawn_blocking` stops the stream and shreds the WAV on every exit path, and updated `translation_wav_sweep` to shred crash leftovers immediately at boot and periodically in-session.
- **Redact raw AI HTTP error bodies (`crates/ai-providers/src/openai_compat/methods.rs`):**
  Replaced 200-char raw response body echoes on HTTP errors with `format_http_error`, emitting only validated ASCII `error.type`/`error.code` identifiers or plain HTTP status codes.

### Fixed
- **Core AI translation accuracy, thinking control & truncation (`crates/ai-providers/`, `crates/translation/`, `crates/core/`):**
  Fixed `strip_leading_think_block` and `ThinkFilter` to strip prompt-injected `</think>` and `<thought>` blocks case-insensitively; cleared `reasoning_effort` on `AssistantPrefill` servers (LM Studio / oMLX) with automatic one-shot retry without prefill on template rejection or empty output; exposed `finish_reason` on `CompletionResponse` and optional per-request `timeout` (`60 s` for translation) on `CompletionRequest`; surfaced `finish_reason == "length"` truncations and reasoning-token exhaustion accurately without hardcoded `"LM Studio"` wording; hardened `AiTranslationProvider::translate` with full language names, `<source_text>` delimiters with escaping, and anti-injection rules; added `UrlCache::invalidate_url` for immediate LAN→Tailscale failover on `EndpointOffline`; expanded `supported_languages()` to 16 languages (`+el, nl, pl, vi`) to match onboarding.
- **Backend session isolation, capture slot, TTS, STT & Office Server sharing (`src-tauri/src/commands/`, `crates/tts-providers/`, `crates/stt-providers/`, `crates/sharing/`):**
  Protected the full capture-stop → WAV → STT → LLM → history-push pipeline with an atomic RAII `InFlightGuard` (`Arc<AtomicUsize>`) and snapshotted `(source_lang, target_lang)` to eliminate cross-patient contamination; replaced `Option<TranslationCapture>` with `TranslationCaptureSlot` (`Idle`/`Starting`/`Active`), added `translation_capture_cancel`, and exposed active capture status in `translation_get_session` for reload recovery; fixed BCP-47 subtag-boundary voice matching (`ko`≠`kok-IN`, `es`≠`est-EE`, `ar`≠`arn-CL`); initialized `LocalTtsProvider::try_new()` on the dedicated OS TTS thread under `catch_unwind` with voice caching, `TtsProvider::stop()`, and strict voice-error reporting (no sticky-voice fallback); wired Whisper hallucination filtering, `CaptureHealth` checks, `6,000`-char / `500`-entry bounds, local/remote Cohere parity, `delete_local_model` cache eviction, and `default_translation_model`/`translation_model` across sharing pairing, provider switching, unpair, and capability filtering.
- **Frontend cross-tab safety, state races, RTL/a11y & clinical UX (`src/lib/pages/TranslateTab.svelte`, `RecordTab.svelte`, `StatusBar.svelte`, `EndpointOfflineDialog.svelte`, `AiRemoteSection.svelte`, `src/lib/stores/translation.svelte.ts`, `src/lib/api/translation.ts`, `src/App.svelte`):**
  Switched `captureStop` to raw `invoke` (preventing non-idempotent offline Retry loss) and made `EndpointOfflineDialog` copy context-aware for ephemeral utterances; guarded `RecordTab` / Spacebar against active translation capture so patient context is never wiped and added live translation indicators to `StatusBar`; fixed equal-language/unmount select desync via local drafts, reactive `_busy` with typed-input preservation, `clear()` calling `captureCancel()`, `initPromise`/waveform/progress lifecycle guards, `App.svelte` teardown, wall-clock elapsed timing, RTL `dir="auto"`/`lang`, narrow-viewport wrapping, Cohere upfront warning, Swap Languages, Cancel Capture, language-labeled talk buttons, `AiRemoteSection` `translation_model` warnings, and new `TranslateTab.test.ts` + `RecordingHeader.test.ts` suites.

## [0.96.0] — 2026-12-22 — Desktop document export, cancellable generation, hybrid OCR, Chart Review RAG, & security/architecture hardening

Delivers three coordinated engineering sprints plus an adversarial bug-review
hardening pass across security, clinical workflows, frontend UX, backend
architecture, and CI gates:

### Added
- **Desktop PDF, DOCX & FHIR export UI (`crates/export/`, `commands/export.rs`, `ExportDocumentMenu.svelte`, `EditorTab.svelte`):**
  Wired an Export menu (`Export PDF`, `Export DOCX`, and `Export FHIR` on SOAP) into `EditorTab` with OS save dialog, Rust-side atomic `0600` file writes (`file_path`), `synopsis`/`peer_discussion` export parity, `patient_name` headers and structured `metadata.icd_codes` billing-code sections on SOAP renders, FHIR R4 `Patient` (with ISO `birthDate` validation) + `Condition` / `Encounter.diagnosis` resources, unsaved-edit export gating, and pre-dialog prop snapshotting.
- **End-to-end cancellation for all five recording document generators (`state.rs`, `commands/generation/`, `commands/pipeline.rs`, `commands/quit.rs`, `GenerateControls.svelte`, `GenerateTab.svelte`, `generation.svelte.ts`):**
  Upgraded `AppState::generation_locks` to `HashMap<String, CancellationToken>`, added `cancel_generation`, switched all five generators (`soap`, `referral`, `letter`, `synopsis`, `peer_discussion`) onto cancellable streaming with atomic pre-publish fencing, distinct `"cancelled"` status handling across pipeline/mobile/UI, quit-time cancellation, and monotonic `runId` fencing in the frontend store.
- **Pinned self-signed TLS foundation for Office Server (`crates/sharing/src/tls.rs`, `qr.rs`, `auth_proxy.rs`, `orchestrator.rs`, `sharing_vocab_api/mod.rs`, `commands/sharing/lifecycle.rs`):**
  Added persistent `0700`/`0600` ECDSA P-256 TLS identities, synchronous-drop non-HOL-blocking `TlsListener` preserving `ConnectInfo<SocketAddr>` via `.tap_io`, constant-time SHA-256 DER-pinned `ServerCertVerifier`, backward-compatible QR `tf` fingerprint encoding/decoding, and `FERRISCRIBE_OFFICE_TLS=1` opt-in activation until client-side HTTPS pinning lands.
- **Unified `OfficeApiClient` & shared SSE sync loop (`office_api_client.rs`, `commands/sse_sync.rs`, `*_remote.rs`):**
  Consolidated the five drifted `*_remote.rs` clients onto a single `OfficeApiClient` (consistent `invalidate_base_url()` LAN↔Tailscale failover, shared `Policy::none()` SSE client, typed `RemoteError::AudioNotFound` replacing prose matching) and unified cancel-aware SSE reconnect loops across `conditions`, `user_dictionary`, and `content_sync`.

### Security
- **HTTP redirect blocking (`Policy::none()`) across all PHI- and bearer-carrying HTTP clients:**
  Enforced `reqwest::redirect::Policy::none()` on `AppState::http_client`, `OpenAiCompatibleClient`, `auth_proxy`, `discovery`, `OfficeApiClient` SSE, and `EmbeddingGenerator` with 307/308 wiremock regression tests.
- **Tailscale/loopback peer-IP gate on Office Server `:11437` PHI routes (`sharing_vocab_api/mod.rs`):**
  Added fail-closed `require_tailscale_or_loopback_peer` (`127/8`, `::1`, `100.64/10`, `fd7a:115c:a1e0::/48`, `::ffff:*`) outer to bearer auth on `/v1/content/*`, `/v1/recordings/*`, `/v1/jobs/*`, and `/v1/recordings/{id}/generate/*` while keeping non-PHI routes reachable on LAN.
- **Private `0700` backup restore drill staging (`crates/backup/src/{drill,job,main}.rs`, `commands/recovery.rs`):**
  Moved all production restore drills and job re-pull staging out of shared `/tmp` into `data_dir/.drill-scratch` (`0700`), gated ambient-temp helpers behind `#[cfg(test)]`, added exclusive-probe sweeping with recursive activity timestamps, and closed unlock-before-delete / lock-inode races.
- **Cached native binary integrity verification (`crates/processing/src/ocr/mod.rs`, `crates/sharing/src/whisper_supervisor.rs`):**
  Enforced `0700` non-symlink cache directories, `0600` integrity receipts bound to compiled-in version + archive SHA-256, `verified_file` checks before every `libpdfium` `dlopen` and `whisper-server` spawn, staged download/verification prior to replacing cached binaries, and legacy-upgrade migration.

### Fixed
- **Hybrid PDF, multi-page fax TIFF, & reasoning-VLM OCR (`crates/processing/src/ocr/{mod,tiff_pages}.rs`):**
  Added per-page native text extraction with per-page error isolation and `<50`-char density checks for selective pdfium OCR, bounded multi-page TIFF frame decoding (with 50-page cap, truncation notice, and corrupt trailing-IFD resilience), `REASONING_EFFORT_DISABLE` on OCR requests, offline sparse-page notices, and `spawn_blocking` offload for `libpdfium` verification/load.
- **Chart Review RAG on Office Server & missing embeddings (`crates/rag/src/embeddings.rs`, `commands/chat_docs.rs`, `commands/chat.rs`):**
  Resolved embeddings from the active/paired provider endpoint + bearer token, indexed SQLite FTS5 first inside `spawn_blocking` with graceful BM25-only fallback, prioritized current-turn question terms in BM25 fallback, and keyed `ChatDocIndex::matches` on `(host, model, has_bearer_token)` + `!bm25_only`.
- **SOAP postprocessor fenced blocks & `* ` bullets (`crates/processing/src/soap_generator/postprocess.rs`, `markdown.rs`):**
  Replaced destructive fenced-code stripping with an iterative line-oriented fence unwrapper (preserving clinical text inside single-line, nested, and unclosed fences) and constrained italic `*...*` stripping to single-line non-bullet spans.
- **Record → SOAP live progress & backend Tokio offloading (`pipeline.svelte.ts`, `PipelineStatus.svelte`, `sharing_vocab_api/`, `state.rs`, `commands/{providers,sharing}/`):**
  Restored live streaming SOAP throughput stats in `PipelineStatus`, removed 22 redundant synchronous `authorize()` calls on Tokio workers and hoisted `with_conn`, removed redundant `KeyStorage::open` in `init_stt_providers_with_keys`, offloaded Keychain/provider init to `spawn_blocking`, completed `PairingCache` adoption without negative-caching transient errors, and hardened `rollback_pair_mutation`.
- **Frontend UX, accessibility & CI/test gates (`App.svelte`, `EndpointOfflineDialog.svelte`, `PatientContextNotesTab.svelte`, `RsvpSectionPicker.svelte`, `RecordingCard.svelte`, `vitest.config.ts`, `.github/workflows/`):**
  Scoped `.selected-recording-banner` to recording-bound tabs, removed duplicate `StatusBadge` polling, fixed modal z-index / Space-to-record context wipe / focus-stealing / nested buttons / stale template overwrite, wired `medical-backup --tests` + `diagnostic_output_f2` + `a2993_author_proof` + `npm audit` into CI, dropped stale `quick-xml` audit ignores, aligned `release.yml` to Node 24, deleted `probe-keyring.yml`, ratcheted frontend coverage floors (global lines 25% → 78%), and added 16 unit tests across previously untested command modules.

## [0.95.1] — 2026-12-21 — Letter writing pipeline hardening (export, clinical safety, streaming, freshness & UI isolation)

Fixes all P0/P1 bugs and coupled P2 edge cases uncovered in an end-to-end audit
of FerriScribe's standalone Letter Writer and recording-based Letter pipelines:

### Fixed
- **PDF & DOCX letter export (`crates/export/src/pdf.rs`, `docx.rs`, `commands/export.rs`):**
  Split document lines before WinAnsi mapping so PDF exports no longer replace newlines with `?`, added ASCII/Latin-1 transliteration for clinical Unicode (`≥`, `≤`, `−`, `μ`, `α`, `β`, `→`, `↑`, `↓`), scoped `S:/O:/A:/P:` header styling strictly to SOAP notes, switched export header dates to `Local`, rejected empty/whitespace bodies, and stripped XML-illegal C0 control characters in DOCX.
- **Clinical safety, sanitization & markdown stripping (`crates/processing/`, `m027_harden_builtin_letter_audiences.rs`):**
  Added letter-safe anti-fabrication guardrails to built-in letter/referral/letter-writer prompts and updated unmodified seeded audiences via migration `m027` (removing hardcoded ICD-10/CPT demand in Insurance Company and ungrounded cost justification in Tax Authority); fixed `strip_markdown` list/code-fence corruption; normalized CRLF and stripped `\0` before `DANGEROUS_PATTERNS` while preserving legitimate EHR `"override:"` text; delimited `<source_document>` before writer instructions; fixed blank `user_template`/custom-prompt fallbacks and single-pass placeholder substitution.
- **Backend generation, cancellation, freshness & Letter Audiences (`src-tauri/src/commands/generation/`, `letter_audiences.rs`, `crates/db/src/letter_audiences.rs`):**
  Fixed `RetryReservation::mark_pre_inference()`/`enter_publication()` across letter/referral/synopsis/peer-discussion so Quit/Restart is not blocked during inference; upgraded standalone `generate_letter_from_document` to streaming with idle/first-chunk timeouts, `letter-writer-progress` events, concurrency locking, `cancel_letter_writer`, and char-based caps; hardened `upsert_letter_audience` against fake/overwritten built-ins and uncapped prompts; updated `letter_input_digest` to hash resolved audience content and exclude irrelevant settings; removed spurious transcript capture on letter generation.
- **Frontend Letter UX, cross-recording isolation & accessibility (`GenerateTab.svelte`, `GenerateControls.svelte`, `LetterWriterTab.svelte`, `LetterAudiences.svelte`, `App.svelte`):**
  Fixed default Patient audience UUID lookup, deleted-audience revalidation, and added a `"Default (Custom / Specialty Prompt)"` dropdown option plus Prompts precedence notice; isolated generation spinner/errors/Retry/conflict-draft reloads per recording ID; locked `LetterWriterTab` output and `OcrDropZone` during generation with live progress and Cancel; fixed `Cmd/Ctrl+Shift+R` RSVP routing on `LetterWriterTab`; hardened `LetterAudiences` settings error/edit states, keyboard focus outlines, dark input contrast, and PHI-safe `sanitizedErr` logging.

## [0.95.0] — 2026-12-21 — Dark default theme & dark-themed onboarding

Defaults new installs to the dark theme across native window chrome, pre-paint
hydration, and application settings, and renders the onboarding wizard and
terms gate consistently in dark mode with WCAG-compliant contrast.

### Changed
- **Dark theme as the default (`crates/core/src/types/settings.rs`, `src-tauri/tauri.conf.json`, `src-tauri/src/lib.rs`, `public/theme-init.js`, `src/lib/stores/theme.svelte.ts`, `src/lib/stores/settings.svelte.ts`, `GeneralBasics.svelte`):**
  Changed `Theme::default()` from `System` to `Dark`, defaulted the main Tauri window to `"theme": "Dark"` with `"backgroundColor": "#1a1b1e"` to eliminate pre-paint white flash on startup, updated recovery/fatal boot fallback and pre-paint `theme-init.js` to default to `'dark'`, and preserved explicit `'light'` and `'system'` user preferences with live `matchMedia` tracking.
- **Always-dark onboarding & first-run gate (`OnboardingWizard.svelte`, `TermsGate.svelte`, `src/app.css`, `src/lib/components/onboarding/Step*.svelte`):**
  Scoped `data-theme="dark"`, `color-scheme: dark`, and `color: var(--text-primary)` on `OnboardingWizard` and `TermsGate` so onboarding always renders dark-themed (including when re-opened from Settings while the app is in Light mode), removed hardcoded color literals, upgraded low-contrast input/button borders to `--border-input` (≥ 3:1), and aligned `StepBackup` and step callout surfaces with dark theme tokens.

## [0.94.2] — 2026-12-21 — Stop-to-transcribe busy race, background boot sweeps & typed unlink diagnostics

Fixes three field reliability issues observed on v0.94.1 (#209):

### Fixed
- **Stop-recording → transcription/SOAP immediate "busy with maintenance" error (`commands/transcription/inner.rs`):**
  `stop_recording` spawns background encryption that holds `ArtifactAccess::Mutation` for several seconds while encrypting and verifying the WAV, causing the immediately triggered `process_recording` pipeline to fail on a single non-blocking `ArtifactAccess::Capture` attempt and require a manual Retry. Added a bounded, cancel-aware async wait (`load_audio_data_guarded_with_retry`) that sleeps outside `spawn_blocking`, wakes immediately on Cancel/Quit, re-verifies active recording state and any relocated audio path under the acquired `Capture` lease, and preserves full finalized ciphertext SHA-256 verification.
- **Slow startup blocking on boot file sweeps (`state.rs`, `sweeps.rs`, `lib.rs`, `commands/recordings.rs`, `commands/audio.rs`):**
  Moved the seven boot file sweeps (`encryption_pending_sweep`, `pending_file_removals_sweep`, `orphaned_wav_sweep`, `orphaned_enc_sweep`, `translation_wav_sweep`, `capture_tmp_sweep`, `orphaned_transcripts_sweep`) out of synchronous `AppState::initialize` into a background startup task serialized with the retention sweeper via `AppState::file_sweep_lock`, while hardening import encryption idempotency, orphan `.enc` live-ownership revalidation, and bounded same-session retry on busy encryption.
- **Misleading cleanup `unlink_failed` / `io_kind="other"` warnings (`crates/db/src/file_identity.rs`, `cleanup_drain.rs`, `phi_safe_log.rs`):**
  Introduced typed `UnlinkError` and distinct PHI-safe log categories with numeric `os_errno` so genuine OS unlink errors are distinguished from post-unlink link-count/stat verification checks while preserving fail-closed durable `Pending` retries.

## [0.93.1] — 2026-12-16 — Backup SMB durability, recovery sheet printing & AI stream stall fixes

Fixes three user-facing reliability bugs across backup anchor promotion on network
drives, macOS in-app recovery sheet printing, and local LLM SOAP generation
streams, alongside dependency and CI maintenance since v0.93.0.

### Fixed
- **Backup anchor promotion on SMB and external drives (`crates/backup` `retention.rs`, `store.rs`, `remote_retention.rs`):**
  On macOS `smbfs` and other non-APFS volumes, `File::sync_all()` (`F_FULLFSYNC`)
  returns `ENOTSUP` (os error 45) on directory descriptors, causing durable anchor
  promotion to fail after a verified backup drill. `sync_dir` and `sync_file` now
  fall back to POSIX `fsync(2)` when `F_FULLFSYNC` is unsupported (degrading
  directory sync cleanly on filesystems that lack directory `fsync`, while still
  failing closed on real I/O errors), and pre-rename temp files are cleaned up on
  write failure.
- **False 120s AI streaming stall timeouts during reasoning and prompt prefill (`crates/ai-providers` `wire.rs`, `methods.rs`, `think.rs`, `src-tauri` `generation/stream.rs`):**
  - Deserialized `delta.reasoning` (Ollama `/v1/chat/completions` and newer
    OpenAI-compatible servers) and `delta.thinking` alongside
    `delta.reasoning_content` as length-only `ReasoningDelta` progress events.
  - Emitted length-only `ReasoningDelta` events from `ThinkStripStream` while
    stripping inlined `<think>…</think>` blocks so active reasoning resets the
    idle timer and updates live token progress without leaking reasoning text.
  - Separated `STREAM_FIRST_CHUNK_TIMEOUT` (600s for cold model load, queued
    requests, and long transcript prefill) from the 120s mid-stream idle timeout.
- **In-app recovery sheet printing (`BackupWizard.svelte`, `app.css`, `capabilities/default.json`):**
  Granted `core:webview:allow-print` on the main window, awaited `window.print()`
  promises to surface IPC errors, portaled the print sheet directly under
  `document.body` so `@media print` hides `#app` cleanly without modal clipping,
  and extended fallback cleanup while clearing on step change.

### Maintenance
- Upgraded `rusqlite` to 0.43 (`r2d2_sqlite` 0.38), `rcgen` to 0.14, and applied
  Dependabot and CI fixes (`#198`, `#199`).

## [0.93.0] — 2026-12-13 — Guided in-app backup restore, plain-English backup UX & live progress

Completes Backup UX & Usability Waves 1 and 2: turns disaster recovery into a
guided in-app workflow (USB/folder and HTTPS Backup Server with optional Clinic
IT trust export / custom CA), clarifies backup health across the app, adds
standalone key verification and non-destructive test restore tools, enables
direct in-app recovery sheet printing with local cleanup, and streams live
backup progress phases.

### Added
- **Guided in-app Restore Wizard & Maintenance Restore Mode (`RestoreWizard.svelte`, `commands/recovery.rs`, `lib.rs`, `main.rs`):**
  - 3-step guided restore flow supporting both USB/folder backups and HTTPS
    Backup Servers (including optional Clinic IT trust export `.json` or custom
    CA `.pem` import via checked TLS constructors with no redirects).
  - Wired across all 4 entry points: Maintenance Restore Mode (`--restore-mode`
    / `.enter-restore-mode` sentinel), `DatabaseRecoveryDialog` (preserving
    `already_held` restrictions), `FatalErrorDialog`, onboarding `StepWelcome`,
    and Settings → Backup.
  - Expiring in-memory `RestoreSessionStore` (15-min TTL with active timed
    eviction, opaque `sessionId`, `zeroize`-backed key/token buffers) so secrets
    never round-trip from JS on Step 3 or touch disk during restore handoff.
  - Lease-bound `restore_with_transition_with_admission` revalidating live
    destination contents and residual keychain state under `ExclusiveMaintenance`
    before placement, with ordered `--relaunch-after-pid` shutdown/relaunch
    handoff and native Quit / window-close protection while restore is active.
- **Standalone verification, direct print & local cleanup (`Backup.svelte`, `BackupWizard.svelte`, `commands/backup.rs`):**
  - **"Check my recovery key"** modal verifying `.escrow`/`.txt` files or typed
    64-hex keys (+ optional 16-char check code) in constant time.
  - **"Test restore"** button running a non-destructive restore drill in a
    liveness-locked private scratch dir while FerriScribe stays open.
  - Direct in-app **"Print recovery sheet"** (`@media print` isolation,
    escaped `<pre>`, `afterprint`/fallback/unmount cleanup) plus optional
    post-confirmation local removal of both `.txt` and `.escrow` artifacts via
    non-following descriptor/handle-verified deletion.
- **Global backup health alerts & plain-English backup UX (`StatusBar.svelte`, `BackupHealthBanner.svelte`, `Backup.svelte`, `BackupWizard.svelte`):**
  - Shared `backupStatusStore` with live StatusBar pill, dismissible top health
    banner, plain-English failure remediation guidance, 1-click inline folder
    change, macOS daily schedule time editor, 1-click sidecar refresh, low-space
    / internal-drive / same-volume escrow warnings, and live step-by-step backup
    progress (`Preparing` → `Copying` → `Verifying`) with collapsible raw logs.

### Changed & Fixed
- **Recovery sheet & CLI ergonomics (`crates/backup` `escrow.rs`, `main.rs`, `README.md`):**
  Recovery sheet now leads with GUI restore (Option 1) followed by separate
  macOS, Windows PowerShell, and Linux single-line CLI fallback commands; added
  flexible whitespace/hyphenated `--key-hex` parsing, optional `--check-code`,
  `zeroize` across `BackupClient.token` and escrow readers, and clearer
  `"quit FerriScribe first"` lease guidance.
- **Crash-safe recovery dialog exits & onboarding (`DatabaseRecoveryDialog.svelte`, `FatalErrorDialog.svelte`, `StepBackup.svelte`, `App.svelte`):**
  Typed `missing_key` / `encryption_unavailable` / `already_held` recovery
  classification, crash-safe `restart_app_from_recovery` /
  `quit_app_from_recovery` serialized against `RECOVERY_IN_FLIGHT`, onboarding
  backup setup step with honest paired-client copy, and onboarding
  `editParticipant` readiness so Welcome → Restore Mode transitions cleanly.

## [0.92.1] — 2026-12-13 — Backup pipeline security and reliability hardening

Closes 3 critical (P0) and 19 high-severity (P1) security, data-loss,
restore, verifier, and UI issues across the local and remote backup pipeline.

### Security
- **Folder store & retention traversal hardening (`store.rs`, `retention.rs`):**
  Enforced `dir_name == receipt.snapshot_id` and strict snapshot-ID validation,
  switched folder pruning to delete enumerated directory paths directly, staged
  folder assembly in a temporary directory with RAII cleanup before
  `verify_snapshot`, refused anchorless prunes, and gated `blobs.idx` integrity
  before deleting snapshot directories.
- **Remote agent path & CAS isolation (`agent.rs`, `remote_retention.rs`):**
  Rejected case-insensitive `blobs` snapshot IDs across upload/commit and all
  snapshot enumerators, and tightened `validate_rel_path_impl` to require
  canonical `Component::Normal` segments with case-insensitive reserved-name
  rejection (blocking `./.committed`, `./receipt.json`, and `./blobs.idx`
  bypasses).
- **IPC secret scrubbing & PHI redaction (`commands/{settings,backup,sharing}`, `snapshot.rs`, `encryption.rs`):**
  Scrubbed `backup_append_token` on every `AppConfig`-returning Tauri IPC
  command (`get_settings`, `use_paired_ai_provider`, `backup_configure_folder`)
  and exposed boolean `hasAppendToken` on `BackupStatus`; cleared stored append
  tokens when switching target URLs and enforced bare HTTPS origins; stopped
  leaking recording paths into `BackupError` / `backup-status.json` and raw
  32-byte DB keys into `DbError` / `Debug` output.

### Fixed
- **Remote retention & streaming (`remote_retention.rs`, `agent.rs`, `source_remote.rs`, `client.rs`):**
  Pruned removed snapshot IDs from `committed_envelopes` and trimmed old
  non-anchor `consumed_acks` so targets no longer brick at `max_snapshots + 1`;
  moved `put_blob` streaming outside `op_guard` with incremental `max_bytes`
  enforcement and idle timeouts; fixed `classify_candidate` so pending backups
  after anchor #1 report `AwaitingVerification` (and surfaced `'unqualified'`
  in Settings → Backup).
- **Restore & cross-platform reliability (`restore_flow.rs`, `family_transition.rs`, `drill.rs`, `escrow.rs`):**
  Fixed `--replace-destination` parking and rollback with existing
  `recordings/` and `config/keys.json`, clean-machine ancestor canonicalization
  for `--install-live-key`, pre-placement key-policy checks and staged audio
  binding remapping, real Windows `GetFileInformationByHandle` / `fsync_dir`
  support, `0700` drill scratch directories, and recovery-sheet CLI syntax.
- **Backup job, verifier & wizard safeguards (`job.rs`, `verifier.rs`, `bin/verifier.rs`, `schedule.rs`, `Backup*.svelte`):**
  Fixed verifier `--snapshot-id` validation for real snapshot IDs, readback
  `evidence_sha256`/`coverage`/duplicate-scope checks, and atomic `0600`
  evidence persistence; replaced 6-hour mtime lockfiles with OS `flock`
  (`fs2::try_lock_exclusive`); enabled local retention pruning and preserved
  verified anchor coverage on Agent targets; blocked un-escrowed `Back up now`
  runs, defaulted `skipEscrow = false`, gated Step 1 agent advancement on
  persisted config, and hardened macOS launchd plist sync.

## [0.92.0] — 2026-12-12 — Offline ICD-10-CM and WHO ICD-11 MMS coding support

Adds full offline ICD-10-CM (US CDC/CMS FY2026) and WHO ICD-11 MMS (2025-01)
diagnostic coding support alongside BC MSP ICD-9 (default), with an ICD Coding
System selector in Settings → Prompts & Specialties and end-to-end pipeline
wiring across SOAP generation, post-generation validation, and clinical agents.

### Added
- **Bundled offline ICD-10-CM & WHO ICD-11 MMS catalogs (`medical-core::icd`):**
  Compressed, checksum-verified offline catalogs for FY2026 CDC/CMS ICD-10-CM
  (74,719 billable codes, Public Domain) and WHO ICD-11 MMS 2025-01 (35,339
  entries: 18,481 stems + 16,858 Chapter X extensions, CC BY-ND 3.0 IGO,
  retaining unmodified official WHO titles and official WHO URIs with
  parent-qualified/cluster-composed display labels kept separate). Lazy
  per-system loading ensures unused catalogs consume zero runtime RAM.
- **Settings → Prompts & Specialties ICD selector & About attributions:**
  Choose between `ICD-9 (BC MSP)`, `ICD-10 (ICD-10-CM)`, and `ICD-11 (WHO MMS)`
  (preserving legacy `"both"` configs if loaded), with BC MSP, CDC/CMS, and WHO
  CC BY-ND 3.0 IGO attributions in Settings → About.
- **Multi-standard SOAP generation & extraction:** Added `IcdVersion::Icd11` and
  `IcdKind::Icd11`, generalized candidate selection and prompt assembly across
  all nine bundled specialty packs (zero BC MSP leakage in ICD-10/ICD-11 modes
  while preserving verbatim custom prompts and `SAFETY_BLOCK`), and added
  strict ICD-10-CM (`U07.1`, dotless `S060X1A` → `S06.0X1A`) and WHO ICD-11 MMS
  stem/extension/`&`/`/` postcoordination cluster parsing.
- **Bounded `validate_icd_codes` IPC & per-request agent routing:** Added
  bounded Rust batch validation (≤64 codes, ≤128 chars/code) backing reactive
  frontend validation keyed by each persisted code's recorded `kind`, wired
  per-request `AgentContext.icd_version` routing into `AgentOrchestrator` and
  `chat_with_agent`, and replaced the 10-code agent lookup stub with real
  3-catalog indexed `search_icd_codes`.

### Fixed
- Hardened the BC MSP ICD-9 pipeline (candidate selection, parent-qualified
  descriptions, prompt templates, extractor edge cases, and UI parity).
- Fixed ICD validation recording-switch races, per-code-kind billing-list
  headings after Settings changes, and mixed-system inline description lookups.

## [0.90.0] — 2026-12-11 — Paired remote LLM and OCR capability discovery

Extends the paired Office Server discovery pattern from STT to LLM and OCR
services so paired clients discover the server's live providers, clinical
models, and OCR defaults automatically without manual host/port setup.

### Added
- **`GET :11436/v1/ai/capabilities` (bearer-gated):** Reports available AI
  providers (`ollama`, `lmstudio`, `omlx`), live loopback-probed models
  classified as clinical vs. OCR/VLM (3 s single-flight TTL cache,
  `Policy::none()`), and the host's configured defaults (`default_ai_provider`,
  `default_ai_model`, `default_ocr_model`, `default_translation_model`) behind
  shared RFC 7235 pairing-bearer auth and rate limiting.
- **Client discovery & atomic provider adoption:** Added
  `get_remote_ai_capabilities` (with strict zero-network isolation when custom
  or unpaired, LAN-to-Tailscale failover, and a fail-closed v0.89.x 404/405
  fallback) and `use_paired_ai_provider` for adopting paired or late-starting
  office-server providers without transiently dropping ownership.
- **Frozen AI dispatch (`BoundAiProvider`):** Unified `LocalOpenAiProvider`
  route state into bearer-redacted `AiRoute` with destination-tagged URL
  caching and frozen dispatch snapshots wired across generation, chat,
  translation, document OCR, and screenshot OCR, fenced by `ai_generation`.
- **Paired AI/OCR Settings UX:** Added `AiRemoteSection`, reusable
  `useCredentialIdentity`, and persistent `remoteAi` store with a paired
  capability card, collapsed manual server configuration, atomic epoch-checked
  publication, pairing-aware Test Connection, OCR default annotation/adoption,
  and LAN-to-Tailscale endpoint health failover.

### Fixed
- `unpair_inner` now immediately evicts live paired AI providers and bearers
  from memory on unpair.
- `init_ai_providers` now falls back to `{provider}_api_key` in the keychain
  for custom authenticated LLM endpoints when not pairing-owned.
- `pair_with_server` now auto-adopts the server's configured
  `default_ocr_model` when the client's `ocr_model` is unset or stale.
- `ocr_documents` limits vision endpoint preflight checks to image extensions
  so local text extraction of `.csv`, `.docx`, `.xlsx`, and text PDFs is not
  blocked offline.

## [0.89.2] — 2026-12-11 — Light/dark theme overhaul, System mode, and WCAG AA contrast

Adds System (OS-following) theme support with native Tauri window chrome sync,
eliminates startup theme flash, fixes illegible light/dark surfaces across
modals, editor, and Settings, and upgrades core design tokens to WCAG AA.

### Added
- **System theme mode (`Theme::System`):** Follows OS `prefers-color-scheme`
  live with automatic cleanup, unified Rust/frontend defaults, and an accessible
  3-option segmented card theme picker (`System` / `Light` / `Dark`) with
  miniature preview swatches in Settings → General.
- **Native window chrome & pre-paint hydration:** Syncs `set_theme` and
  `set_background_color` on startup and settings save, starts the main window
  hidden until theme is applied, and loads a CSP-safe `/theme-init.js` script
  to prevent startup FOUC and fix recovery/fatal-error boot screens.
- **Static theme & contrast guardrails (`themeAudit.test.ts`):** Verifies the
  full `app.css` WCAG 2.1 contrast matrix, symmetric light/dark tokens,
  Rust/TS default parity, and zero undefined CSS custom properties across `src/`.

### Fixed
- **Broken dark/light modals & surfaces:** Replaced undefined `--bg` in
  `EndpointOfflineDialog` and `ExportDialog`, scoped isolated light/dark
  palettes in `RsvpReader`, themed Training Corpus diff lines/chips/error
  banners, fixed `LetterAudiences` Delete button hover contrast, migrated
  semantic & accent filled buttons to `--*-solid` + `--text-inverse`, and
  made `RichEditor` dark-mode Find & Replace highlights legible.
- **WCAG AA & 1.4.11 contrast across both themes:** Retuned `--text-muted`,
  dark `--text-secondary`, `--border-input`, `--scrollbar-thumb`, and
  `<select>` chevrons; added `--success-text` and `--*-bg` tokens; added
  `color-scheme: light/dark`, `select option` styling, `accent-color`, global
  `:focus-visible`, range-slider reset, `prefers-reduced-motion`, and
  `@media print` overrides; swept all 43 undefined CSS variable references.
- **Clinical workflow & polish fixes:** Made `Waveform` repaint live on theme
  change (with `dpr`-scaled hairline), fixed `RichEditor` spellcheck squiggle
  to red (`--danger`) plus heading/blockquote/selection styling, fixed
  light-mode spinner tracks, switched `TranscriptView` skipped-diarization rail
  to amber (`--warning`), fixed 11 `<select>` chevron padding overrides,
  framed `PairingQr` in a locked white quiet zone, and hardened `Sidebar`'s
  theme toggle and active indicators.

## [0.89.1] — 2026-12-11 — Trash permanent-deletion pipeline hardening

Hardens permanent deletion of recordings from Trash end-to-end across Windows
and Unix audio cleanup, SQLCipher/FTS5 PHI disposition, paired-device sync,
close-barrier eviction, and Trash UI feedback.

### Fixed
- **Windows audio deletion:** Implemented `PinnedFile` on Windows (`windows-sys`)
  so permanent Trash purges, retention sweeps, and boot drains delete `.wav`
  files instead of returning `UnsupportedPlatform` and blocking forever.
- **Audio cleanup reliability & confinement:** Excluded `pending_file_removals`
  from `orphaned_wav_sweep` so deferred plaintext WAVs are not encrypted in
  place before drain; kept unmounted/missing parent directories (`ParentNotFound`)
  pending instead of falsely acking intents; allowed symlinked `storage_path`
  parent directories on Unix while keeping `O_NOFOLLOW` on target files; added
  audio extension and protected-directory confinement; cleaned legacy
  `orphaned_transcripts` files; deferred transient keychain errors during
  preflight; acquired `mutation_guard` before reading pending removals; and
  guarded audio reads with `get_by_id_active` + `ArtifactAccess::Capture`.
- **Database & FTS5 PHI disposition:** Enabled `PRAGMA secure_delete=ON`,
  optimized `recordings_fts` and `chunks_fts` on purge, and ran post-commit
  `PRAGMA wal_checkpoint(TRUNCATE)` so purged PHI tokens no longer linger in
  live FTS5 shadow tables or carry forward into `VACUUM INTO` backups. Guarded
  FTS5 re-inserts with `_docsize`, fixed `set_encryption_done` re-indexing of
  trashed rows, excluded soft-deleted recordings from search, RAG vectors,
  graph entities, and generations, and switched read-modify-write purge/sync
  transactions to `BEGIN IMMEDIATE`.
- **Paired sync purge propagation:** Added `purged` refs to client-to-server
  `POST /v1/content/sync` pushes with chronological cursor tracking, made
  `purge_ledger_refuses` fail closed, made `apply_purged_refs` atomic while
  recording local purge ledger entries, and stripped `patient_name` on unknown
  remote tombstones.
- **Exit-barrier deadlock & RAM PHI eviction:** Evicted purged recordings from
  both frontend `editLedger`/`editorFrontier`/`editProtected` and backend
  `edit_coordinator.retry_drafts`/`pending_edit` on manual and scheduled purge.
- **Trash UI & PHI-safe logging:** Rendered post-purge status and
  `cleanupBlocked` warnings visibly (with unmount toast fallback), emitted
  `recordings-retention-updated` events for background auto-purge refreshes,
  symmetrized Trash busy guards, hardened `RecordingRetention` and
  `loadMoreTrashed`, and eliminated raw database error strings from sweep,
  drain, sync, and Trash logs.

## [0.89.0] — 2026-12-10 — Paired remote STT discovery and engine choice

A paired client no longer has to be told a host and port. When Remote STT is
selected on a paired Office Server, the client asks the server what it can
actually run and offers exactly that.

### Added
- `GET /v1/stt/capabilities` behind the pairing bearer; the `:8081` proxy
  reports the engines the server really offers and routes a closed-enum choice
  to a lazily started loopback secondary engine (60 s start deadline, 15 min
  idle eviction).
- `AppConfig.stt_remote_engine`, persisted and sent as a request header, with
  dispatch bound to one frozen destination/credential/engine snapshot taken at
  the language guard.
- `get_remote_stt_capabilities` with a v0.88.x fallback, and a Cohere language
  pre-check that refuses unsupported languages before the save.
- Paired engine picker in Settings; the manual host/port form moves into a
  collapsed disclosure.

### Fixed
- A failed capability refresh keeps the last positive ownership observation
  instead of reading unknown ownership as a confirmed custom endpoint, so the
  language guard no longer releases mid-flight.
- Custom-versus-paired ownership is decided by credential identity rather than
  a write counter, so re-saving the stored pairing bearer (including before the
  initial key read resolves) is not mistaken for a credential change.
- Capability publication validates freshness and identity and writes all state
  in one synchronous turn, discarding a stale-epoch result and scheduling a
  replacement: the chooser and Test Connection can no longer disagree with the
  language guard.

## [0.86.3] — 2026-12-01 — Stopping sharing no longer orphans a 2 GB whisper-server

### Fixed

- **`stop()` and `Drop` can now kill the whisper server** (`crates/sharing`). The
  supervise loop `take()`s the `Child` out of the supervisor and owns it for the
  process lifetime, so `stop()` — which can only reach `self.child` — and `Drop`
  had no handle to signal once the loop was running. Stopping sharing therefore
  left a live ~2 GB `whisper-server` behind, unsupervised, until it was killed by
  hand. `spawn_once_at` now sets `kill_on_drop(true)`, so whichever of the two
  lets go of the handle reaps the process.

### Tests

- `start()` is now covered directly instead of only through its probe helper:
  a listener already serving the inference path is reused with no second spawn; a
  listener that answers `/health` but 404s the path is killed and replaced with a
  properly pinned child; an unhealthy squatter is reclaimed. The fixture compiles
  a tiny C server, because `reclaim_port` filters on `lsof -c whisper-server` and
  an interpreter never matches that name.

## [0.86.2] — 2026-12-01 — Whisper server no longer reused on the wrong route

### Fixed

- **Transcription no longer 404s after an app update** (`crates/sharing`). The
  supervisor reused any listener that answered `GET /health`, including a
  `whisper-server` orphan from an earlier session started without
  `--inference-path`. `/health` is answered by whisper.cpp either way, so the
  orphan was adopted on every restart and every transcription failed with
  `File Not Found (/v1/audio/transcriptions)` — reinstalling could not clear it,
  because the orphan outlived the app and the reuse check kept accepting it.
  Reuse now also requires the inference path to answer: the probe posts one
  second of silent WAV (whisper.cpp validates the body before routing, so a
  decodable upload separates a present route from a 404), a timeout counts as
  present so a cold model load is not mistaken for the wrong route, and a
  healthy-but-wrong listener is reclaimed and replaced with a properly pinned
  child. `reclaim_port` still only kills whisper-server processes.

## [0.86.1] — 2026-12-01 — Paired-client STT discovery fix

### Fixed

- **Whisper Test Connection no longer reports `HTTP 404 … (/v1/models)`
  against a healthy office server** (`crates/sharing`). whisper-server
  implements only `POST /v1/audio/transcriptions` and `GET /health`, so the
  strict *Settings → Audio → Remote STT → Test Connection* probe always 404'd
  even though transcription worked. The whisper auth proxy now answers
  `GET /v1/models` with an OpenAI-shaped listing naming the served model when
  the upstream 404s; the request is still forwarded, so a dead upstream still
  reports `502` and an invalid bearer still `401`. Ollama, LM Studio and oMLX
  proxies pass through unchanged. Server-side only — paired clients need no
  update.

## [0.86.0] — 2026-11-29 — DB-safety release (Stages 17–18 accepted; Stage 19 dormant)

Cut from `feat/db-safety-stage17-18` (off `master` @ v0.85.1, `299f1288`) by the
owner's release-split decision of 2026-11-29. Full notes, verification record
and upgrade/rollback posture: [`docs/release-0.86.0.md`](docs/release-0.86.0.md).
Per-path classification of every changed file against the dormant Stage-19
feature: [`docs/release-0.86.0-split-audit.json`](docs/release-0.86.0-split-audit.json).

### Added

- **Database schema 21 → 25** (one-way migrations 22 `audio_artifacts`,
  23 `content_identities`, 24 `recording_edit_receipts`,
  25 `recording_generated_drafts`).
- **Data-directory ownership leases (DB-07)** — process-death-released OS file
  locks; a second FerriScribe process no longer initializes against a data
  directory another process owns.
- **Generated-draft conflict safety (Stage 17 E2)** — a generated output that
  conflicts with a concurrent clinician edit, a dirty/uncertain editor
  frontier, or changed input is kept as an *encrypted, unapplied draft*
  (`recording_generated_drafts`) instead of being auto-applied. New banner with
  Preview / Apply Draft / Dismiss / Retry Save Draft; truthful pipeline stages
  (`draft_retained`, `preservation_failed`); close/quit/restart refuse to exit
  while an output is still unpersisted (`RESTART_REFUSED_RETRY_DRAFTS_UNPERSISTED`);
  capacity refusal before inference when the retry map is full.
- **Durable content identity and edit receipts (Stage 14–15 E1a/E1b)** — every
  content field carries identity generations; every editor commit and
  generated publish goes through the edit coordinator / barrier and leaves an
  immutable receipt. Authenticated mobile `PUT`s join the same field admission.
- **Immutable cleanup intents and guarded drains (Stage 10 C2 / DB-02)** — every
  purge caller commits individually identified cleanup intents inside the purge
  transaction and drains them through one implementation
  (`src-tauri/src/cleanup_drain.rs`) with object/generation identity checks;
  no path-wide destructive loops. The Trash panel reports `cleanupBlocked`
  honestly instead of promising automatic completion.
- **Backup verification and restore (Stages 03–07)** — one-shot target-copy
  verifier binary `ferriscribe-backup-verifier` and fail-closed launcher
  `ferriscribe-verifier-launcher`; restore flow with `KeyInstall::Skip`;
  remote retention and remote source jobs; coverage accounting and the v4
  free-space capacity gate; Settings → Backup pane renders *verified recovery
  point* vs *local-only* vs *DB_ONLY* truthfully (stale or invalid timestamps
  are never painted green).
- **Explicit durability policy API (Stage 18 F2)** —
  `medical_db::pool::create_pool_with_durability(path, key, DurabilityPolicy::{WalNormal, WalFull})`.
  Existing `create_pool` / `Database::open` stay WAL/NORMAL; there is no setting,
  environment switch or UI preference yet (owner default selection pending).
- **Bounded diagnostics (Stage 18 F2)** —
  `medical_db::diagnostics::DiagnosticRecord { category (closed enum), count }`:
  a machine payload that cannot carry text, identifiers, paths or keys.
- **Coordinated DB file-family transitions (Stage 12 D2 / DB-05+DB-06)** — one
  coordinator for plaintext → encrypted migration, snapshot placement, parking
  and rollback; a deliberate private plaintext recovery copy is retained after
  success and its separately qualified retirement is documented, not claimed.
- **Audio artifact evidence (Stage 02 B1a)** — local-only audio evidence and
  capture reservations persisted inside the encrypted DB, distinguishing
  "audio on a synced partner" from "audio lost" from "audio-free by intent".

### Changed

- Keychain: per-account secret removal API (`delete_secret`) routed through the
  same provider machinery as every other secret access (Stage 12 D2).
- Trash and ConfirmDialog accessibility (Stage 13): 4.5:1 text/action contrast
  on the actual tokens in both themes, viewport-constrained scrollable dialog,
  complete headings at 320 px / 200 % zoom, wrapping toolbar and rows.
- Backup progress-step log contrast ≥ 4.5:1 on the tertiary surface (Stage 11 P6).
- Test fixtures in `medical-backup` pin the rustls `CryptoProvider` explicitly
  (`install_test_crypto_provider`) so the TLS fixtures run under
  `cargo test --workspace`, where workspace-wide feature unification enables
  both `aws-lc-rs` and `ring` on rustls. Test-only; the production client goes
  through reqwest, which selects its provider explicitly.

### Dormant (shipped, not active)

- **Stage 19 native interposition (`synthetic-native` feature)** — all sources
  are on the branch but off by default in every manifest
  (`default = []` in `src-tauri`, `crates/db`, `crates/security`; `crates/backup`
  declares no `default` key, so cargo's implicit default feature set is empty there);
  the vendored `tauri-plugin-single-instance-stage19` is an
  optional dependency enabled only by that feature. Default builds compile the
  Stage 17/18 paths; see the split audit for per-file gating evidence.

### Upgrade / rollback

- Schema 21 → 25 is one-way for the data directory. Rollback to 0.85.1 is a
  matched-version **sidecar** restore of a pre-upgrade snapshot — never the GUI
  Recovery dialog, never relabelling the upgraded directory
  (`docs/release-0.86.0.md` §3). The 0.85.1 sidecar stages **one** storage folder and
  its `verify`/`drill` do not check per-row audio coverage, so that procedure is
  admissible only for single-location libraries that pass the §3.1 precondition;
  mixed, historical or unknown storage layouts need a separately reviewed procedure
  that is not part of this release.

### Not in this release

- Stage 19 acceptance/activation — separate lane (`t_2343695f`).
- Cargo advisory clearance — `libsqlite3-sys` CVE-2026-119375 and `quinn-udp`
  are release blockers tracked on their own card; they must land before the
  install gate. The 11 open Dependabot PRs are triaged there too.
- No tag, no install, no publication — install and release remain owner gates.

## [0.85.1] and earlier

See the version-bump commits in `git log --oneline --grep='release' --grep='bump version'`
(0.85.1 · 2026-11-03 · trash purge repair; 0.85.0 · Purge Now with durable
cleanup recovery; 0.84.0 · two-day Trash recovery window).

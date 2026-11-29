# Stage16 E1c frontend wiring — INCOMPLETE candidate

This is the original downstream implementation authorized by `WIRING-RESUMPTION.md`, not a third repair of the frozen protocol. Repair allowances remain consumed 2/2. **Do not approve or ship this source.** No Stage16/E1/native/whole-plan acceptance is claimed.

## Surviving blocker / stop

The real RichEditor integration test fails with `effect_update_depth_exceeded`. Production chain in RAW: `RichEditor.svelte` readonly effect → Tiptap `setEditable()` → `onUpdate` → `EditorTab.onEditorChange` → `recordings.selectedRecording` assignment → reactive rerun. It is a wiring defect, NOT evidence that frozen API/ledger/backend need modification. All-document editing (S16-1/2/12 and positive S16-15 integration) remains unverified. Following the two failed fix-and-verify cycle stop rule, source is preserved without another fix. No git commit/stage was performed under the task's explicit prohibition. Parent disposition is required; do not silently reset any cap.

## Implemented but not accepted

- App starts a document-lifetime participant only after recovery/fatal preflight. Both event listeners precede backend readiness. Initialization errors keep input disabled and show a retry action.
- Freeze calls the frozen ledger synchronously, then `acknowledgeFrozen` only; refusal guidance is global as well as editor-local. No raw unconditional frontier ack or fabricated resume. Only exact backend resume reopens admission. Late listener installation is cleaned when stopped.
- `editorFrontier` keeps dirty tokens, target identity and debounce/serialized save ownership outside component lifetime. All five visible editor tabs use the ledger. Transcript admission runs in the actual input event before Done; RichEditor invokes admission from the real transaction callback and restores explicitly refused text. Views key on recording/incarnation/field.
- EditorTab legacy save/pending invocations are removed. Saved derives from matching receipt/ack, current accepted text and coherent observed generation, not invoke success. Retry/refresh retain text; old immutable envelopes are never rewritten.
- Shared recording reads sandwich content between authenticated identity reads and recheck selection, incarnation, identity generations, dirty tokens and operation/receipt progress at delivery. Remote failure cannot clear a newer selected recording/draft. Producer-triggered selection refreshes use this same delivery path. This is not E2 producer CAS: stale durable producer writes themselves remain later-stage work.

## Contract rows (all 15; evidence is bounded)

`W` = `src/lib/stores/editorWiring.test.ts`. `L` = frozen `src/lib/stores/editLedger.test.ts`; `A` = frozen `src/lib/api/editOperations.test.ts`. Backend tests listed below are **source-inspected and byte-preserved**, not re-executed in this frontend node. Machine-checked paths/needles/hashes are in evidence `oracle-audit.json`.

| ID | Source / oracle | Current disposition |
|---|---|---|
| S16-1 | EditorTab onDraftChange/onEditorChange; TranscriptView inputText; RichEditor onUpdate; W `admits transcript synchronously`, `uses the real rich-editor transaction` | Transcript passes; rich-editor runtime loop BLOCKS all-editor claim |
| S16-2 | module-lifetime editLedger/editorFrontier; keyed EditorTab views; W `retains draft across remount`, `late save acknowledgment remains on A` | Transcript/selection assertions pass; all-document positive flow blocked |
| S16-3 | memory-only ledger/adapter; no storage calls in new production files | source oracle; no crash/reload recovery promised |
| S16-4 | frozen API envelopes/session and ledger commit; W registration failure/new retry and explicit conflict refresh | passing synthetic assertions; no native IPC claim |
| S16-5 | receipt/ack Saved derivation; capture/matches and recordings.select; W exact ack/newer B/late A/identity delivery | passing synthetic assertions |
| S16-6 | frozen API canonical decimal validation; A precision/overflow tests | 15 frozen API tests pass unchanged |
| S16-7 | App participant; frozen edit_barrier/quit/restart; backend `missing_unready_spoof_stale_and_three_entrypoint_same_attempt` | frontend events exercised; backend prior evidence only |
| S16-8 | participant synchronous freeze/acknowledgeFrozen; W dirty refusal/exact resume/clean close; L seal cases | synthetic transcript/service assertions pass; rich UI participation incomplete |
| S16-9 | frozen coordinator/frontier retained task ownership; backend `delayed_registration_cannot_insert_after_seal_and_cancelled_flush_survives` | preserved source/test oracle; not re-executed here |
| S16-10 | frozen quit `preflight_for_quit`, `settle_recoverable`, recovery/fatal bypass and exit order tests | preserved source/test oracle; not re-executed here |
| S16-11 | frozen edit_barrier timeout/refusal; participant refusal guidance | source + synthetic UI/refusal; no force-kill/dock/logout guarantee |
| S16-12 | EditorTab live legacy calls removed; W `registration failure is visible`; original save-payload test migrated to exact register envelope | transcript/new protocol passes; rich-editor loop BLOCKS complete migration behavior |
| S16-13 | frozen lib.rs command registration, API event/command names; W installs BOTH before ready | source + mocked invoke/event boundary only |
| S16-14 | frozen lock/admission paths; frontend adapters use bounded synchronous memory, asynchronous IPC outside locks | source oracle; no new backend locks |
| S16-15 | coherent refresh → new operation; retry same save on response-loss failure, exact ack retry; W explicit conflict/new immutable sequential flow | protocol/transcript positives pass; normal all-document editing BLOCKED |

## Residual server mobile producer audit (no E2/backend changes)

`src-tauri/src/sharing_vocab_api/mobile.rs:930..978` retains authenticated `document_put_handler`: authorization, doc-type/UUID/cap validation, Active membership, column PUT via `save_recording_field_inner` at line 962; synopsis uses `persist_synopsis`/producer metadata patch. This is an explicit **server-side sharing-vocabulary producer residual**, not a remaining frontend invocation. It is not bound to this webview's session/ledger. It retains existing transactional mutation/identity behavior but is not certified as a frontend close participant; no producer-CAS/draft/cross-device shutdown guarantee is added. The backend is hard read-only in this node. This residual must remain visible at independent closeout, never silently advertised migrated. User input and generation on other devices are outside this memory ledger's crash/exit guarantee.

## Runbook / evidence

Evidence root: `~/.hermes/ops/ferriscribe-db-safety-20261105/stage16-dag-20261112/wiring-resume/`.

- `runner.py` adapts the inspected baseline frontend runner. Exact explicit environment key names, argv, exits and stream hashes are retained per unique RAW tag. Synthetic HOME/TMPDIR/npm cache only; no installs/provider/native/sidecar/keychain/clinical operations.
- Initial real readiness assertion: RED expected false→true (`readiness-red-1`, exit 1), GREEN (`readiness-green-1`, exit 0); tests collected successfully. Earlier affected-1 and affected-2 failures are test-fixture defects (uncleared prior readiness call and absent synthetic record); neither is claimed as initial semantic RED.
- Final affected-3: 7 files, 207 passed / 1 failed, 2 unhandled errors. Full `npx --no-install vitest run`: 121 files, 1391 passed / 1 failed, 2 unhandled errors. `npm run check`: 0 errors / 0 warnings. The full suite failure is the real rich-editor reactive loop, not collection or tooling failure.
- `source-pre.json` pins the complete starting source against sealed-barrier-r2. `source-post.json`, `scope-audit.json`, `oracle-audit.json`, `artifact-manifest.json` identify current member bytes/size/modes and the failed candidate. `before/` is the full frozen input. `after/`, `wiring-vs-pre.patch`, and `wiring-new-files.tar.gz` preserve this wiring delta separately from the substrate.
- `cumulative-vs-HEAD.patch` plus `all-untracked-files.tar.gz` is the baseline HEAD299f1288 cumulative patch/new-file route. `candidate-source.tar.gz` is the independent full snapshot route. Reconstruct **only** in a declared synthetic directory, preserve modes, then compare every member to `source-post.json`. Do not apply to the production checkout or clinical installation.

## Browser scenario instructions — NOT EXECUTED / acceptance held

Use only the already-reviewed synthetic browser/render harness after independent qualification and after disposition of the rich-editor failure. Do not launch native Tauri, the installed application, a provider or a new unqualified harness.

1. Hold each listener/session/readiness/identity response independently. On every tab Edit/input must remain disabled until all readiness prerequisites succeed. Fail each prerequisite; retry must be visible and no text accepted.
2. In transcript edit mode type before Done; inspect synchronous accepted memory. Switch recording and all document tabs, unmount/remount, return: exact draft retained; no other record's text or Saved badge appears. Clear the field, continue typing, copy the current retained draft, preserve existing diarization/copy-evidence behavior.
3. Exercise typing, paste, toolbar formatting/undo, find/replace and spelling transactions in SOAP/referral/letter/peer discussion. No reactive-loop error. Freeze synchronously just before a transaction; refused text must not paint or replace the accepted draft. This positive scenario currently FAILS in jsdom and is not browser-certified.
4. Hold register/save/ack independently; A completion after B input cannot show Saved or overwrite B. Deliver reads/remote/producer refreshes after new input, selection change or incarnation replacement: do not adopt stale content/base or clear the new selection on old error.
5. Force registration failure/conflict. Leave/re-enter editor: unsaved text and remedy stay visible. Coherent explicit refresh preserves text; new retry has a distinct immutable operation ID; normal sequential edits advance exact bases and only exact durable ack renders Saved.
6. Freeze with pre-Done/debounce work across multiple targets: no clean ack, actionable refusal, readonly on all tabs. Foreign/stale resume must do nothing. Only exact backend resume enables save/reconciliation and a NEW close attempt. Clean saved flow acknowledges exact attempt and remains sealed until backend resume/exit. Repeat the synthetic native-close/menuquit/update-restart event contract without claiming actual native execution.
7. Stop App while listener installation is delayed, then resolve it: no leaked listener/readiness. Reload/predecessor readiness refusal must remain honest; no invented automatic retirement/recovery.

Independent review, actual rendered browser acceptance, Stage13 runner integration, E2/F2/native/platform/full integration and final release remain open.

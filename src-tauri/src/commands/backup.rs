//! Backup UI commands — thin, in-process wrappers over the `medical-backup`
//! LIBRARY (never the sidecar binary: the app configures, launchd fires).
//! One exception: `install-schedule` stages the bundled sidecar to a stable
//! path, because the plist needs an executable that outlives the app bundle.

use std::path::PathBuf;

use medical_backup::source_remote::{self, CurrentRead, RemoteCandidateState, classify_candidate};
use medical_backup::{escrow, job, keys, schedule, status};
use serde::Serialize;
use tauri::{Emitter, Manager};
use tracing::warn;

use medical_core::error::{AppError, AppResult};
use medical_core::types::settings::SecretString;
use medical_db::settings::SettingsRepo;
use medical_security::keychain;

use crate::state::AppState;

fn backup_err(e: medical_backup::BackupError) -> AppError {
    AppError::Config(format!("backup: {e}"))
}

/// PUBLIC aggregate coverage summary, camelCase wire form for the TS
/// consumer. Field-for-field the crate `CoverageSummary`; counts keep
/// their honest disjoint semantics (pending/remote/unknown never
/// collapse).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverageSummaryDto {
    pub scope: String,
    pub required: u64,
    pub captured: u64,
    pub excluded_remote: u64,
    pub pending: u64,
    pub missing_required: u64,
    pub unknown: u64,
    pub audio_free: u64,
    pub pending_reservations: u64,
    pub recording_count: u64,
}

impl From<&medical_backup::coverage::CoverageSummary> for CoverageSummaryDto {
    fn from(s: &medical_backup::coverage::CoverageSummary) -> Self {
        CoverageSummaryDto {
            scope: s.scope.clone(),
            required: s.required,
            captured: s.captured,
            excluded_remote: s.excluded_remote,
            pending: s.pending,
            missing_required: s.missing_required,
            unknown: s.unknown,
            audio_free: s.audio_free,
            pending_reservations: s.pending_reservations,
            recording_count: s.recording_count,
        }
    }
}

/// The LAST VERIFIED RECOVERY POINT (Stage04 B1b2), camelCase wire form.
/// Derived from the LIVE authenticated anchor state for the CURRENT
/// destination/root — never from a copied status file or a stored bool.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedRecoveryPointDto {
    pub snapshot_id: String,
    pub verified_at: String,
    /// "DEVICE" | "LIBRARY".
    pub scope: String,
    pub coverage: CoverageSummaryDto,
    pub envelope_sha256: String,
    pub anchor_generation: u64,
    /// "local" | "folder" | "agent" (Stage07 B2b2: a correctly bound
    /// CURRENT agent anchor is off-device protection).
    pub destination_kind: String,
    pub root_id: String,
    pub retention_qualified: bool,
    /// Remote anchors bind the target's monotonic commit sequence and
    /// the verifier's drill-evidence digest (optional for local/folder).
    pub commit_sequence: Option<u64>,
    pub evidence_sha256: Option<String>,
}

/// Everything the Settings → Backup pane renders. Counts/timestamps/bools
/// only — no PHI, no key material.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupStatus {
    pub ever_ran: bool,
    pub last_run_at: Option<String>,
    pub snapshot_id: Option<String>,
    pub drill_passed: bool,
    pub stale: bool,
    pub failure: Option<String>,
    pub pushed_to: Option<String>,
    /// Escrow bootstrap state: wrapping key exists in the keychain.
    pub wrapping_key_present: bool,
    /// launchd agent plist exists (macOS; always false elsewhere).
    pub schedule_installed: bool,
    /// The stable binary copy exists and matches the bundled sidecar
    /// (or simply exists when no sidecar is bundled, e.g. dev builds).
    pub tool_copy_ok: bool,
    /// Scheduling is macOS-only in this build (launchd).
    pub schedule_supported: bool,
    /// "agent" | "folder" | "local-only"
    pub destination_kind: String,
    /// For folder destinations: is the folder attached right now?
    pub destination_present: bool,
    /// The last run failed because the destination folder was missing.
    pub destination_missing: bool,
    /// Stage03 B1b1: coverage qualification of the last run
    /// ("DEVICE"/"LIBRARY" qualified, "DB_ONLY_LIMITED",
    /// "LEGACY_UNQUALIFIED", "UNQUALIFIED(<scope>)", or null when the
    /// run predates v4 coverage). The frontend's protected predicate
    /// REQUIRES a qualifying value — a raw drill boolean alone can never
    /// promote a protected badge.
    pub coverage_qualification: Option<String>,
    /// Stage04 B1b2: true only when the CURRENT destination root's
    /// anchor state authenticates under the existing wrapping key AND
    /// the exact stored envelope still matches. Reads the real root —
    /// a copied status file or hardcoded bool cannot certify another,
    /// unavailable or corrupt root.
    pub retention_qualified: bool,
    /// Stage04 B1b2: LAST ATTEMPT facts, deliberately separate from the
    /// verified point (same clock value as `last_run_at`; kept for a
    /// distinct, explicit consumer surface).
    pub last_attempt_at: Option<String>,
    /// Stage04 B1b2: bounded, sanitized attempt-failure text (category +
    /// redacted paths — no PHI, no raw filesystem paths).
    pub last_attempt_failure: Option<String>,
    /// Stage04 B1b2: the last VERIFIED recovery point from the live
    /// anchor view (None ⇒ unqualified, never success).
    pub verified_recovery_point: Option<VerifiedRecoveryPointDto>,
    /// Stage04 B1b2: when retention is not qualified, why (bounded text).
    pub retention_reason: Option<String>,
    /// Stage07 B2b2: the LAST ATTEMPT's structured outcome —
    /// "verified" | "awaitingVerification" | "failed" | "skipped"
    /// (null on legacy statuses). Distinct from the verified point.
    pub last_attempt_outcome: Option<String>,
    /// Stage07 B2b2: live remote CURRENT-anchor state for agent
    /// destinations — "notApplicable" (folder/local), "unconfigured"
    /// (no expectations/credentials), "unavailable" (readback failed),
    /// "noAnchor" (Stage09 P2: authenticated reply, no same-scope
    /// anchor yet — NOT a trust mismatch) or "current".
    pub remote_verification_state: String,
    /// Stage07 B2b2: pending candidate state — null (no pending facts),
    /// "awaitingVerification", "current" or "superseded".
    pub remote_candidate_state: Option<String>,
    /// Stage07 B2b2: imported source expectations present for the
    /// saved agent target (Wizard affordance, nonsecret).
    pub source_qualification_configured: bool,
}

/// Bounded, PHI/path-free rendering of an attempt failure for the UI:
/// path-like tokens are redacted and the text truncated.
pub(crate) fn sanitize_failure(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(256));
    for (i, token) in raw.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let looks_like_path = token.contains('/')
            || token.contains('\\')
            || token.starts_with('~')
            || token.starts_with("…");
        out.push_str(if looks_like_path { "[path]" } else { token });
        if out.len() > 220 {
            out.push('…');
            break;
        }
    }
    out
}

/// Derive the live retention view for the CURRENT destination. Pure +
/// synchronous so it is directly testable. `wrapping_key` is the
/// EXISTING-ONLY key (never minted here); `None` ⇒ not qualified.
pub(crate) fn derive_retention_view(
    destination_kind: &str,
    dest_root: Option<&std::path::Path>,
    wrapping_key: Option<&[u8; 32]>,
) -> (bool, Option<VerifiedRecoveryPointDto>, Option<String>) {
    match (destination_kind, dest_root, wrapping_key) {
        // Stage07 B2b2: agent protection comes from the LIVE bounded
        // current-anchor readback (see `agent_remote_view`) — local
        // state alone can never certify the remote target. This sync
        // fallback names the limitation; the async caller supplies the
        // authoritative remoteVerificationState.
        ("agent", _, _) => (
            false,
            None,
            Some(
                "remote agent protection is determined by the live current-anchor \
                 read (see remote verification state)"
                    .into(),
            ),
        ),
        ("folder", Some(root), Some(key)) => anchor_view_to_dto(
            "folder",
            medical_backup::retention::inspect_anchor(
                root,
                medical_backup::retention::StoreLayout::Folder,
                key,
            ),
        ),
        ("local-only", _, Some(key)) => {
            // dest_root is supplied by the caller for local roots too.
            match dest_root {
                Some(root) => anchor_view_to_dto(
                    "local",
                    medical_backup::retention::inspect_anchor(
                        root,
                        medical_backup::retention::StoreLayout::Local,
                        key,
                    ),
                ),
                None => (false, None, Some("recovery root unavailable".into())),
            }
        }
        _ => (
            false,
            None,
            Some("recovery key unavailable — cannot certify the recovery root".into()),
        ),
    }
}

fn anchor_view_to_dto(
    destination_kind: &str,
    view: medical_backup::retention::AnchorView,
) -> (bool, Option<VerifiedRecoveryPointDto>, Option<String>) {
    let dto = view.facts.map(|f| VerifiedRecoveryPointDto {
        snapshot_id: f.snapshot_id,
        verified_at: f.verified_at.to_rfc3339(),
        scope: f.scope,
        coverage: CoverageSummaryDto::from(&f.coverage),
        envelope_sha256: f.envelope_sha256,
        anchor_generation: f.generation,
        destination_kind: destination_kind.to_string(),
        root_id: f.root_id,
        retention_qualified: view.retention_qualified,
        commit_sequence: Some(f.commit_sequence),
        evidence_sha256: None,
    });
    (view.retention_qualified, dto, view.reason)
}

/// Stage07 B2b2: the LIVE remote view for agent destinations — a
/// bounded, read-only, append-credential CURRENT-anchor readback over
/// the checked transport derived from the imported expectations. Never
/// mints keys, never mutates config/anchors, never caches green: an
/// unreachable/invalid read is `unavailable`/`unqualified`, and a stale
/// previously loaded card cannot stay protected after a refresh failure
/// (the caller drops the old card on error).
pub(crate) struct AgentRemoteView {
    pub state: &'static str,
    pub candidate_state: Option<&'static str>,
    pub point: Option<VerifiedRecoveryPointDto>,
    pub reason: Option<String>,
}

pub(crate) async fn agent_remote_view(
    url: &str,
    append_token: &str,
    expect: &medical_core::types::settings::BackupSourceQualification,
    wrapping_key: &[u8; 32],
    pending: Option<&status::RemoteCandidateFacts>,
    pem_scratch_dir: &std::path::Path,
) -> AgentRemoteView {
    if let Err(e) = source_remote::validate_against_local(expect, url, wrapping_key) {
        return AgentRemoteView {
            state: "unqualified",
            candidate_state: None,
            point: None,
            reason: Some(format!(
                "source expectations do not match the local configuration: {e}"
            )),
        };
    }
    let transport = match source_remote::CheckedSourceTransport::build(
        url,
        append_token,
        expect,
        false,
        pem_scratch_dir,
    ) {
        Ok(t) => t,
        Err(e) => {
            return AgentRemoteView {
                state: "unavailable",
                candidate_state: None,
                point: None,
                reason: Some(format!("checked transport: {e}")),
            };
        }
    };
    let current = source_remote::read_current(&transport.retention, expect).await;
    let candidate_state = classify_candidate(
        pending,
        match &current {
            CurrentRead::Current(f) => Some(f),
            _ => None,
        },
    );
    let candidate_str = candidate_state.map(|s| match s {
        RemoteCandidateState::AwaitingVerification => "awaitingVerification",
        RemoteCandidateState::Current => "current",
        RemoteCandidateState::Superseded => "superseded",
        RemoteCandidateState::Refused => "unqualified",
    });
    map_current_read(current, candidate_str)
}

/// Stage09 P2: the PURE mapping from a bounded CURRENT-anchor readback
/// to the wire view — directly unit-testable without a transport. The
/// EXACT additive wire state `noAnchor` covers `CurrentRead::NoAnchor`
/// (an authenticated reply with no same-scope anchor yet); `unqualified`
/// is reserved for GENUINE trust/identity/contradiction refusals
/// (`CurrentRead::Unqualified`, or a pre-transport binding refusal in
/// `agent_remote_view`). Never inferred from a missing point, a pending
/// candidate or a reason string.
pub(crate) fn map_current_read(
    current: CurrentRead,
    candidate_state: Option<&'static str>,
) -> AgentRemoteView {
    match current {
        CurrentRead::Current(f) => {
            // The live anchor is verified protection; render its facts
            // (the persisted status copy is never the authority here).
            AgentRemoteView {
                state: "current",
                candidate_state,
                point: Some(VerifiedRecoveryPointDto {
                    snapshot_id: f.snapshot_id.clone(),
                    verified_at: f.verified_at.to_rfc3339(),
                    scope: f.scope.clone(),
                    coverage: CoverageSummaryDto::from(&f.coverage),
                    envelope_sha256: f.envelope_sha256.clone(),
                    anchor_generation: f.generation,
                    destination_kind: "agent".to_string(),
                    root_id: f.target_id.clone(),
                    retention_qualified: true,
                    commit_sequence: Some(f.commit_sequence),
                    evidence_sha256: Some(f.evidence_sha256.clone()),
                }),
                reason: None,
            }
        }
        // Stage09 P2: an authenticated no-anchor-yet reply is its OWN
        // neutral wire state — never a trust mismatch. The pane renders
        // "run your first backup / upload awaiting independent
        // verification", not a re-import instruction.
        CurrentRead::NoAnchor => AgentRemoteView {
            state: "noAnchor",
            candidate_state,
            point: None,
            reason: Some("no verified remote anchor yet".into()),
        },
        CurrentRead::Unavailable(m) => AgentRemoteView {
            state: "unavailable",
            candidate_state,
            point: None,
            reason: Some(crate::commands::backup::sanitize_failure(&m)),
        },
        // Genuine identity/contradiction refusal — the ONLY path that
        // keeps the wrong-target/re-import wording.
        CurrentRead::Unqualified(m) => AgentRemoteView {
            state: "unqualified",
            candidate_state,
            point: None,
            reason: Some(crate::commands::backup::sanitize_failure(&m)),
        },
    }
}

/// Load the persisted AppConfig (migrated) off the async worker.
async fn load_config(state: &AppState) -> AppResult<medical_core::types::settings::AppConfig> {
    let db = std::sync::Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || -> AppResult<_> {
        let conn = db.conn()?;
        let mut config = SettingsRepo::load_config(&conn)?;
        config.migrate();
        Ok(config)
    })
    .await
    .map_err(|e| AppError::Config(format!("config task: {e}")))?
}

/// Resolve the recordings dir: the configured storage path when set,
/// otherwise inside the app data dir. Mirrors how the app stores audio.
fn recordings_dir_for(
    config: &medical_core::types::settings::AppConfig,
    data_dir: &std::path::Path,
) -> PathBuf {
    match config.storage_path.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => data_dir.join("recordings"),
    }
}

#[tauri::command]
pub async fn backup_status(state: tauri::State<'_, AppState>) -> AppResult<BackupStatus> {
    let config = load_config(&state).await?;
    let has_agent = config
        .backup_target_url
        .as_deref()
        .is_some_and(|u| !u.is_empty())
        && config.backup_append_token.is_some();
    let destination_kind = if has_agent {
        "agent"
    } else if config
        .backup_dest_path
        .as_deref()
        .is_some_and(|p| !p.is_empty())
    {
        "folder"
    } else {
        "local-only"
    }
    .to_string();
    let dest_path = config.backup_dest_path.filter(|p| !p.is_empty());
    let data_dir = state.data_dir.clone();
    let data_dir_for_blocking = data_dir.clone();
    // Everything below touches the keychain (which can prompt) and the
    // filesystem (tens-of-MB sidecar) — one blocking thread, not the
    // async worker (review: runtime starvation on every pane refresh).
    let (
        run,
        wrapping,
        wrapping_key_present,
        schedule_installed,
        tool_copy_ok,
        destination_present,
        retention,
    ) = tokio::task::spawn_blocking({
        let destination_kind = destination_kind.clone();
        move || {
            let data_dir = data_dir_for_blocking;
            let run = status::read_status(&data_dir);
            // Stage04 B1b2: EXISTING-ONLY wrapping-key lookup (no mint — a
            // status read never creates keys or installs schedules).
            let wrapping = keys::load_wrapping_key().ok();
            let wrapping_key_present = wrapping.is_some()
                || keychain::get_secret(keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT)
                    .map(|k| k.is_some())
                    .unwrap_or(false);
            let schedule_installed =
                cfg!(target_os = "macos") && schedule::plist_path().is_ok_and(|p| p.exists());
            // Tool-copy freshness: size + mtime compare. This is a UI
            // HINT — the authoritative copy/repair happens in
            // ensure_binary_copy at install time, so an approximation is
            // fine here and avoids hashing two binaries per refresh.
            let stable = data_dir.join("bin").join("ferriscribe-backup");
            let tool_copy_ok = match schedule::bundled_binary_path() {
                Some(bundled) => {
                    metadata_of(&stable)
                        .zip(metadata_of(&bundled))
                        .is_some_and(|(s, b)| {
                            s.len() == b.len() && s.modified().ok() == b.modified().ok()
                        })
                }
                None => stable.is_file(),
            };
            let destination_present = dest_path
                .as_deref()
                .is_some_and(|p| std::path::Path::new(p).is_dir());
            // The CURRENT recovery root for this configuration: the folder
            // destination, or the local backups dir. Read-only anchor
            // inspection — no store guard, no full drill, no writes.
            let retention_root: Option<std::path::PathBuf> = match dest_path.as_deref() {
                Some(p) => Some(PathBuf::from(p)),
                None => Some(data_dir.join("backups")),
            };
            let retention = derive_retention_view(
                &destination_kind,
                retention_root.as_deref(),
                wrapping.as_ref(),
            );
            (
                run,
                wrapping,
                wrapping_key_present,
                schedule_installed,
                tool_copy_ok,
                destination_present,
                retention,
            )
        }
    })
    .await
    .map_err(|e| AppError::Config(format!("status task: {e}")))?;

    let (mut retention_qualified, mut verified_point, mut retention_reason) = retention;
    // Stage07 B2b2: for agent destinations the AUTHORITATIVE view is the
    // live bounded current-anchor readback (queried even when the last
    // attempt file is absent). Read-only: no mint, no schedule/config
    // mutation, no anchors touched.
    let mut remote_verification_state = if destination_kind == "agent" {
        "unconfigured".to_string()
    } else {
        "notApplicable".to_string()
    };
    let mut remote_candidate_state: Option<String> = None;
    if destination_kind == "agent" {
        let agent_url = config.backup_target_url.clone().unwrap_or_default();
        let agent_token = config
            .backup_append_token
            .as_ref()
            .map(|t| t.0.clone())
            .unwrap_or_default();
        let expect = config.backup_source_qualification.clone();
        match (
            expect,
            wrapping.as_ref(),
            (!agent_url.is_empty() && !agent_token.is_empty()).then_some(()),
        ) {
            (Some(expect), Some(wrapping), Some(())) => {
                let scratch = data_dir.join("backups");
                let view = agent_remote_view(
                    &agent_url,
                    &agent_token,
                    &expect,
                    wrapping,
                    run.as_ref()
                        .and_then(|r| r.remote_candidate.clone())
                        .as_ref(),
                    &scratch,
                )
                .await;
                remote_verification_state = view.state.to_string();
                remote_candidate_state = view.candidate_state.map(str::to_string);
                retention_qualified = view.state == "current";
                verified_point = view.point;
                retention_reason = view.reason;
            }
            _ => {
                retention_qualified = false;
                verified_point = None;
                retention_reason =
                    Some("remote target not fully configured (expectations, credential or                          recovery key missing)"
                        .into());
            }
        }
    }
    Ok(BackupStatus {
        ever_ran: run.is_some(),
        stale: run.as_ref().is_none_or(|r| r.is_stale()),
        last_run_at: run.as_ref().map(|r| r.last_run_at.to_rfc3339()),
        snapshot_id: run.as_ref().and_then(|r| r.snapshot_id.clone()),
        drill_passed: run.as_ref().is_some_and(|r| r.drill_passed),
        failure: run.as_ref().and_then(|r| r.failure.clone()),
        pushed_to: run.as_ref().and_then(|r| r.pushed_to.clone()),
        wrapping_key_present,
        schedule_installed,
        tool_copy_ok,
        schedule_supported: cfg!(target_os = "macos"),
        destination_kind,
        destination_present,
        destination_missing: run.as_ref().is_some_and(|r| r.destination_missing),
        coverage_qualification: run.as_ref().and_then(|r| r.coverage_qualification.clone()),
        // Stage04 B1b2: retention qualification reads the LIVE
        // authenticated anchor state for the current destination root —
        // never a hardcoded bool or the status file's copy.
        retention_qualified,
        last_attempt_at: run.as_ref().map(|r| r.last_run_at.to_rfc3339()),
        last_attempt_failure: run
            .as_ref()
            .and_then(|r| r.failure.as_deref())
            .map(sanitize_failure),
        verified_recovery_point: verified_point,
        retention_reason,
        last_attempt_outcome: run.as_ref().and_then(|r| r.last_attempt_outcome.clone()),
        remote_verification_state,
        remote_candidate_state,
        source_qualification_configured: config.backup_source_qualification.is_some(),
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EscrowArtifacts {
    pub sheet_path: String,
    pub usb_path: String,
}

/// Generate (first run) or re-emit the escrow artifacts into `out_dir`.
/// The frontend MUST tell the user to print the sheet and copy the USB
/// file — a key in the keychain without escrow copies is NOT off-machine.
#[tauri::command]
pub async fn backup_escrow_init(out_dir: String) -> AppResult<EscrowArtifacts> {
    // Expand a leading `~` (the UI placeholder suggests ~/Desktop), then
    // validate BEFORE writing key material: the path must resolve to an
    // absolute, existing directory — never scatter recovery artifacts
    // relative to the process CWD.
    let expanded = expand_tilde(&out_dir);
    let out = crate::commands::validate_user_path(&expanded.to_string_lossy())?;
    if !out.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "not a directory: {}",
            out.display()
        )));
    }
    // Keychain access can prompt; keep it off the async worker.
    let wrapping = tokio::task::spawn_blocking(keys::load_or_create_wrapping_key)
        .await
        .map_err(|e| AppError::Config(format!("escrow task: {e}")))?
        .map_err(backup_err)?;
    let sheet = out.join(escrow::SHEET_FILENAME);
    let usb = out.join(escrow::USB_FILENAME);
    escrow::write_recovery_sheet(&sheet, &wrapping)
        .map_err(|e| AppError::Config(format!("escrow: {e}")))?;
    escrow::write_usb_file(&usb, &wrapping)
        .map_err(|e| AppError::Config(format!("escrow: {e}")))?;
    Ok(EscrowArtifacts {
        sheet_path: sheet.to_string_lossy().into_owned(),
        usb_path: usb.to_string_lossy().into_owned(),
    })
}

/// Verify an escrow artifact (sheet or USB). Returns a status message.
#[tauri::command]
pub async fn backup_escrow_verify(file: String) -> AppResult<String> {
    let path = PathBuf::from(&file);
    let expected = tokio::task::spawn_blocking(keys::load_wrapping_key)
        .await
        .map_err(|e| AppError::Config(format!("escrow task: {e}")))?
        .ok();
    tokio::task::spawn_blocking(move || escrow::verify_artifact(&path, expected.as_ref()))
        .await
        .map_err(|e| AppError::Config(format!("escrow task: {e}")))?
        .map_err(backup_err)
}

/// Expand a leading `~/` to the user's home directory.
fn expand_tilde(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(input)
}

fn metadata_of(path: &std::path::Path) -> Option<std::fs::Metadata> {
    std::fs::metadata(path).ok()
}

/// The persisted, effective backup destination.
#[derive(Debug, Clone, PartialEq)]
enum EffectiveDestination {
    LocalOnly,
    Agent { url: String, token: String },
    Folder { path: String },
}

/// Merge install-time destination args into the persisted config and
/// validate. `None` KEEPS the stored value (the UI never re-populates
/// the token field, so a time-only reinstall must not erase the
/// credential); a URL without any token (passed or stored) is rejected —
/// the scheduled job would otherwise push with an empty credential,
/// failing unattended. Exactly one destination shape may be configured;
/// choosing the other side clears the stale one (last choice wins).
fn merge_destination(
    config: &mut medical_core::types::settings::AppConfig,
    url: Option<String>,
    token: Option<String>,
    dest: Option<String>,
) -> AppResult<EffectiveDestination> {
    // A blank string means "not provided", not "clear the stored value":
    // the UI leaves the token field empty when the user relies on the
    // stored credential, and treating Some("") as an explicit override
    // would wipe it (then fail with "a target URL needs an append
    // token", destroying the secret in the persisted config).
    let url = url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty());
    let token = token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if url.is_some() && dest.is_some() {
        return Err(AppError::InvalidInput(
            "choose one destination: the backup server (URL + token) or a folder — not both".into(),
        ));
    }
    // An actively-passed choice wins over a stale stored one of the other
    // kind (last choice wins); the loser's fields are cleared so the
    // persisted config can never hold both.
    if url.is_some() {
        config.backup_dest_path = None;
        // Stage07 B2b2: expectations bind ONE target URL — a URL change
        // invalidates them (the caller either supplies fresh ones or the
        // job refuses before any upload). Both sides are normalized the
        // SAME way (case-insensitive, trailing '/' ignored) so a
        // same-target reinstall never counts as a switch.
        if config.backup_target_url.as_deref().is_some_and(|old| {
            let a = old.trim().trim_end_matches('/');
            let b = url
                .as_deref()
                .unwrap_or_default()
                .trim()
                .trim_end_matches('/');
            !a.eq_ignore_ascii_case(b)
        }) {
            config.backup_source_qualification = None;
        }
        config.backup_target_url = url;
    }
    if token.is_some() {
        config.backup_append_token = token.map(SecretString);
    }
    if let Some(d) = dest {
        let trimmed = d.trim();
        if trimmed.is_empty() {
            return Err(AppError::InvalidInput(
                "the backup folder cannot be blank".into(),
            ));
        }
        // Actively choosing a folder: stale agent credentials AND the
        // remote expectations lose (Stage07 B2b2).
        config.backup_target_url = None;
        config.backup_append_token = None;
        config.backup_source_qualification = None;
        config.backup_dest_path = Some(trimmed.to_string());
    }
    let eff_url = config.backup_target_url.clone().unwrap_or_default();
    let eff_token = config
        .backup_append_token
        .as_ref()
        .map(|t| t.0.clone())
        .unwrap_or_default();
    let eff_dest = config.backup_dest_path.clone().unwrap_or_default();
    if !eff_url.is_empty() && !eff_token.is_empty() && !eff_dest.is_empty() {
        // Only reachable when BOTH kinds linger in stored config and the
        // call passed neither — an ambiguous state no UI flow creates.
        return Err(AppError::InvalidInput(
            "choose one destination: the backup server (URL + token) or a folder — not both".into(),
        ));
    }
    if !eff_url.is_empty() && eff_token.is_empty() {
        return Err(AppError::InvalidInput(
            "a target URL needs an append token — paste the target's \
             FERRISCRIBE_BACKUP_APPEND_TOKEN"
                .into(),
        ));
    }
    if !eff_url.is_empty() {
        // Switching to the agent clears a stale folder destination.
        config.backup_dest_path = None;
        Ok(EffectiveDestination::Agent {
            url: eff_url,
            token: eff_token,
        })
    } else if !eff_dest.is_empty() {
        // Switching to a folder clears stale agent credentials.
        config.backup_target_url = None;
        config.backup_append_token = None;
        Ok(EffectiveDestination::Folder { path: eff_dest })
    } else {
        Ok(EffectiveDestination::LocalOnly)
    }
}

/// Install the daily launchd agent (macOS only). Stages the bundled
/// sidecar to the stable `bin/` copy the plist points at, persists the
/// target URL + append token to AppConfig (encrypted DB) so "Back up now"
/// reuses them, then writes + loads the plist.
#[tauri::command]
pub async fn backup_install_schedule(
    state: tauri::State<'_, AppState>,
    hour: u32,
    minute: u32,
    url: Option<String>,
    token: Option<String>,
    dest_path: Option<String>,
) -> AppResult<String> {
    if !cfg!(target_os = "macos") {
        return Err(AppError::Config(
            "scheduled backups are macOS-only in this build (launchd); see the README for Linux systemd instructions".into(),
        ));
    }
    if hour > 23 || minute > 59 {
        return Err(AppError::InvalidInput(
            "time must be a valid 24h hour/minute".into(),
        ));
    }
    // A folder destination must be absolute AND attached at install time —
    // a typo'd, relative, or unplugged path must fail HERE, not at 3am (or
    // worse, silently). A relative path is rejected outright: launchd
    // resolves it against ITS working directory, not the user's.
    // validate_user_path enforces absolute + canonical + no system dirs
    // (a relative path would be resolved by launchd against ITS working
    // directory, not the user's), and the NORMALIZED path is what gets
    // persisted and baked into the plist — not the raw input.
    let dest_path = match dest_path
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        Some(d) => {
            let expanded = expand_tilde(d);
            let path = crate::commands::validate_user_path(&expanded.to_string_lossy())?;
            if !path.is_dir() {
                return Err(AppError::InvalidInput(
                    "backup folder not found — connect the drive and pick it again".into(),
                ));
            }
            Some(path.to_string_lossy().into_owned())
        }
        None => None,
    };

    // Persist the destination FIRST so the schedule and the in-app
    // "Back up now" share one source of truth. MERGE semantics: the UI
    // never re-populates the token field ("never shown again after
    // saving"), so a `None` argument must NOT erase a stored credential —
    // a time-only reinstall would otherwise wipe the token and the new
    // plist would push with an empty token, failing unattended.
    let destination = {
        let db = std::sync::Arc::clone(&state.db);
        let url = url.clone();
        let token = token.clone();
        let dest_path = dest_path.clone();
        let mutation = medical_stt_providers::models::cohere_settings_lock().await;
        tokio::task::spawn_blocking(move || -> AppResult<EffectiveDestination> {
            let _mutation = mutation;
            let conn = db.conn()?;
            let mut config = SettingsRepo::load_config(&conn)?;
            config.migrate();
            let merged = merge_destination(&mut config, url, token, dest_path)?;
            let tx = medical_db::unchecked_transaction_immediate(&conn)?;
            SettingsRepo::save_config(&tx, &config)?;
            if !config.onboarding_completed {
                SettingsRepo::set(&tx, "onboarding_started", "1")?;
            }
            tx.commit().map_err(medical_db::DbError::from)?;
            Ok(merged)
        })
        .await
        .map_err(|e| AppError::Config(format!("config task: {e}")))??
    };

    // Resolve the recordings dir from AppConfig (storage path when set)
    // and BAKE it into the schedule: the nightly CLI run must not need to
    // open the encrypted DB to discover it — without this, custom-folder
    // installs would silently back up an empty default recordings dir.
    let config = load_config(&state).await?;
    let recordings_dir = recordings_dir_for(&config, &state.data_dir);

    let data_dir = state.data_dir.clone();
    let (binary_path, plist_name) =
        tokio::task::spawn_blocking(move || -> AppResult<(PathBuf, String)> {
            let binary = schedule::ensure_binary_copy(&data_dir.join("bin")).map_err(backup_err)?;
            let cfg = schedule::ScheduleConfig {
                binary_path: binary.clone(),
                hour,
                minute,
                url: match &destination {
                    EffectiveDestination::Agent { url, .. } => url.clone(),
                    _ => String::new(),
                },
                token: match &destination {
                    EffectiveDestination::Agent { token, .. } => token.clone(),
                    _ => String::new(),
                },
                dest_dir: match &destination {
                    EffectiveDestination::Folder { path } => Some(PathBuf::from(path)),
                    _ => None,
                },
                snapshots_dir: data_dir.join("backups"),
                recordings_dir,
                log_dir: data_dir.join("logs"),
            };
            let plist = schedule::install(&cfg).map_err(backup_err)?;
            let name = plist
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok((binary, name))
        })
        .await
        .map_err(|e| AppError::Config(format!("schedule task: {e}")))??;

    Ok(format!(
        "Daily backup scheduled at {hour:02}:{minute:02} ({plist_name}); tool staged at {}",
        binary_path.display()
    ))
}

/// Remove the launchd agent. Idempotent.
#[tauri::command]
pub async fn backup_uninstall_schedule() -> AppResult<String> {
    if !cfg!(target_os = "macos") {
        return Err(AppError::Config("macOS-only".into()));
    }
    tokio::task::spawn_blocking(schedule::uninstall)
        .await
        .map_err(|e| AppError::Config(format!("schedule task: {e}")))?
        .map_err(backup_err)?;
    Ok("Scheduled backup removed".into())
}

/// Run the full backup job NOW (same code path as the schedule) using the
/// persisted target, emitting `backup-job` events `{kind, line}` as it
/// goes. Returns whether the job passed; the pane refreshes status after.
/// Stage07 B2b2: the structured job result EVERY consumer renders —
/// never a bool truthiness. `outcome` is "verified" |
/// "awaitingVerification" | "failed" | "skipped"; `statusWriteFailed`
/// is true when the run could not persist its status file (never an
/// ordinary successful result).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupJobResultDto {
    pub outcome: String,
    pub status_write_failed: bool,
}

#[tauri::command]
pub async fn backup_run_now(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> AppResult<BackupJobResultDto> {
    #[derive(Clone, Serialize)]
    struct JobEventPayload {
        kind: &'static str,
        line: String,
    }

    let mut config = load_config(&state).await?;
    let target = match merge_destination(&mut config, None, None, None)? {
        EffectiveDestination::Agent { url, token } => Some(job::BackupTarget::Agent { url, token }),
        EffectiveDestination::Folder { path } => Some(job::BackupTarget::Folder {
            path: PathBuf::from(path),
        }),
        EffectiveDestination::LocalOnly => None,
    };

    let db_key = tokio::task::spawn_blocking(keychain::get_db_key)
        .await
        .map_err(|e| AppError::Config(format!("keychain task: {e}")))?
        .map_err(|e| AppError::Config(format!("keychain: {e}")))?
        .ok_or_else(|| {
            // Stage03 B1b1: existing-only clinical key lookup at ALL
            // source entrypoints — the in-app run-now runs while the app
            // owns the DB, so a missing key is a typed refusal, never a
            // mint. (Explicit escrow/wrapping setup remains distinct.)
            AppError::Config(
                "no database key in the keychain; the in-app backup requires the \
                 existing key (never mints one)"
                    .into(),
            )
        })?;
    let wrapping = tokio::task::spawn_blocking(keys::load_or_create_wrapping_key)
        .await
        .map_err(|e| AppError::Config(format!("keychain task: {e}")))?
        .map_err(backup_err)?;

    let data_dir = state.data_dir.clone();
    // Stage07 B2b2: the in-app job consumes the SAME saved expectations
    // (Settings → Backup); an agent target without them is refused by
    // the job before any upload.
    let source_expectation = match &target {
        Some(job::BackupTarget::Agent { url, .. }) => {
            let expect = config.backup_source_qualification.clone();
            match expect {
                Some(e) if e.matches_target_url(url) => Some(e),
                Some(e) => {
                    return Err(AppError::Config(format!(
                        "the saved source qualification is for target {} but the configured \
                         target is {url} — re-import the admin trust export before running",
                        e.target_url
                    )));
                }
                None => {
                    return Err(AppError::Config(
                        "remote target requires imported source qualification expectations \
                         — import the admin trust export in Settings → Backup"
                            .into(),
                    ));
                }
            }
        }
        _ => None,
    };
    let cfg = job::JobConfig {
        data_dir: data_dir.clone(),
        db_path: data_dir.join("medical.db"),
        recordings_dir: recordings_dir_for(&config, &data_dir),
        keystore_path: Some(data_dir.join("config").join("keys.json")),
        target,
        keep_local: 14,
        staging_root: None,
        source_expectation,
        transport_loopback_test: false,
    };

    // Stage03 B1b1: the in-app job BORROWS the AppState's owner lease as
    // its source proof (never reacquires — AppOwner is exclusive), kept
    // alive through capture inside the blocking closure.
    let app_for_job = app.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let state = app_for_job.state::<AppState>();
        let proof: &medical_db::ownership::DataDirLease = &state._data_dir_ownership;
        job::run_backup_job(&cfg, db_key, wrapping, proof)
    })
    .await
    .map_err(|e| AppError::Config(format!("job task: {e}")))?;

    for event in &outcome.events {
        let kind = match event.kind {
            job::JobEventKind::Ok => "ok",
            job::JobEventKind::Fail => "fail",
            job::JobEventKind::Step => "step",
        };
        let _ = app.emit(
            "backup-job",
            JobEventPayload {
                kind,
                line: event.line.clone(),
            },
        );
    }
    if !outcome.success() {
        warn!("in-app backup job outcome: {:?}", outcome.outcome());
    }
    Ok(BackupJobResultDto {
        outcome: outcome.outcome().as_str().to_string(),
        status_write_failed: outcome.status_write_failed.is_some(),
    })
}

/// Wizard-time destination probe: does the folder exist, can we write
/// to it, and how much space is free. PHI-free by construction.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DestinationProbe {
    pub writable: bool,
    pub free_bytes: Option<u64>,
    pub problem: Option<String>,
}

#[tauri::command]
pub async fn backup_test_destination(dest_path: String) -> AppResult<DestinationProbe> {
    let expanded = expand_tilde(&dest_path);
    let path = crate::commands::validate_user_path(&expanded.to_string_lossy())?;
    tokio::task::spawn_blocking(move || {
        if !path.is_dir() {
            return DestinationProbe {
                writable: false,
                free_bytes: None,
                problem: Some("folder not found — connect the drive and pick it again".into()),
            };
        }
        let free_bytes = fs2::available_space(&path).ok();
        let probe = path.join(".ferriscribe-probe");
        let writable =
            std::fs::write(&probe, b"probe").is_ok() && std::fs::remove_file(&probe).is_ok();
        DestinationProbe {
            writable,
            free_bytes,
            problem: if writable {
                None
            } else {
                Some(
                    "FerriScribe can't write to this folder — check the drive's permissions".into(),
                )
            },
        }
    })
    .await
    .map_err(|e| AppError::Config(format!("probe task: {e}")))
}

/// Wizard-time agent probe (Stage07 B2b2). Two explicitly distinct
/// tiers:
///
/// - WITHOUT `qualification_json`: a legacy reachability probe (the
///   list route proves append-token auth). `qualified` stays `None` —
///   reachability is NEVER capability certification and the UI must not
///   render it as protection.
/// - WITH `qualification_json`: a checked-HTTPS capabilities probe
///   under the imported expectations (identity, mode, verifier epoch,
///   allowed scope). `qualified` is true only when the full preflight
///   passes. The probe never auto-enrolls anything, never mutates
///   config or anchors, and uses the STORED credential only when it
///   matches the saved target URL.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProbe {
    pub ok: bool,
    pub problem: Option<String>,
    pub qualified: Option<bool>,
}

#[tauri::command]
pub async fn backup_test_agent(
    state: tauri::State<'_, AppState>,
    url: String,
    token: String,
    qualification_json: Option<String>,
) -> AppResult<AgentProbe> {
    let url = url.trim().trim_end_matches('/').to_string();
    let token = token.trim().to_string();
    if url.is_empty() {
        return Ok(AgentProbe {
            ok: false,
            problem: Some("Enter the target URL.".into()),
            qualified: None,
        });
    }
    // Parse the (optional) trust export FIRST — a malformed export is an
    // actionable import error, not a reachability verdict.
    let expect = match qualification_json.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => match source_remote::parse_qualification_json(raw) {
            Ok(e) => {
                if !e.matches_target_url(&url) {
                    return Ok(AgentProbe {
                        ok: false,
                        problem: Some(format!(
                            "The trust export is for target {} — it does not match {}.",
                            e.target_url, url
                        )),
                        qualified: Some(false),
                    });
                }
                Some(e)
            }
            Err(e) => {
                return Ok(AgentProbe {
                    ok: false,
                    problem: Some(format!("Trust export rejected: {e}")),
                    qualified: Some(false),
                });
            }
        },
        _ => None,
    };
    // Credential resolution: a blank token uses the STORED credential
    // only when the saved target URL matches this probe's URL.
    let effective_token = if !token.is_empty() {
        token
    } else {
        let config = load_config(&state).await?;
        let stored_url = config.backup_target_url.unwrap_or_default();
        let matches = expect
            .as_ref()
            .map(|e| e.matches_target_url(&stored_url))
            .unwrap_or_else(|| {
                stored_url
                    .trim()
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(&url)
            });
        if !matches {
            return Ok(AgentProbe {
                ok: false,
                problem: Some(
                    "Enter the append token (the stored credential belongs to a different \
                     target)."
                        .into(),
                ),
                qualified: None,
            });
        }
        match config.backup_append_token.map(|t| t.0) {
            Some(t) if !t.is_empty() => t,
            _ => {
                return Ok(AgentProbe {
                    ok: false,
                    problem: Some("Enter both the target URL and the append token.".into()),
                    qualified: None,
                });
            }
        }
    };
    let scratch = state.data_dir.clone().join("backups");
    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| AppError::Config(format!("probe runtime: {e}")))?;
        Ok(rt.block_on(async {
            match &expect {
                Some(expect) => {
                    // Checked HTTPS capabilities probe — never the legacy
                    // list_snapshots success as certification.
                    let transport = match source_remote::CheckedSourceTransport::build(
                        &url,
                        &effective_token,
                        expect,
                        false,
                        &scratch,
                    ) {
                        Ok(t) => t,
                        Err(e) => {
                            return AgentProbe {
                                ok: false,
                                problem: Some(format!("Checked transport: {e}")),
                                qualified: Some(false),
                            };
                        }
                    };
                    match transport.retention.capabilities().await {
                        Ok(caps) => match source_remote::preflight_capabilities(&caps, expect) {
                            Ok(()) => AgentProbe {
                                ok: true,
                                problem: None,
                                qualified: Some(true),
                            },
                            Err(e) => AgentProbe {
                                ok: false,
                                problem: Some(format!(
                                    "Target does not match the trust export: {e}"
                                )),
                                qualified: Some(false),
                            },
                        },
                        Err(e) => AgentProbe {
                            ok: false,
                            problem: Some(format!("Can't reach the backup server: {e}")),
                            qualified: Some(false),
                        },
                    }
                }
                None => match medical_backup::client::BackupClient::new(&url, &effective_token)
                    .list_snapshots()
                    .await
                {
                    Ok(_) => AgentProbe {
                        ok: true,
                        problem: None,
                        qualified: None,
                    },
                    Err(e) => AgentProbe {
                        ok: false,
                        problem: Some(format!("Can't reach the backup server: {e}")),
                        qualified: None,
                    },
                },
            }
        }))
    })
    .await
    .map_err(|e| AppError::Config(format!("probe task: {e}")))?
}

/// Stage07 B2b2 result DTO — NONSECRET facts only; the token NEVER
/// appears in the DTO, logs or errors.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigureAgentResultDto {
    pub configured: bool,
    pub target_id: String,
    pub scope: String,
}

/// Manually import the admin NONSECRET trust/expectations export and
/// persist destination + expectations in ONE SettingsRepo transaction.
/// Deliberately independent of installing a schedule: the Wizard's
/// "Save target configuration" works with no launchd install, and no
/// schedule/OS change/key mint/privileged call happens here.
///
/// Semantics (fixed by the stage07 brief): a blank/None token preserves
/// the stored credential ONLY for the SAME target; switching the URL
/// requires an explicit token AND the new expectations; a folder switch
/// elsewhere clears the remote expectations; a partial invalid update
/// leaves the old config intact (validate first, save once).
#[tauri::command]
pub async fn backup_configure_agent(
    state: tauri::State<'_, AppState>,
    url: String,
    token: Option<String>,
    qualification_json: String,
) -> AppResult<ConfigureAgentResultDto> {
    let url = url.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Err(AppError::InvalidInput(
            "the target URL cannot be blank".into(),
        ));
    }
    let raw = qualification_json.trim();
    if raw.is_empty() {
        return Err(AppError::InvalidInput(
            "paste the admin trust export (nonsecret qualification JSON)".into(),
        ));
    }
    let expect = source_remote::parse_qualification_json(raw)
        .map_err(|e| AppError::InvalidInput(format!("trust export rejected: {e}")))?;
    if !expect.matches_target_url(&url) {
        return Err(AppError::InvalidInput(format!(
            "the trust export is for target {} — it does not match {}",
            expect.target_url, url
        )));
    }
    let db = std::sync::Arc::clone(&state.db);
    let token = token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || -> AppResult<ConfigureAgentResultDto> {
        let _mutation = mutation;
        let conn = db.conn()?;
        // URL-switch rule: a different target needs an explicit token —
        // never a silently reused credential.
        let mut config = SettingsRepo::load_config(&conn)?;
        config.migrate();
        let stored_url = config
            .backup_target_url
            .clone()
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_string();
        let same_target = stored_url.eq_ignore_ascii_case(&url);
        if !same_target && token.is_none() {
            return Err(AppError::InvalidInput(
                "switching the target URL requires entering the append token again".into(),
            ));
        }
        let merged = merge_destination(&mut config, Some(url.clone()), token, None)?;
        let EffectiveDestination::Agent { .. } = &merged else {
            return Err(AppError::InvalidInput(
                "expected an agent destination after merge".into(),
            ));
        };
        config.backup_source_qualification = Some(expect.clone());
        // ONE transaction: destination + expectations save or fail
        // together; a failed save leaves the old config intact.
        let tx = medical_db::unchecked_transaction_immediate(&conn)?;
        SettingsRepo::save_config(&tx, &config)?;
        if !config.onboarding_completed {
            SettingsRepo::set(&tx, "onboarding_started", "1")?;
        }
        tx.commit().map_err(medical_db::DbError::from)?;
        Ok(ConfigureAgentResultDto {
            configured: true,
            target_id: expect.target_id.clone(),
            scope: expect.scope.clone(),
        })
    })
    .await
    .map_err(|e| AppError::Config(format!("configure task: {e}")))?
}

/// Persist a folder backup destination (`backup_dest_path`) to SQLite on all
/// platforms (Windows, Linux, and macOS) without requiring a macOS `launchd`
/// schedule install. Validates the destination with `validate_user_path` +
/// directory existence + a write-permission probe, clears any stale remote
/// agent credentials/expectations via `merge_destination`, and returns the
/// committed `AppConfig` so the frontend store stays synchronized.
#[tauri::command]
pub async fn backup_configure_folder(
    state: tauri::State<'_, AppState>,
    dest_path: String,
) -> AppResult<medical_core::types::settings::AppConfig> {
    backup_configure_folder_inner(&state.db, &dest_path).await
}

/// Testable core of [`backup_configure_folder`].
pub(crate) async fn backup_configure_folder_inner(
    db: &std::sync::Arc<medical_db::Database>,
    dest_path: &str,
) -> AppResult<medical_core::types::settings::AppConfig> {
    let trimmed = dest_path.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput(
            "the backup folder cannot be blank".into(),
        ));
    }
    let expanded = expand_tilde(trimmed);
    let expanded_str = expanded.to_string_lossy().into_owned();
    let db = std::sync::Arc::clone(db);
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(
        move || -> AppResult<medical_core::types::settings::AppConfig> {
            let _mutation = mutation;
            let canonical = crate::commands::validate_writable_directory(&expanded_str, "backup")?;
            let canonical_str = canonical.to_string_lossy().into_owned();

            let conn = db.conn()?;
            let tx = medical_db::unchecked_transaction_immediate(&conn)?;
            let mut config = SettingsRepo::load_config(&tx)?;
            config.migrate();
            let merged = merge_destination(&mut config, None, None, Some(canonical_str))?;
            let EffectiveDestination::Folder { .. } = merged else {
                return Err(AppError::InvalidInput(
                    "expected a folder destination after merge".into(),
                ));
            };
            SettingsRepo::save_config(&tx, &config)?;
            if !config.onboarding_completed {
                SettingsRepo::set(&tx, "onboarding_started", "1")?;
            }
            tx.commit().map_err(medical_db::DbError::from)?;
            Ok(config)
        },
    )
    .await
    .map_err(|e| AppError::Config(format!("configure folder task: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::settings::AppConfig;

    /// K4 (Stage07 B2b2): a real SettingsRepo round-trip persists the
    /// typed qualification alongside the destination; a REJECTED trust
    /// export (parse happens before any save) leaves the old stored
    /// config byte-identical; a trust export carrying verifier/admin
    /// secret fields is refused outright (unknown-field deny).
    #[test]
    fn k4_settings_repo_roundtrip_rejected_parse_preserves_and_secret_refused() {
        let dir = tempfile::tempdir().unwrap();
        let db =
            medical_db::Database::open(&dir.path().join("t.db"), Some([0x11u8; 32])).expect("open");
        let conn = db.conn().expect("conn");

        let good_json = r#"{
            "version": 1,
            "target_url": "https://backup.example.com/",
            "target_id": "0f0e0d0c-0b0a-4901-8201-030405060708",
            "recovery_domain": "a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8",
            "key_epoch": 3,
            "verifier_epoch": 5,
            "scope": "DEVICE",
            "trust_root_pem": null
        }"#;
        let expect =
            source_remote::parse_qualification_json(good_json).expect("valid export parses");

        // Configure (the command's persistence steps, verbatim): merge +
        // expectations + ONE save.
        let mut config = SettingsRepo::load_config(&conn).expect("load");
        config.backup_target_url = Some("https://backup.example.com/".into());
        config.backup_append_token = Some(SecretString("append-token".into()));
        config.backup_source_qualification = Some(expect.clone());
        SettingsRepo::save_config(&conn, &config).expect("save");

        // Round-trip: the typed expectation survives a fresh load.
        let reloaded = SettingsRepo::load_config(&conn).expect("reload");
        assert_eq!(
            reloaded.backup_source_qualification.as_ref(),
            Some(&expect),
            "qualification persists through the real settings store"
        );
        assert_eq!(
            reloaded.backup_target_url.as_deref(),
            Some("https://backup.example.com/")
        );

        // A REJECTED export (duplicate field) never reaches the save —
        // the on-disk config stays identical to what was reloaded.
        let before = {
            let mut again = AppConfig::default();
            again.clone_from(&reloaded);
            again
        };
        // Duplicate field (scope twice) must be rejected by the strict
        // duplicate checker, and the refusal happens BEFORE any save.
        let dup = good_json.trim_end_matches('}');
        let dup = format!("{} , \"scope\": \"DEVICE\"}}", dup);
        assert!(
            source_remote::parse_qualification_json(&dup).is_err(),
            "duplicate fields must be rejected"
        );
        let after = SettingsRepo::load_config(&conn).expect("reload after refusal");
        assert_eq!(
            before.backup_source_qualification, after.backup_source_qualification,
            "a rejected export leaves the stored expectations untouched"
        );
        assert_eq!(
            before.backup_target_url, after.backup_target_url,
            "and the stored destination untouched"
        );

        // A trust export smuggling a verifier/admin secret is refused:
        // unknown fields are DENIED, so there is no shape in which the
        // source is handed (or stores) verifier credentials.
        let smuggled = good_json.replace(
            "\"scope\": \"DEVICE\",",
            "\"verifier_token\": \"super-secret\", \"scope\": \"DEVICE\",",
        );
        let err = source_remote::parse_qualification_json(&smuggled)
            .expect_err("verifier secrets are not part of the export");
        assert!(
            err.to_string().to_lowercase().contains("unknown"),
            "explicit unknown-field refusal: {err}"
        );
    }

    /// K4: folder switch clears remote expectations AND credentials;
    /// same-target blank token / time-only reinstall preserves them.
    #[test]
    fn k4_folder_switch_clears_expectations_same_target_preserves() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("https://t.example/".into());
        config.backup_append_token = Some(SecretString("tok".into()));
        config.backup_source_qualification = Some(
            source_remote::parse_qualification_json(
                r#"{"version":1,"target_url":"https://t.example/","target_id":"0f0e0d0c-0b0a-4901-8201-030405060708","recovery_domain":"a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8","key_epoch":1,"verifier_epoch":1,"scope":"DEVICE","trust_root_pem":null}"#,
            )
            .expect("valid"),
        );

        // Same target, blank token, no destination: everything preserved.
        let mut kept = config.clone();
        let d = merge_destination(
            &mut kept,
            Some("https://t.example/".into()),
            Some("".into()),
            None,
        )
        .expect("merge");
        assert!(matches!(d, EffectiveDestination::Agent { .. }));
        assert!(kept.backup_source_qualification.is_some());
        assert_eq!(
            kept.backup_append_token.as_ref().map(|t| t.0.as_str()),
            Some("tok")
        );

        // Folder switch: remote facts and credentials all cleared.
        let mut switched = config;
        let d = merge_destination(&mut switched, None, None, Some("/Volumes/Backup".into()))
            .expect("merge");
        assert!(matches!(d, EffectiveDestination::Folder { .. }));
        assert!(switched.backup_source_qualification.is_none());
        assert!(switched.backup_target_url.is_none());
        assert!(switched.backup_append_token.is_none());
        assert_eq!(
            switched.backup_dest_path.as_deref(),
            Some("/Volumes/Backup")
        );

        // A DIFFERENT target URL invalidates the stored expectations
        // (fresh export required) even when a token is supplied.
        let mut url_switch = kept;
        let d = merge_destination(
            &mut url_switch,
            Some("https://other.example/".into()),
            Some("tok2".into()),
            None,
        )
        .expect("merge");
        assert!(matches!(d, EffectiveDestination::Agent { .. }));
        assert!(
            url_switch.backup_source_qualification.is_none(),
            "stale expectations do not survive a target change"
        );
    }

    /// K5 (Stage07 B2b2): the job-result IPC contract is EXACT — the
    /// four-valued outcome enum maps to precisely the TS union
    /// {"verified","awaitingVerification","failed","skipped"}, and the
    /// DTO serializes to literally {outcome, statusWriteFailed} in
    /// camelCase. `awaitingVerification` is a QUEUED upload: strictly
    /// NOT success (no boolean truthiness anywhere in the chain), and a
    /// status-write failure is carried explicitly, never folded into a
    /// plain success.
    #[test]
    fn k5_job_result_dto_outcome_enum_literal_json() {
        use medical_backup::job::{JobAttemptOutcome, JobOutcome};

        // The wire strings are exactly the TS union — nothing else can
        // appear on the IPC boundary.
        let all = [
            (JobAttemptOutcome::Verified, "verified"),
            (
                JobAttemptOutcome::AwaitingVerification,
                "awaitingVerification",
            ),
            (JobAttemptOutcome::Failed, "failed"),
            (JobAttemptOutcome::Skipped, "skipped"),
        ];
        for (variant, wire) in all {
            assert_eq!(variant.as_str(), wire);
        }

        // Literal JSON shape for BOTH statusWriteFailed values.
        for failed_write in [false, true] {
            let dto = BackupJobResultDto {
                outcome: JobAttemptOutcome::AwaitingVerification.as_str().to_string(),
                status_write_failed: failed_write,
            };
            let json = serde_json::to_value(&dto).unwrap();
            let obj = json.as_object().unwrap();
            let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
            keys.sort();
            assert_eq!(keys, vec!["outcome", "statusWriteFailed"]);
            assert_eq!(obj["outcome"], serde_json::json!("awaitingVerification"));
            assert_eq!(obj["statusWriteFailed"], serde_json::json!(failed_write));
        }

        // A queued upload is never success — outcome() is the consumer
        // contract, success() stays STRICTLY verified.
        let queued = JobOutcome {
            status: medical_backup::status::BackupRunStatus {
                last_run_at: chrono::Utc::now(),
                snapshot_id: Some("snap-q".into()),
                drill_passed: true,
                pushed_to: Some("https://t.example/".into()),
                failure: None,
                destination_missing: false,
                coverage: None,
                coverage_qualification: None,
                verified_recovery_point: None,
                last_attempt_outcome: Some("awaitingVerification".into()),
                remote_candidate: None,
            },
            events: vec![],
            skipped: false,
            status_write_failed: Some("disk full".into()),
        };
        assert_eq!(queued.outcome(), JobAttemptOutcome::AwaitingVerification);
        assert!(
            !queued.success(),
            "a queued-but-unverified upload is never success()"
        );
        let dto = BackupJobResultDto {
            outcome: queued.outcome().as_str().to_string(),
            status_write_failed: queued.status_write_failed.is_some(),
        };
        assert_eq!(dto.outcome, "awaitingVerification");
        assert!(dto.status_write_failed);

        // LEGACY absence: a status with NO last_attempt_outcome maps to
        // Failed — absent fields are never synthesized healthy.
        let mut legacy = queued;
        legacy.status.last_attempt_outcome = None;
        assert_eq!(legacy.outcome(), JobAttemptOutcome::Failed);
    }

    /// K5: the status DTO's Stage07 fields serialize camelCase with the
    /// exact TS-facing value domain, and the two remote facts stay TWO
    /// separate fields (a current anchor can coexist with a newer
    /// pending candidate — never collapsed into one green success).
    #[test]
    fn k5_status_dto_remote_states_camelcase_and_two_facts() {
        let status = BackupStatus {
            ever_ran: true,
            last_run_at: Some("2026-11-06T00:00:00Z".into()),
            snapshot_id: Some("snap-1".into()),
            drill_passed: false,
            stale: false,
            failure: None,
            pushed_to: Some("https://t.example/".into()),
            wrapping_key_present: true,
            schedule_installed: false,
            tool_copy_ok: true,
            schedule_supported: true,
            destination_kind: "agent".into(),
            destination_present: true,
            destination_missing: false,
            coverage_qualification: Some("DEVICE".into()),
            retention_qualified: true,
            last_attempt_at: Some("2026-11-06T00:00:00Z".into()),
            last_attempt_failure: None,
            verified_recovery_point: None,
            retention_reason: None,
            last_attempt_outcome: Some("awaitingVerification".into()),
            remote_verification_state: "current".into(),
            remote_candidate_state: Some("awaitingVerification".into()),
            source_qualification_configured: true,
        };
        let json = serde_json::to_value(&status).unwrap();
        let obj = json.as_object().unwrap();
        for key in [
            "lastAttemptOutcome",
            "remoteVerificationState",
            "remoteCandidateState",
            "sourceQualificationConfigured",
        ] {
            assert!(obj.contains_key(key), "camelCase {key} present");
        }
        // Older contract fields unchanged.
        for key in [
            "retentionQualified",
            "verifiedRecoveryPoint",
            "destinationKind",
        ] {
            assert!(obj.contains_key(key), "camelCase {key} retained");
        }
        assert_eq!(
            obj["lastAttemptOutcome"],
            serde_json::json!("awaitingVerification")
        );
        assert_eq!(obj["remoteVerificationState"], serde_json::json!("current"));
        assert_eq!(
            obj["remoteCandidateState"],
            serde_json::json!("awaitingVerification")
        );
        assert_eq!(
            obj["sourceQualificationConfigured"],
            serde_json::json!(true)
        );

        // The value domains the TS union types declare (Stage09 P2 adds
        // the exact additive `noAnchor` state).
        for v in [
            "notApplicable",
            "unconfigured",
            "unavailable",
            "noAnchor",
            "unqualified",
            "current",
        ] {
            let mut s = status.clone();
            s.remote_verification_state = v.into();
            let j = serde_json::to_value(&s).unwrap();
            assert_eq!(j["remoteVerificationState"], serde_json::json!(v));
        }
        for v in ["awaitingVerification", "current", "superseded"] {
            let mut s = status.clone();
            s.remote_candidate_state = Some(v.into());
            let j = serde_json::to_value(&s).unwrap();
            assert_eq!(j["remoteCandidateState"], serde_json::json!(v));
        }
        let mut s = status;
        s.remote_candidate_state = None;
        let j = serde_json::to_value(&s).unwrap();
        assert_eq!(j["remoteCandidateState"], serde_json::json!(null));
    }

    /// K5: the LIVE append-role view surfaces wrong bindings and refresh
    /// failures as explicit, sanitized states — never a cached green.
    /// A wrong local binding is `unqualified`; an unreachable target is
    /// `unavailable` with a bounded reason, while durable pending
    /// candidate facts STILL render as awaitingVerification (two facts,
    /// not one contradictory green).
    #[tokio::test]
    async fn k5_agent_remote_view_wrong_binding_and_refresh_error() {
        let wrapping = [0xC1u8; 32];
        let domain = medical_backup::retention::recovery_domain(&wrapping);
        let mk_expect = |url: &str, recovery_domain: String| {
            source_remote::parse_qualification_json(&format!(
                r#"{{"version":1,"target_url":"{url}","target_id":"0f0e0d0c-0b0a-4901-8201-030405060708","recovery_domain":"{recovery_domain}","key_epoch":1,"verifier_epoch":1,"scope":"DEVICE","trust_root_pem":null}}"#
            ))
            .expect("valid export")
        };

        // (1) WRONG BINDING: the export's recovery domain does not match
        // the wrapping key actually in hand → unqualified, before any
        // network traffic.
        let wrong = mk_expect("https://127.0.0.1:1/", "11".repeat(32));
        let scratch = tempfile::tempdir().unwrap();
        let view = agent_remote_view(
            "https://127.0.0.1:1/",
            "append-token",
            &wrong,
            &wrapping,
            None,
            scratch.path(),
        )
        .await;
        assert_eq!(view.state, "unqualified", "reason: {:?}", view.reason);
        assert!(view.point.is_none(), "never a point on refused binding");
        let reason = view.reason.expect("explicit refusal reason");
        assert!(
            reason.contains("recovery domain"),
            "names the mismatched dimension: {reason}"
        );

        // (2) EXPLICIT REFRESH ERROR: correct bindings, unreachable
        // target → unavailable (honest), with the durable pending
        // candidate STILL awaitingVerification.
        let expect = mk_expect("https://127.0.0.1:1/", domain);
        let pending = status::RemoteCandidateFacts {
            target_id: expect.target_id.clone(),
            recovery_domain: expect.recovery_domain.clone(),
            key_epoch: expect.key_epoch,
            verifier_epoch: expect.verifier_epoch,
            scope: expect.scope.clone(),
            snapshot_id: "snap-pending".into(),
            envelope_sha256: "ab".repeat(32),
            commit_sequence: 7,
        };
        let view = agent_remote_view(
            "https://127.0.0.1:1/",
            "append-token",
            &expect,
            &wrapping,
            Some(&pending),
            scratch.path(),
        )
        .await;
        assert_eq!(view.state, "unavailable", "reason: {:?}", view.reason);
        assert!(view.point.is_none(), "no point without a live read");
        assert!(view.reason.is_some(), "refresh error is explicit");
        assert_eq!(
            view.candidate_state,
            Some("awaitingVerification"),
            "pending facts survive a failed refresh — two separate facts"
        );
    }

    /// Stage09 P2 (M2): the NoAnchor branch of the ACTUAL backend
    /// mapping emits the exact additive wire state `noAnchor` — never
    /// `unqualified` — and the literal serialized camelCase status JSON
    /// carries `remoteVerificationState:"noAnchor"` for the TS union.
    /// A GENUINE identity refusal keeps `unqualified`; a pending
    /// candidate survives alongside NoAnchor as its own fact.
    #[test]
    fn s9_no_anchor_is_exact_noanchor_wire_state_never_trust_mismatch() {
        // NoAnchor WITHOUT pending facts.
        let view = map_current_read(CurrentRead::NoAnchor, None);
        assert_eq!(view.state, "noAnchor");
        assert!(view.point.is_none());
        assert_eq!(view.candidate_state, None);

        // NoAnchor WITH a pending candidate: two separate facts — the
        // pending upload stays awaitingVerification, and the state is
        // still noAnchor (never a trust mismatch).
        let view = map_current_read(CurrentRead::NoAnchor, Some("awaitingVerification"));
        assert_eq!(view.state, "noAnchor");
        assert_eq!(view.candidate_state, Some("awaitingVerification"));
        assert!(view.point.is_none());

        // GENUINE identity/contradiction refusals keep `unqualified`.
        let refused = map_current_read(
            CurrentRead::Unqualified("anchors response identity does not match".into()),
            None,
        );
        assert_eq!(refused.state, "unqualified");
        assert!(refused.point.is_none());

        // Availability failures stay `unavailable`.
        let down = map_current_read(CurrentRead::Unavailable("current read failed".into()), None);
        assert_eq!(down.state, "unavailable");

        // Literal serialized camelCase JSON the TS consumer parses.
        let status = BackupStatus {
            ever_ran: true,
            last_run_at: Some("2026-11-06T00:00:00Z".into()),
            snapshot_id: Some("snap-p2".into()),
            drill_passed: false,
            stale: false,
            failure: None,
            pushed_to: Some("https://t.example/".into()),
            wrapping_key_present: true,
            schedule_installed: false,
            tool_copy_ok: true,
            schedule_supported: true,
            destination_kind: "agent".into(),
            destination_present: true,
            destination_missing: false,
            coverage_qualification: None,
            retention_qualified: false,
            last_attempt_at: Some("2026-11-06T00:00:00Z".into()),
            last_attempt_failure: None,
            verified_recovery_point: None,
            retention_reason: Some("no verified remote anchor yet".into()),
            last_attempt_outcome: Some("awaitingVerification".into()),
            remote_verification_state: view.state.to_string(),
            remote_candidate_state: view.candidate_state.map(str::to_string),
            source_qualification_configured: true,
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(
            json["remoteVerificationState"],
            serde_json::json!("noAnchor")
        );
        assert_eq!(
            json["remoteCandidateState"],
            serde_json::json!("awaitingVerification")
        );
        // A genuine refusal serializes `unqualified` — the two states
        // are distinct on the wire, so no consumer can conflate them.
        let mut refused_status = status;
        refused_status.remote_verification_state = refused.state.to_string();
        let j2 = serde_json::to_value(&refused_status).unwrap();
        assert_eq!(
            j2["remoteVerificationState"],
            serde_json::json!("unqualified")
        );
    }

    /// Ship-blocker regression: a time-only reinstall (None args) must
    /// never erase a stored target/token.
    #[test]
    fn merge_destination_preserves_stored_values_on_none_args() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("http://t:8741".into());
        config.backup_append_token = Some(SecretString("secret".into()));

        let d = merge_destination(&mut config, None, None, None).expect("merge");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "http://t:8741".into(),
                token: "secret".into()
            }
        );
        // And the config still holds them.
        assert_eq!(
            config.backup_append_token.as_ref().map(|t| t.0.as_str()),
            Some("secret")
        );
    }
    /// Regression: the wizard's token field is blank when the user
    /// relies on the stored credential, and the frontend used to send
    /// `""` — which wiped the stored token and failed the install.
    /// Blank strings must behave exactly like `None`.
    #[test]
    fn merge_destination_blank_strings_keep_stored_values() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("http://t:8741".into());
        config.backup_append_token = Some(SecretString("secret".into()));

        let d = merge_destination(&mut config, Some("  ".into()), Some("".into()), None)
            .expect("merge");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "http://t:8741".into(),
                token: "secret".into()
            }
        );
        assert_eq!(
            config.backup_append_token.as_ref().map(|t| t.0.as_str()),
            Some("secret")
        );
    }

    #[test]
    fn merge_destination_updates_when_provided() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("http://old:1".into());
        let d = merge_destination(
            &mut config,
            Some("http://new:2".into()),
            Some("tok".into()),
            None,
        )
        .expect("merge");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "http://new:2".into(),
                token: "tok".into()
            }
        );
    }

    /// A URL with no token anywhere must be rejected AT INSTALL TIME —
    /// not discovered by a failing unattended 3am push.
    #[test]
    fn merge_destination_rejects_url_without_token() {
        let mut config = AppConfig::default();
        let err = merge_destination(&mut config, Some("http://t:8741".into()), None, None);
        assert!(err.is_err(), "fresh config + URL + no token must fail");

        // Also when a token was never stored and only the URL is re-sent.
        config.backup_target_url = Some("http://t:8741".into());
        config.backup_append_token = None;
        assert!(merge_destination(&mut config, Some("http://t:8741".into()), None, None).is_err());

        // A stored token satisfies the requirement.
        config.backup_append_token = Some(SecretString("kept".into()));
        let d = merge_destination(&mut config, Some("http://t:8741".into()), None, None).unwrap();
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "http://t:8741".into(),
                token: "kept".into()
            }
        );
    }

    /// Local-only schedules (no URL, no token) are fine.
    #[test]
    fn merge_destination_allows_local_only() {
        let mut config = AppConfig::default();
        assert_eq!(
            merge_destination(&mut config, None, None, None).unwrap(),
            EffectiveDestination::LocalOnly
        );
    }

    #[test]
    fn merge_destination_switching_to_folder_clears_agent() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("http://t:8741".into());
        config.backup_append_token = Some(SecretString("tok".into()));
        let d =
            merge_destination(&mut config, None, None, Some("/Volumes/BK".into())).expect("switch");
        assert_eq!(
            d,
            EffectiveDestination::Folder {
                path: "/Volumes/BK".into()
            }
        );
        assert_eq!(config.backup_target_url, None);
        assert_eq!(config.backup_append_token, None);
    }

    #[test]
    fn merge_destination_switching_to_agent_clears_folder() {
        let mut config = AppConfig::default();
        config.backup_dest_path = Some("/Volumes/BK".into());
        let d = merge_destination(
            &mut config,
            Some("http://t:8741".into()),
            Some("tok".into()),
            None,
        )
        .expect("switch");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "http://t:8741".into(),
                token: "tok".into()
            }
        );
        assert_eq!(config.backup_dest_path, None);
    }

    #[test]
    fn merge_destination_rejects_blank_dest() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("http://t:8741".into());
        config.backup_append_token = Some(SecretString("tok".into()));
        // A whitespace-only dest must neither switch destinations nor
        // clear the stored agent credentials.
        assert!(merge_destination(&mut config, None, None, Some("   ".into())).is_err());
        assert_eq!(config.backup_target_url.as_deref(), Some("http://t:8741"));
        assert!(config.backup_append_token.is_some());
    }

    #[test]
    fn merge_destination_rejects_both_passed_in_one_call() {
        let mut config = AppConfig::default();
        assert!(
            merge_destination(
                &mut config,
                Some("http://t:8741".into()),
                None,
                Some("/Volumes/BK".into())
            )
            .is_err()
        );
    }

    #[test]
    fn merge_destination_rejects_both_lingering_in_stored_config() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("http://t:8741".into());
        config.backup_append_token = Some(SecretString("tok".into()));
        config.backup_dest_path = Some("/Volumes/BK".into());
        assert!(merge_destination(&mut config, None, None, None).is_err());
    }

    // ── Stage04 B1b2 (H7): truthful status lifecycle ────────────────────

    /// H7: a REAL local job produces a durable anchor; the DTO derivation
    /// reads the LIVE authenticated state (not the status copy) and the
    /// literal serialized JSON carries the exact camelCase contract the
    /// TS consumer parses.
    #[test]
    fn h7_real_job_to_dto_literal_json_shape() {
        use medical_backup::job::{self, JobConfig};
        use std::collections::HashMap;

        let data = tempfile::tempdir().unwrap();
        let db_key = [0xF1u8; 32];
        let wrapping = [0xF2u8; 32];
        // Synthetic DB + audio fixture (same shape as the backup crate's).
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(
                &conn,
                &medical_core::types::recording::Recording::new(
                    "a.enc".to_string(),
                    recordings.join("a.enc"),
                ),
            )
            .unwrap();
            std::fs::write(
                recordings.join("a.enc"),
                medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF h7 audio")
                    .unwrap(),
            )
            .unwrap();
        }
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = job::run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(outcome.success(), "events: {:?}", outcome.events);

        // LIVE derivation for the current local root.
        let root = data.path().join("backups");
        let (qualified, point, reason) =
            derive_retention_view("local-only", Some(&root), Some(&wrapping));
        assert!(qualified, "reason: {reason:?}");
        let point = point.expect("verified point DTO");

        // The literal serialized JSON shape the TS consumer receives.
        let json = serde_json::to_value(&point).unwrap();
        let obj = json.as_object().expect("object");
        for key in [
            "snapshotId",
            "verifiedAt",
            "scope",
            "coverage",
            "envelopeSha256",
            "anchorGeneration",
            "destinationKind",
            "rootId",
            "retentionQualified",
        ] {
            assert!(obj.contains_key(key), "camelCase field {key} present");
        }
        assert_eq!(obj["destinationKind"], serde_json::json!("local"));
        assert_eq!(obj["scope"], serde_json::json!("DEVICE"));
        assert_eq!(obj["retentionQualified"], serde_json::json!(true));
        let cov = obj["coverage"].as_object().expect("coverage object");
        for key in [
            "scope",
            "required",
            "captured",
            "excludedRemote",
            "pending",
            "missingRequired",
            "unknown",
            "audioFree",
            "pendingReservations",
        ] {
            assert!(cov.contains_key(key), "coverage camelCase {key}");
        }
        // The persisted status separates attempt from verified point.
        let persisted = medical_backup::status::read_status(data.path()).unwrap();
        let vp = persisted.verified_recovery_point.expect("point");
        assert_eq!(vp.snapshot_id, obj["snapshotId"].as_str().unwrap());
        assert!(vp.retention_qualified);
        assert_eq!(vp.destination_kind, "local");

        let _ = HashMap::<String, u8>::new(); // keep the import used shape minimal
    }

    /// H7: a legacy raw status (pre-v4 fields) deserializes UNQUALIFIED,
    /// and a status copy cannot certify a wrong/unavailable root.
    #[test]
    fn h7_legacy_status_and_wrong_root_degrade_safely() {
        // Legacy status file: no coverage, no verified point.
        let data = tempfile::tempdir().unwrap();
        let json = format!(
            "{{\"last_run_at\":\"{}\",\"snapshot_id\":\"snap-old\",\"drill_passed\":true,\"pushed_to\":null,\"failure\":null}}",
            chrono::Utc::now().to_rfc3339()
        );
        std::fs::write(data.path().join(medical_backup::status::STATUS_FILE), json).unwrap();
        let run = medical_backup::status::read_status(data.path()).unwrap();
        assert!(run.drill_passed, "legacy run parsed");
        assert!(
            run.verified_recovery_point.is_none(),
            "absent = unqualified"
        );
        assert!(run.coverage.is_none());

        // A copied status file cannot certify a DIFFERENT root: derive
        // against an empty foreign root → not qualified, never green.
        let foreign = tempfile::tempdir().unwrap();
        let (qualified, point, reason) =
            derive_retention_view("folder", Some(foreign.path()), Some(&[0xABu8; 32]));
        assert!(!qualified);
        assert!(point.is_none());
        assert!(reason.is_some(), "reason names the limitation");

        // Missing drive: root unavailable → degrade.
        let (qualified, _, reason) = derive_retention_view(
            "folder",
            Some(std::path::Path::new("/nonexistent-store-root")),
            Some(&[0xABu8; 32]),
        );
        assert!(!qualified);
        assert!(reason.is_some());

        // Agent destination: protection is the LIVE bounded current-anchor
        // readback (Stage07 B2b2) — the sync view alone can NEVER certify
        // a remote target green; it names the limitation instead.
        let (qualified, point, reason) = derive_retention_view("agent", None, Some(&[0xABu8; 32]));
        assert!(!qualified);
        assert!(point.is_none());
        assert!(
            reason.unwrap().contains("live current-anchor read"),
            "Stage07 agent wording names the live-read authority"
        );

        // No wrapping key at all: cannot certify.
        let (qualified, _, _) = derive_retention_view("folder", Some(foreign.path()), None);
        assert!(!qualified);
    }

    /// H7: corrupt anchor state on the CURRENT root degrades safely —
    /// the view can never certify green over unreadable/inauthentic
    /// managed state (copy-status/hardcoded-bool cannot fake it).
    #[test]
    fn h7_corrupt_anchor_state_degrades_never_green() {
        use medical_backup::job::{self, JobConfig};
        let data = tempfile::tempdir().unwrap();
        let db_key = [0xF5u8; 32];
        let wrapping = [0xF6u8; 32];
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(
                &conn,
                &medical_core::types::recording::Recording::new(
                    "a.enc".to_string(),
                    recordings.join("a.enc"),
                ),
            )
            .unwrap();
            std::fs::write(
                recordings.join("a.enc"),
                medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF h7b audio")
                    .unwrap(),
            )
            .unwrap();
        }
        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: recordings,
            keystore_path: None,
            target: None,
            keep_local: 14,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = job::run_backup_job(&cfg, db_key, wrapping, &lease);
        assert!(outcome.success(), "events: {:?}", outcome.events);
        let root = data.path().join("backups");

        // Green first: the real authenticated derivation qualifies.
        let (qualified, point, _) =
            derive_retention_view("local-only", Some(&root), Some(&wrapping));
        assert!(qualified);
        assert!(point.is_some());

        // FAULT: corrupt the durable anchor state bytes.
        let state_path = root.join(medical_backup::retention::STATE_FILE);
        let good = std::fs::read(&state_path).unwrap();
        let mut corrupt = good.clone();
        let mid = corrupt.len() / 2;
        corrupt[mid] ^= 0xFF;
        std::fs::write(&state_path, &corrupt).unwrap();

        let (qualified, point, reason) =
            derive_retention_view("local-only", Some(&root), Some(&wrapping));
        assert!(
            !qualified,
            "corrupt state can never certify the current root green"
        );
        assert!(point.is_none());
        assert!(reason.is_some(), "the limitation is named, not swallowed");

        // Repair (restore the exact good bytes) → green again: the
        // degradation is state-driven, not a cached refusal.
        std::fs::write(&state_path, &good).unwrap();
        let (qualified, point, _) =
            derive_retention_view("local-only", Some(&root), Some(&wrapping));
        assert!(qualified, "repaired state requalifies");
        assert!(point.is_some());
    }

    /// H7: attempt-failure text is bounded and redacts paths.
    #[test]
    fn h7_sanitize_failure_redacts_paths() {
        let raw = "backup destination not available: /Volumes/MyDisk/Backups (site 3)";
        let out = sanitize_failure(raw);
        assert!(out.contains("[path]"), "path redacted: {out}");
        assert!(!out.contains("/Volumes"), "no raw path: {out}");
        assert!(!out.contains('~'), "no home paths");
        let long = sanitize_failure(&"word ".repeat(200));
        assert!(long.len() < 260, "bounded: {}", long.len());
    }

    /// H7: the status-read key path is READ-ONLY — a counting provider
    /// sentinel proves zero writes for the wrapping-key lookup + view
    /// derivation (a None-on-empty lookup is NOT the zero-access proof).
    #[test]
    fn h7_status_derivation_performs_zero_key_writes_proven_by_counting_sentinel() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Provider-scope discipline: hold the process-wide serial lock for
        // the whole bracket — `with_test_provider` alone does NOT take it,
        // and an unserialized clear here races a parallel
        // `KeychainMockGuard` test (observed: the no-provider sentinel
        // fired inside g3's capture window under default concurrency).
        let _serial = medical_security::keychain::serial_test_lock();

        #[derive(Default)]
        struct Counting {
            reads: AtomicUsize,
            writes: AtomicUsize,
            deletes: AtomicUsize,
        }
        struct CountingProvider {
            key: [u8; 32],
            counts: Arc<Counting>,
        }
        impl medical_security::keychain::SecretProvider for CountingProvider {
            fn get_secret(
                &self,
                _account: &str,
            ) -> Result<Option<[u8; 32]>, medical_security::keychain::KeychainError> {
                self.counts.reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(self.key))
            }
            fn set_secret(
                &self,
                _account: &str,
                _key: [u8; 32],
            ) -> Result<(), medical_security::keychain::KeychainError> {
                self.counts.writes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn delete_secret(
                &self,
                _account: &str,
            ) -> Result<(), medical_security::keychain::KeychainError> {
                self.counts.deletes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        let counts = Arc::new(Counting::default());
        let key = [0x77u8; 32];
        let snapshot_counts = counts.clone();
        medical_security::keychain::with_test_provider(
            CountingProvider {
                key,
                counts: snapshot_counts,
            },
            || {
                // The status-read path's key usage: existing-only load +
                // derive.
                let loaded = medical_backup::keys::load_wrapping_key().unwrap();
                assert_eq!(loaded, key);
                let root = tempfile::tempdir().unwrap();
                let _ = derive_retention_view("local-only", Some(root.path()), Some(&loaded));
            },
        );
        assert!(counts.reads.load(Ordering::SeqCst) >= 1, "reads observed");
        assert_eq!(counts.writes.load(Ordering::SeqCst), 0, "zero writes");
        assert_eq!(counts.deletes.load(Ordering::SeqCst), 0, "zero deletes");
    }

    // ── Stage03 B1b1 G3: REAL producers contend with a REAL capture ────

    /// G3 integration: the actual guarded production producers — import
    /// PUBLICATION (+ its in-place encryption), stop-path in-place
    /// encryption REPLACEMENT, Purge-Now IMMEDIATE cleanup, and the
    /// pending-removals RETRY sweep — contend with a live v4 PrivateCopy
    /// capture at deterministic points INSIDE the guarded window. The
    /// `CaptureObserver` seam (same injectable-observation class as
    /// `capacity_probe`) fires synchronously on the capture thread, so
    /// the artifact guard is provably held at each producer call — no
    /// sleeps, no polling, no hand-written stand-in core. Every producer
    /// must DEFER (typed Busy semantics: durable intent kept, bytes
    /// untouched) and the capture must still complete with coherent
    /// frozen membership; after release, the SAME process completes each
    /// deferred producer and a second capture succeeds.
    #[test]
    fn g3_actual_producers_defer_inside_real_capture_windows() {
        use medical_backup::coverage::BackupScope;
        use medical_backup::drill::run_drill;
        use medical_backup::snapshot::{
            BuildOptions, CaptureObserver, StagingMode, build_snapshot, verify_snapshot,
        };
        use medical_core::types::recording::Recording;
        use medical_db::audio_artifacts::{
            AudioArtifactsRepo, AudioObligation, AudioPlacement, EvidenceCategory,
            VerifiedAeadEvidence,
        };
        use medical_db::content_sync::ContentSyncRepo;
        use medical_db::recordings::RecordingsRepo;
        use medical_security::file_crypto::{
            derive_file_key, encrypt_bytes_with_key, is_encrypted,
        };
        use uuid::Uuid;

        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        let db_key = [0x5Au8; 32];
        let wrapping_key = [0x77u8; 32];
        // The synthetic-key seam: encrypt-in-place derives the SAME file
        // key the capture's staged-copy authentication uses.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key(db_key);

        let db_path = data_dir.join("medical.db");
        let recordings = data_dir.join("recordings");
        std::fs::create_dir_all(&recordings).expect("recordings dir");
        let wav_key = derive_file_key(&db_key);
        let db = std::sync::Arc::new(medical_db::Database::open(&db_path, Some(db_key)).unwrap());

        // settings: default recordings dir, no retention filter
        {
            let conn = db.conn().unwrap();
            let mut cfg = AppConfig::default();
            cfg.retention_days = None;
            medical_db::settings::SettingsRepo::save_config(&conn, &cfg).expect("settings");
        }

        let seed_finalized = |conn: &rusqlite::Connection, name: &str, plain: &str| -> Uuid {
            let rec = Recording::new("{}".to_string(), recordings.join(name));
            RecordingsRepo::insert(conn, &rec).expect("insert");
            let blob = encrypt_bytes_with_key(&wav_key, plain.as_bytes()).expect("enc");
            std::fs::write(recordings.join(name), &blob).expect("write audio");
            let res = AudioArtifactsRepo::reserve(
                conn,
                &rec.id,
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                EvidenceCategory::LocalCapture,
                None,
            )
            .expect("reserve");
            let binding_gen = AudioArtifactsRepo::publish_binding(
                conn,
                &rec.id,
                &recordings.join(name),
                Some(blob.len() as u64),
                &res.generation,
                EvidenceCategory::LocalCapture,
                None,
            )
            .expect("publish");
            AudioArtifactsRepo::finalize(
                conn,
                &rec.id,
                &binding_gen,
                &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
                EvidenceCategory::LocalCapture,
            )
            .expect("finalize");
            rec.id
        };

        // Row 1: finalized → CAPTURED by the snapshot.
        let _finalized_id = seed_finalized(&db.conn().unwrap(), "finalized.enc", "G3 finalized");
        // Row 2: finalized then soft-deleted (retained Trash) → CAPTURED;
        // the purge producer below targets it DURING the capture window.
        let victim_id = seed_finalized(&db.conn().unwrap(), "victim.enc", "G3 victim");
        {
            let conn = db.conn().unwrap();
            let past = (chrono::Utc::now() - chrono::TimeDelta::days(1))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            conn.execute(
                "UPDATE recordings SET deleted_at = ?1 WHERE id = ?2 AND deleted_at IS NULL",
                rusqlite::params![past, victim_id.to_string()],
            )
            .expect("tombstone");
        }
        // Row 3: stopped-recording plaintext, pending encryption → the
        // REPLACEMENT producer targets it mid-copy-window. PENDING rows
        // are scope-excluded, never captured.
        let plain_file = recordings.join("plain.wav");
        std::fs::write(&plain_file, b"RIFF g3 pending plaintext wav bytes").expect("plain");
        let plain_rec = Recording::new("{}".to_string(), plain_file.clone());
        let plain_id = plain_rec.id;
        {
            let conn = db.conn().unwrap();
            RecordingsRepo::insert(&conn, &plain_rec).expect("insert plain");
            conn.execute(
                "UPDATE recordings SET encryption_pending = 1 WHERE id = ?1",
                [&plain_id.to_string()],
            )
            .expect("flag pending");
            let res = AudioArtifactsRepo::reserve(
                &conn,
                &plain_id,
                AudioObligation::Required,
                AudioPlacement::RequiredHere,
                EvidenceCategory::LocalCapture,
                None,
            )
            .expect("reserve plain");
            let plain_gen = AudioArtifactsRepo::publish_binding(
                &conn,
                &plain_id,
                &plain_file,
                Some(34),
                &res.generation,
                EvidenceCategory::LocalCapture,
                None,
            )
            .expect("publish plain");

            // Import source: a REAL generated WAV (the publication
            // producer converts/copies it into the recordings dir).
            let import_src = tmp.path().join("g3-import.wav");
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 8000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer = hound::WavWriter::create(&import_src, spec).expect("wav writer");
            for i in 0..400i32 {
                writer.write_sample((i % 128 - 64) as i16).expect("sample");
            }
            writer.finalize().expect("finalize wav");

            let victim_path_str = recordings.join("victim.enc").to_string_lossy().into_owned();

            // The real producers, run INSIDE the guarded window by the
            // capture thread itself (deterministic barrier points).
            struct WindowProducers {
                db: std::sync::Arc<medical_db::Database>,
                data_dir: std::path::PathBuf,
                import_src: std::path::PathBuf,
                victim_path_str: String,
                plain_id: uuid::Uuid,
                plain_file: std::path::PathBuf,
                plain_gen: String,
                imported_dest: std::sync::Mutex<Option<std::path::PathBuf>>,
                first_copy: std::sync::atomic::AtomicBool,
            }
            impl CaptureObserver for WindowProducers {
                fn membership_frozen(&self, recording_count: u64) {
                    // Frozen membership predates every producer below.
                    assert_eq!(
                        recording_count, 3,
                        "membership frozen at 3 rows (finalized+victim+pending)"
                    );
                    // (a) REAL publication: import commits row + binding;
                    // its in-place encryption defers on the busy guard.
                    let id = crate::commands::recordings::import_audio_file_inner(
                        &self.db,
                        &self.data_dir,
                        self.import_src.to_str().unwrap(),
                    )
                    .expect("import publishes its row");
                    let short = &id[..8];
                    let dest = self
                        .data_dir
                        .join("recordings")
                        .join(format!("g3-import_{short}.wav"));
                    assert!(dest.is_file(), "imported audio landed: {}", dest.display());
                    assert!(
                        !is_encrypted(&dest),
                        "guard busy ⇒ in-place encryption deferred (plaintext kept)"
                    );
                    *self.imported_dest.lock().unwrap() = Some(dest);
                    let conn = self.db.conn().unwrap();
                    let pending: i64 = conn
                        .query_row(
                            "SELECT encryption_pending FROM recordings WHERE id = ?1",
                            [&id],
                            |r| r.get(0),
                        )
                        .expect("imported flag");
                    assert_eq!(pending, 1, "encryption_pending kept for the boot sweep");

                    // (b) REAL immediate cleanup (Purge Now): the purge
                    // commits, its unlink defers on the busy guard.
                    let (snapshot, _) =
                        RecordingsRepo::list_soft_deleted_snapshot(&conn).expect("trash list");
                    assert_eq!(snapshot.len(), 1, "fixture: victim trashed");
                    let outcome =
                        crate::sweeps::purge_trash_snapshot(&self.db, &self.data_dir, &snapshot)
                            .expect("manual purge commits");
                    assert_eq!(outcome.purged.len(), 1);
                    assert!(
                        outcome.cleanup_pending,
                        "guard busy ⇒ immediate cleanup deferred"
                    );
                    assert!(
                        std::path::Path::new(&self.victim_path_str).is_file(),
                        "victim retained through the copy window"
                    );
                    let queue = ContentSyncRepo::get_pending_file_removals(&conn)
                        .expect("queue read")
                        .clone();
                    assert!(
                        queue.iter().any(|i| i.path == self.victim_path_str),
                        "durable deletion intent queued, not lost"
                    );
                }
                fn file_copied(&self, _recording_uuid: &str) {
                    if self
                        .first_copy
                        .swap(true, std::sync::atomic::Ordering::SeqCst)
                    {
                        return; // barriers proved on the first captured copy
                    }
                    // (c) REAL replacement: stop-path in-place encryption
                    // defers — bytes byte-identical after the attempt.
                    let before = std::fs::read(&self.plain_file).expect("read plain");
                    crate::commands::audio::encrypt_stopped_recording(
                        &self.db,
                        self.plain_id,
                        &self.plain_file,
                        &self.plain_gen,
                        &self.data_dir,
                    );
                    let after = std::fs::read(&self.plain_file).expect("re-read plain");
                    assert_eq!(
                        before, after,
                        "guard busy ⇒ replacement deferred, bytes untouched"
                    );
                    let conn = self.db.conn().unwrap();
                    let pending: i64 = conn
                        .query_row(
                            "SELECT encryption_pending FROM recordings WHERE id = ?1",
                            [&self.plain_id.to_string()],
                            |r| r.get(0),
                        )
                        .expect("plain flag");
                    assert_eq!(pending, 1, "pending flag kept for retry");

                    // (d) REAL retry cleanup: the drain also defers.
                    let conn = self.db.conn().unwrap();
                    crate::sweeps::pending_file_removals_sweep(&conn, &self.data_dir);
                    assert!(
                        std::path::Path::new(&self.victim_path_str).is_file(),
                        "guard busy ⇒ retry sweep deferred too"
                    );
                }
                fn staging_complete(&self) {
                    // Guard still held here; nothing to mutate — the
                    // barrier point itself is the coverage.
                }
            }

            let observer = std::sync::Arc::new(WindowProducers {
                db: db.clone(),
                data_dir: data_dir.clone(),
                import_src,
                victim_path_str: victim_path_str.clone(),
                plain_id,
                plain_file: plain_file.clone(),
                plain_gen: plain_gen.clone(),
                imported_dest: std::sync::Mutex::new(None),
                first_copy: std::sync::atomic::AtomicBool::new(false),
            });

            let dest = tempfile::tempdir().expect("dest");
            std::fs::create_dir_all(dest.path()).expect("dest dir");
            let lease =
                medical_db::ownership::try_acquire_shared(&data_dir).expect("source proof lease");
            let receipt = build_snapshot(
                &BuildOptions {
                    db_path: db_path.clone(),
                    recordings_dir: recordings.clone(),
                    keystore_path: None,
                    dest_dir: dest.path().to_path_buf(),
                    db_key,
                    wrapping_key,
                    staging: StagingMode::PrivateCopy,
                    scope: BackupScope::Device,
                    staging_root: None,
                    capacity_probe: None,
                    capture_observer: Some(observer.clone()),
                },
                &lease,
            )
            .expect("capture completes coherently despite contention");

            // ── Coherent captured bytes ──────────────────────────────
            let summary = receipt.coverage_summary.as_ref().expect("v4 summary");
            assert_eq!(summary.captured, 2, "finalized + trashed victim");
            assert_eq!(summary.pending, 1, "pending plain row excluded");
            assert_eq!(summary.unknown, 0);
            assert_eq!(summary.missing_required, 0);
            assert_eq!(
                summary.recording_count, 3,
                "frozen membership, import excluded"
            );
            assert_eq!(summary.required, 3);
            assert!(summary.device_qualifies(), "DEVICE qualifies");
            let snap_dir = dest.path().join(&receipt.snapshot_id);
            verify_snapshot(&snap_dir, &wrapping_key).expect("snapshot verifies end-to-end");
            let drill = run_drill(&snap_dir, &wrapping_key);
            assert!(drill.passed, "drill failures: {:?}", drill.failures);
            assert_eq!(drill.counts.audio_authenticated, 2);
            assert_eq!(drill.counts.audio_expected, 2);
            assert_eq!(drill.counts.scope_excluded_rows, 1);

            // ── Release ⇒ SAME-process next valid actions ────────────
            // Retry 1: the deferred deletion completes.
            {
                let conn = db.conn().unwrap();
                crate::sweeps::pending_file_removals_sweep(&conn, &data_dir);
                assert!(
                    !std::path::Path::new(&victim_path_str).exists(),
                    "retry sweep unlinks the victim after release"
                );
                let queue = ContentSyncRepo::get_pending_file_removals(&conn).expect("queue");
                assert!(
                    !queue.iter().any(|i| i.path == victim_path_str),
                    "intent discharged"
                );
            }
            // Retry 2: the deferred replacement completes.
            crate::commands::audio::encrypt_stopped_recording(
                &db,
                plain_id,
                &plain_file,
                &plain_gen,
                &data_dir,
            );
            assert!(is_encrypted(&plain_file), "retry encrypts the plaintext");
            // Retry 3: the import's deferred encryption completes.
            let imported_dest = observer
                .imported_dest
                .lock()
                .unwrap()
                .clone()
                .expect("import landed during the window");
            {
                let conn = db.conn().unwrap();
                let state = AudioArtifactsRepo::state(&conn, &plain_id)
                    .expect("state")
                    .expect("state row");
                assert_eq!(
                    state.lifecycle,
                    medical_db::audio_artifacts::AudioLifecycle::Finalized,
                    "retry verified+finalized the plain row"
                );
            }
            let imported_id: uuid::Uuid = {
                let conn = db.conn().unwrap();
                let id_str: String = conn
                    .query_row(
                        "SELECT id FROM recordings WHERE audio_path = ?1",
                        [&imported_dest.to_string_lossy().into_owned()],
                        |r| r.get(0),
                    )
                    .expect("imported row");
                uuid::Uuid::parse_str(&id_str).expect("imported id is a uuid")
            };
            {
                let conn = db.conn().unwrap();
                let state = AudioArtifactsRepo::state(&conn, &imported_id)
                    .expect("state")
                    .expect("imported state row");
                crate::commands::audio::encrypt_stopped_recording(
                    &db,
                    imported_id,
                    &imported_dest,
                    &state.generation,
                    &data_dir,
                );
            }
            assert!(is_encrypted(&imported_dest), "import journey completes");
            // Retry 4: a second capture — the next valid action for the
            // capture path itself after release.
            let receipt2 = build_snapshot(
                &BuildOptions {
                    db_path: db_path.clone(),
                    recordings_dir: recordings.clone(),
                    keystore_path: None,
                    dest_dir: dest.path().to_path_buf(),
                    db_key,
                    wrapping_key,
                    staging: StagingMode::PrivateCopy,
                    scope: BackupScope::Device,
                    staging_root: None,
                    capacity_probe: None,
                    capture_observer: None,
                },
                &lease,
            )
            .expect("second capture after release");
            let s2 = receipt2.coverage_summary.as_ref().expect("summary 2");
            assert_eq!(s2.captured, 3, "post-journey rows all captured");
            assert!(s2.device_qualifies());
        }
    }

    #[tokio::test]
    async fn backup_configure_folder_validates_persists_clears_agent_and_stamps_onboarding() {
        use medical_core::types::settings::{BackupSourceQualification, SecretString};

        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        {
            let conn = db.conn().unwrap();
            let mut initial = AppConfig::default();
            initial.onboarding_completed = false;
            initial.backup_target_url = Some("https://old-agent.local:8443".into());
            initial.backup_append_token = Some(SecretString("old-token".into()));
            initial.backup_source_qualification = Some(BackupSourceQualification {
                version: 1,
                target_url: "https://old-agent.local:8443".into(),
                target_id: "t1".into(),
                recovery_domain: "b".repeat(64),
                key_epoch: 1,
                verifier_epoch: 1,
                scope: "DEVICE".into(),
                trust_root_pem: None,
            });
            SettingsRepo::save_config(&conn, &initial).unwrap();
        }

        // Blank, relative, system, and missing paths are all rejected.
        assert!(backup_configure_folder_inner(&db, "   ").await.is_err());
        assert!(
            backup_configure_folder_inner(&db, "relative/dir")
                .await
                .is_err()
        );
        assert!(backup_configure_folder_inner(&db, "/etc").await.is_err());

        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();

        let missing = base.path().join("missing-folder");
        assert!(
            backup_configure_folder_inner(&db, &missing.to_string_lossy())
                .await
                .is_err()
        );

        let folder = base.path().join("clinic-backups");
        std::fs::create_dir_all(&folder).unwrap();
        let committed = backup_configure_folder_inner(&db, &folder.to_string_lossy())
            .await
            .expect("valid writable folder must succeed on all platforms");

        let expected = folder
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            committed.backup_dest_path.as_deref(),
            Some(expected.as_str())
        );
        assert!(committed.backup_target_url.is_none());
        assert!(committed.backup_append_token.is_none());
        assert!(committed.backup_source_qualification.is_none());

        // Verify persisted in SQLite AND onboarding_started stamped.
        let conn = db.conn().unwrap();
        let persisted = SettingsRepo::load_config(&conn).unwrap();
        assert_eq!(
            persisted.backup_dest_path.as_deref(),
            Some(expected.as_str())
        );
        assert!(persisted.backup_target_url.is_none());
        assert!(persisted.backup_append_token.is_none());
        assert!(persisted.backup_source_qualification.is_none());
        assert_eq!(
            SettingsRepo::get(&conn, "onboarding_started")
                .unwrap()
                .as_deref(),
            Some("1")
        );
    }
}

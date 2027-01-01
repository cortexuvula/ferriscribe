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
    /// "awaitingVerification", "current", "superseded" or "unqualified".
    pub remote_candidate_state: Option<String>,
    /// Stage07 B2b2: imported source expectations present for the
    /// saved agent target (Wizard affordance, nonsecret).
    pub source_qualification_configured: bool,
    /// Whether a non-empty backup append token is stored in the encrypted DB.
    /// The secret itself is scrubbed from `get_settings` and never sent to the
    /// webview JS heap.
    pub has_append_token: bool,
    /// Configured folder destination path (non-secret display metadata).
    pub dest_path: Option<String>,
    /// Short display label for the configured folder/volume (e.g. "ClinicUSB").
    pub dest_display_name: Option<String>,
    /// Configured backup server URL scrubbed of any userinfo/query/fragment.
    pub target_url: Option<String>,
    /// Installed macOS schedule hour (0..=23), parsed from the launchd plist.
    pub schedule_hour: Option<u32>,
    /// Installed macOS schedule minute (0..=59), parsed from the launchd plist.
    pub schedule_minute: Option<u32>,
    /// Structured machine failure code for plain-English UI remediation
    /// ("destination_missing", "already_running", "disk_full",
    /// "permission_denied", "auth_failed", "server_unreachable",
    /// "qualification_mismatch", "key_missing", "io_error", "unknown").
    pub failure_code: Option<String>,
    /// Opaque keyed recovery-domain ID derived from the EXISTING wrapping key
    /// via `medical_backup::retention::recovery_domain` (never mints a key;
    /// never exposes key bytes).
    pub recovery_domain: Option<String>,
}

/// Scrub a configured target URL for non-secret UI display (strip any
/// embedded userinfo, query string, or fragment).
pub(crate) fn scrub_url_for_display(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return Some(parsed.as_str().trim_end_matches('/').to_string());
    }
    // Fallback for malformed URLs: drop any userinfo and query/fragment.
    let without_qf = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if let Some((scheme, rest)) = without_qf.split_once("://") {
        let host_part = rest.rsplit_once('@').map_or(rest, |(_, after)| after);
        return Some(format!("{scheme}://{host_part}"));
    }
    None
}

/// Derive a short human display name for a backup folder path (leaf directory
/// or volume name, falling back to the raw path only if leaf is absent).
fn folder_display_name(path: &str) -> Option<String> {
    let p = std::path::Path::new(path.trim());
    p.file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Classify a backup failure string into a bounded machine code so the UI
/// renders calm, static plain-English templates with 1-click actions.
pub(crate) fn classify_failure_code(
    raw: Option<&str>,
    destination_missing: bool,
) -> Option<String> {
    if destination_missing {
        return Some("destination_missing".into());
    }
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let code = if lower.contains("destination not available")
        || lower.contains("destination missing")
        || lower.contains("no such file or directory")
        || lower.contains("folder not found")
        || lower.contains("volume") && lower.contains("not found")
    {
        "destination_missing"
    } else if lower.contains("concurrent run")
        || lower.contains("already running")
        || lower.contains("skipped:")
    {
        "already_running"
    } else if lower.contains("no space left")
        || lower.contains("disk full")
        || lower.contains("not enough space")
        || lower.contains("enospc")
    {
        "disk_full"
    } else if lower.contains("permission denied")
        || lower.contains("read-only file system")
        || lower.contains("access is denied")
        || lower.contains("eacces")
        || lower.contains("eperm")
    {
        "permission_denied"
    } else if lower.contains("401")
        || lower.contains("403")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("invalid token")
        || lower.contains("append token")
    {
        "auth_failed"
    } else if lower.contains("qualification")
        || lower.contains("trust export")
        || lower.contains("recovery domain")
        || lower.contains("recovery_domain")
        || lower.contains("target_id")
    {
        "qualification_mismatch"
    } else if lower.contains("connection refused")
        || lower.contains("timed out")
        || lower.contains("dns")
        || lower.contains("unreachable")
        || lower.contains("certificate")
        || lower.contains("tls")
        || lower.contains("reqwest")
        || lower.contains("failed to connect")
        || lower.contains("network")
    {
        "server_unreachable"
    } else if lower.contains("no backup recovery key")
        || lower.contains("missing key")
        || lower.contains("no database key")
        || lower.contains("keychain")
    {
        "key_missing"
    } else if lower.contains("i/o") || lower.contains("input/output") {
        "io_error"
    } else {
        "unknown"
    };
    Some(code.into())
}

fn is_allowlisted_slash_word(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '/');
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "i/o" | "and/or" | "read/write"
    )
}

fn looks_like_url_token(token: &str) -> bool {
    let stripped =
        token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '.'));
    let lower = stripped.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower.starts_with("smb://")
        || lower.starts_with("afp://")
}

fn looks_like_path_start(token: &str) -> bool {
    let stripped = token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';'));
    if stripped.is_empty() || is_allowlisted_slash_word(stripped) {
        return false;
    }
    let bytes = stripped.as_bytes();
    let is_win_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    stripped.starts_with('/')
        || stripped.starts_with("~/")
        || stripped == "~"
        || stripped.starts_with("./")
        || stripped.starts_with("../")
        || stripped.starts_with("\\\\")
        || stripped.starts_with('…')
        || is_win_drive
}

fn looks_like_path_token(token: &str) -> bool {
    if is_allowlisted_slash_word(token) {
        return false;
    }
    looks_like_path_start(token) || token.contains('/') || token.contains('\\')
}

/// Redact quoted path/credential spans (`"..."` / `'...'`) BEFORE whitespace
/// tokenization so paths containing spaces (e.g. `"/Users/Dr Jane Doe/Patients"`)
/// never leak middle words.
fn redact_quoted_spans(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            let quote = c;
            let mut inner = String::new();
            let mut closed = false;
            for next in chars.by_ref() {
                if next == quote {
                    closed = true;
                    break;
                }
                inner.push(next);
            }
            if !closed {
                // Unclosed quote: inspect remainder conservatively.
                if inner.contains('/')
                    || inner.contains('\\')
                    || inner.contains("://")
                    || inner.starts_with('~')
                {
                    out.push_str("[path]");
                } else {
                    out.push(quote);
                    out.push_str(&inner);
                }
                continue;
            }
            let lower = inner.to_ascii_lowercase();
            let has_url = lower.contains("http://")
                || lower.contains("https://")
                || lower.contains("file://")
                || lower.contains("smb://")
                || lower.contains("afp://");
            let has_path = inner.contains('/')
                || inner.contains('\\')
                || inner.starts_with('~')
                || (inner.len() >= 3
                    && inner.as_bytes()[0].is_ascii_alphabetic()
                    && inner.as_bytes()[1] == b':');
            if has_url {
                out.push_str("[url]");
            } else if has_path && !is_allowlisted_slash_word(&inner) {
                out.push_str("[path]");
            } else {
                out.push(quote);
                out.push_str(&inner);
                out.push(quote);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn ends_path_clause(token: &str) -> bool {
    token.ends_with([':', ';', ',', ')', ']', '}'])
        || (token.ends_with('.') && !token.ends_with(".."))
}

fn is_clause_separator(token: &str) -> bool {
    token.starts_with(['(', '[', '{'])
        || matches!(token, "-" | "--" | "—" | "–" | "|" | "->" | "=>" | ":")
        || looks_like_url_token(token)
}

/// Bounded, PHI/path-free rendering of an attempt failure for the UI:
/// redacts quoted path/URL spans (including paths containing spaces),
/// unquoted URLs with credentials, and filesystem paths (including terminal
/// space-separated directory/volume names) while preserving benign slash words
/// (`I/O`, `and/or`, `read/write`), then truncates cleanly on a Unicode char
/// boundary.
pub(crate) fn sanitize_failure(raw: &str) -> String {
    let pre = redact_quoted_spans(raw);
    let tokens: Vec<&str> = pre.split_whitespace().collect();
    let mut out = String::with_capacity(pre.len().min(256));
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i];
        let replacement: std::borrow::Cow<'_, str> = if looks_like_url_token(token) {
            std::borrow::Cow::Borrowed("[url]")
        } else if looks_like_path_token(token) {
            // If this token starts an unquoted path span and hasn't already
            // reached a clause boundary, absorb all trailing space-separated
            // components up to a structural delimiter so terminal multi-word
            // folder/volume/patient names (e.g. `/Volumes/John Q Patient`)
            // never leak.
            let mut end = i;
            if looks_like_path_start(token) && !ends_path_clause(token) {
                for (j, next) in tokens.iter().enumerate().skip(i + 1) {
                    if is_clause_separator(next) {
                        break;
                    }
                    end = j;
                    if ends_path_clause(next) {
                        break;
                    }
                }
            }
            let open_delim = token
                .chars()
                .next()
                .filter(|c| matches!(c, '(' | '[' | '{'));
            let last_tok = tokens[end];
            let close_delim = last_tok
                .chars()
                .last()
                .filter(|c| matches!(c, ')' | ']' | '}'));
            let trailing_punct = last_tok
                .chars()
                .last()
                .filter(|c| matches!(c, ':' | ';' | ','));
            i = end;
            match (open_delim, close_delim, trailing_punct) {
                (Some(open), Some(close), _) => {
                    std::borrow::Cow::Owned(format!("{open}[path]{close}"))
                }
                (_, _, Some(punct)) => std::borrow::Cow::Owned(format!("[path]{punct}")),
                _ => std::borrow::Cow::Borrowed("[path]"),
            }
        } else {
            std::borrow::Cow::Borrowed(token)
        };
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&replacement);
        i += 1;
    }

    const MAX_CHARS: usize = 220;
    if out.chars().count() > MAX_CHARS {
        let mut truncated: String = out.chars().take(MAX_CHARS).collect();
        truncated.push('…');
        truncated
    } else {
        out
    }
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
    let has_append_token = config
        .backup_append_token
        .as_ref()
        .is_some_and(|t| !t.0.trim().is_empty());
    let has_agent = config
        .backup_target_url
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty())
        && has_append_token;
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
    let dest_path_for_dto = dest_path.clone();
    let dest_display_name = dest_path.as_deref().and_then(folder_display_name);
    let target_url_for_dto = config
        .backup_target_url
        .as_deref()
        .and_then(scrub_url_for_display);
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
        schedule_time,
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
            let plist_path = if cfg!(target_os = "macos") {
                schedule::plist_path().ok().filter(|p| p.exists())
            } else {
                None
            };
            let schedule_installed = plist_path.is_some();
            let schedule_time = plist_path
                .as_deref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|xml| parse_plist_schedule_time(&xml));
            // Tool-copy freshness: aligned with `schedule::copy_binary_if_changed`
            // (executable bit + byte length + SHA-256 content hash, independent
            // of mtime so identical-content copies never stay stuck outdated).
            let stable = data_dir.join("bin").join("ferriscribe-backup");
            let tool_copy_ok = match schedule::bundled_binary_path() {
                Some(bundled) => schedule::binary_copy_matches(&bundled, &stable),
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
                schedule_time,
                tool_copy_ok,
                destination_present,
                retention,
            )
        }
    })
    .await
    .map_err(|e| AppError::Config(format!("status task: {e}")))?;

    // Opaque keyed recovery-domain ID from the EXISTING wrapping key only
    // (reuses `medical_backup::retention::recovery_domain`, never mints a key,
    // never exposes key bytes).
    let recovery_domain = wrapping
        .as_ref()
        .map(medical_backup::retention::recovery_domain);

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
                retention_reason = Some(
                    "remote target not fully configured (expectations, credential or recovery key missing)"
                        .into(),
                );
            }
        }
    }
    let destination_missing = run.as_ref().is_some_and(|r| r.destination_missing);
    let failure_code = classify_failure_code(
        run.as_ref().and_then(|r| r.failure.as_deref()),
        destination_missing,
    );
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
        destination_missing,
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
        has_append_token,
        dest_path: dest_path_for_dto,
        dest_display_name,
        target_url: target_url_for_dto,
        schedule_hour: schedule_time.map(|(h, _)| h),
        schedule_minute: schedule_time.map(|(_, m)| m),
        failure_code,
        recovery_domain,
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EscrowArtifacts {
    pub sheet_path: String,
    pub usb_path: String,
    /// Opaque keyed recovery-domain ID (`medical_backup::retention::recovery_domain`)
    /// so Clinic IT setup can generate a matching trust export right away.
    pub recovery_domain: String,
}

/// Maximum size of a recovery escrow artifact (sheet or USB file) accepted by
/// `backup_escrow_verify`. A USB artifact is 76 bytes and a printable recovery
/// sheet is ~1.5 KiB, so 64 KiB leaves generous headroom while blocking huge
/// files or special devices from OOMing the process.
const MAX_ESCROW_ARTIFACT_BYTES: u64 = 64 * 1024;

/// Generate (first run) or re-emit the escrow artifacts into `out_dir`.
/// The frontend MUST tell the user to print the sheet and copy the USB
/// file — a key in the keychain without escrow copies is NOT off-machine.
#[tauri::command]
pub async fn backup_escrow_init(out_dir: String) -> AppResult<EscrowArtifacts> {
    // Expand a leading `~` (the UI placeholder suggests ~/Desktop), validate
    // BEFORE writing key material, and keep keychain + sync_all FS I/O off the
    // Tokio async worker.
    tokio::task::spawn_blocking(move || -> AppResult<EscrowArtifacts> {
        let expanded = expand_tilde(&out_dir);
        let out = crate::commands::validate_user_path(&expanded.to_string_lossy())?;
        if !out.is_dir() {
            return Err(AppError::InvalidInput(format!(
                "not a directory: {}",
                out.display()
            )));
        }
        let sheet = out.join(escrow::SHEET_FILENAME);
        let usb = out.join(escrow::USB_FILENAME);
        let wrapping =
            keys::init_or_load_escrowed_wrapping_key(&sheet, &usb).map_err(backup_err)?;
        Ok(EscrowArtifacts {
            sheet_path: sheet.to_string_lossy().into_owned(),
            usb_path: usb.to_string_lossy().into_owned(),
            recovery_domain: medical_backup::retention::recovery_domain(&wrapping),
        })
    })
    .await
    .map_err(|e| AppError::Config(format!("escrow task: {e}")))?
}

/// Validate an IPC-supplied escrow artifact path (`expand_tilde` ->
/// `validate_user_path` -> regular file -> bounded read `<= MAX_ESCROW_ARTIFACT_BYTES`)
/// so FIFOs, special devices, relative/system paths, and oversized files are
/// rejected before unbounded memory allocation.
pub(crate) fn read_validated_escrow_artifact_bytes(
    file: &str,
) -> AppResult<zeroize::Zeroizing<Vec<u8>>> {
    use std::io::Read;
    let trimmed = file.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidInput(
            "escrow file path cannot be blank".into(),
        ));
    }
    let expanded = expand_tilde(trimmed);
    let path = crate::commands::validate_user_path(&expanded.to_string_lossy())?;
    let meta = std::fs::metadata(&path)
        .map_err(|e| AppError::InvalidInput(format!("escrow file not readable: {e}")))?;
    if !meta.is_file() {
        return Err(AppError::InvalidInput(
            "escrow artifact path must be a regular file".into(),
        ));
    }
    if meta.len() > MAX_ESCROW_ARTIFACT_BYTES {
        return Err(AppError::InvalidInput(format!(
            "escrow artifact exceeds the {} KiB size limit",
            MAX_ESCROW_ARTIFACT_BYTES / 1024
        )));
    }
    let file_handle = std::fs::File::open(&path)
        .map_err(|e| AppError::InvalidInput(format!("escrow file not readable: {e}")))?;
    let open_meta = file_handle
        .metadata()
        .map_err(|e| AppError::InvalidInput(format!("escrow file not readable: {e}")))?;
    if !open_meta.is_file() {
        return Err(AppError::InvalidInput(
            "escrow artifact path must be a regular file".into(),
        ));
    }
    let mut buf = zeroize::Zeroizing::new(Vec::new());
    file_handle
        .take(MAX_ESCROW_ARTIFACT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| AppError::InvalidInput(format!("escrow file not readable: {e}")))?;
    if buf.len() as u64 > MAX_ESCROW_ARTIFACT_BYTES {
        return Err(AppError::InvalidInput(format!(
            "escrow artifact exceeds the {} KiB size limit",
            MAX_ESCROW_ARTIFACT_BYTES / 1024
        )));
    }
    Ok(buf)
}

/// Testable synchronous core of [`backup_escrow_verify`]. Validates the path
/// (absolute, canonical, non-system, regular file within size cap) and
/// propagates non-`MissingKey` keychain errors instead of silently skipping
/// the local key match.
pub(crate) fn verify_escrow_file_inner(file: &str) -> AppResult<String> {
    let bytes = read_validated_escrow_artifact_bytes(file)?;
    let expected = match keys::load_wrapping_key() {
        Ok(key) => Some(key),
        Err(medical_backup::BackupError::MissingKey(_)) => None,
        Err(e) => return Err(backup_err(e)),
    };
    escrow::verify_artifact_bytes(&bytes, expected.as_ref()).map_err(backup_err)
}

/// Verify an escrow artifact (sheet or USB). Returns a status message.
#[tauri::command]
pub async fn backup_escrow_verify(file: String) -> AppResult<String> {
    tokio::task::spawn_blocking(move || verify_escrow_file_inner(&file))
        .await
        .map_err(|e| AppError::Config(format!("escrow task: {e}")))?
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

/// The persisted, effective backup destination.
#[derive(Debug, Clone, PartialEq)]
enum EffectiveDestination {
    LocalOnly,
    Agent { url: String, token: String },
    Folder { path: String },
}

/// Enforce that a backup agent target URL is a bare HTTPS origin (no plaintext
/// `http://`, no userinfo, no query/fragment, path empty or `/`). Matches
/// `BackupSourceQualification::validate`.
fn validate_https_origin(raw: &str) -> AppResult<()> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|e| AppError::InvalidInput(format!("invalid backup target URL: {e}")))?;
    if parsed.scheme() != "https" {
        return Err(AppError::InvalidInput(
            "backup target URL must be an HTTPS origin (https://…)".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::InvalidInput(
            "backup target URL must not include userinfo".into(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(AppError::InvalidInput(
            "backup target URL must not include a query or fragment".into(),
        ));
    }
    match parsed.path() {
        "" | "/" => {}
        other => {
            return Err(AppError::InvalidInput(format!(
                "backup target URL path must be empty or / (got {other:?})"
            )));
        }
    }
    if parsed.host_str().is_none() {
        return Err(AppError::InvalidInput(
            "backup target URL must include a host".into(),
        ));
    }
    Ok(())
}

/// Merge install-time destination args into the persisted config and
/// validate. `None` KEEPS the stored value (the UI never re-populates
/// the token field, so a time-only reinstall must not erase the
/// credential); a URL without any token (passed or stored) is rejected —
/// the scheduled job would otherwise push with an empty credential,
/// failing unattended. Switching to a DIFFERENT target URL clears BOTH
/// `backup_source_qualification` and `backup_append_token` so the old
/// server's credential can never leak onto the new server. Exactly one
/// destination shape may be configured; choosing the other side clears
/// the stale one (last choice wins). Rejected calls leave `config`
/// untouched.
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
    // Mutate a staging clone so validation failures never leave `config`
    // partially overwritten.
    let mut next = config.clone();
    // An actively-passed choice wins over a stale stored one of the other
    // kind (last choice wins); the loser's fields are cleared so the
    // persisted config can never hold both.
    if let Some(new_url) = url {
        validate_https_origin(&new_url)?;
        next.backup_dest_path = None;
        // Stage07 B2b2 + P1 #17: expectations AND credentials bind ONE
        // target URL — a URL change invalidates BOTH so the old server's
        // append token can never be leaked onto a different target. Both
        // sides are normalized the SAME way (case-insensitive, trailing
        // '/' ignored) so a same-target reinstall never counts as a switch.
        if next.backup_target_url.as_deref().is_some_and(|old| {
            let a = old.trim().trim_end_matches('/');
            let b = new_url.trim().trim_end_matches('/');
            !a.eq_ignore_ascii_case(b)
        }) {
            next.backup_source_qualification = None;
            next.backup_append_token = None;
        }
        next.backup_target_url = Some(new_url);
    }
    if let Some(tok) = token {
        next.backup_append_token = Some(SecretString(tok));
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
        next.backup_target_url = None;
        next.backup_append_token = None;
        next.backup_source_qualification = None;
        next.backup_dest_path = Some(trimmed.to_string());
    }
    let eff_url = next
        .backup_target_url
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    let eff_token = next
        .backup_append_token
        .as_ref()
        .map(|t| t.0.trim().to_string())
        .unwrap_or_default();
    let eff_dest = next
        .backup_dest_path
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if !eff_url.is_empty() && !eff_token.is_empty() && !eff_dest.is_empty() {
        // Only reachable when BOTH kinds linger in stored config and the
        // call passed neither — an ambiguous state no UI flow creates.
        return Err(AppError::InvalidInput(
            "choose one destination: the backup server (URL + token) or a folder — not both".into(),
        ));
    }
    if !eff_url.is_empty() {
        validate_https_origin(&eff_url)?;
        if eff_token.is_empty() {
            return Err(AppError::InvalidInput(
                "a target URL needs an append token — paste the target's \
                 FERRISCRIBE_BACKUP_APPEND_TOKEN"
                    .into(),
            ));
        }
        // Switching to the agent clears a stale folder destination.
        next.backup_dest_path = None;
        *config = next;
        Ok(EffectiveDestination::Agent {
            url: eff_url,
            token: eff_token,
        })
    } else if !eff_dest.is_empty() {
        // Switching to a folder clears stale agent credentials and expectations.
        next.backup_target_url = None;
        next.backup_append_token = None;
        next.backup_source_qualification = None;
        *config = next;
        Ok(EffectiveDestination::Folder { path: eff_dest })
    } else {
        *config = next;
        Ok(EffectiveDestination::LocalOnly)
    }
}

/// Extract an integer value immediately following `<key>{key}</key>` in a
/// launchd plist rendered by `schedule::render_plist`.
fn parse_plist_integer(xml: &str, key: &str) -> Option<u32> {
    let needle = format!("<key>{key}</key>");
    let after_key = xml.split_once(&needle)?.1;
    let after_open = after_key.split_once("<integer>")?.1;
    let digits = after_open.split_once("</integer>")?.0.trim();
    digits.parse::<u32>().ok()
}

/// Extract `(hour, minute)` from an installed FerriScribe launchd plist so
/// destination/credential updates preserve the clinician's chosen schedule time.
pub(crate) fn parse_plist_schedule_time(xml: &str) -> Option<(u32, u32)> {
    let section = xml.split_once("<key>StartCalendarInterval</key>")?.1;
    let hour = parse_plist_integer(section, "Hour")?;
    let minute = parse_plist_integer(section, "Minute")?;
    (hour <= 23 && minute <= 59).then_some((hour, minute))
}

fn xml_unescape(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Extract all `<string>` entries from `<key>ProgramArguments</key><array>…</array>`
/// in a launchd plist rendered by `schedule::render_plist`.
fn parse_plist_program_args(xml: &str) -> Option<Vec<String>> {
    let section = xml.split_once("<key>ProgramArguments</key>")?.1;
    let after_open = section.split_once("<array>")?.1;
    let array_body = after_open.split_once("</array>")?.0;
    let mut args = Vec::new();
    let mut rest = array_body;
    while let Some((_, after_tag)) = rest.split_once("<string>") {
        let (raw, tail) = after_tag.split_once("</string>")?;
        args.push(xml_unescape(raw));
        rest = tail;
    }
    Some(args)
}

fn plist_flag_value(args: &[String], flag: &str) -> Option<String> {
    let prefix = format!("{flag}=");
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            return args.get(i + 1).cloned();
        }
        if let Some(val) = args[i].strip_prefix(&prefix) {
            return Some(val.to_string());
        }
        i += 1;
    }
    None
}

fn plist_has_flag(args: &[String], flag: &str) -> bool {
    let prefix = format!("{flag}=");
    args.iter().any(|a| a == flag || a.starts_with(&prefix))
}

/// Extract an environment variable string value from `<key>EnvironmentVariables</key>`
/// in a launchd plist.
fn parse_plist_env_var(xml: &str, key: &str) -> Option<String> {
    let section = xml.split_once("<key>EnvironmentVariables</key>")?.1;
    let after_dict = section.split_once("<dict>")?.1;
    let dict_body = after_dict.split_once("</dict>")?.0;
    let key_tag = format!("<key>{key}</key>");
    let after_key = dict_body.split_once(&key_tag)?.1;
    let trimmed = after_key.trim_start();
    let after_open = trimmed.strip_prefix("<string>")?;
    let raw = after_open.split_once("</string>")?.0;
    Some(xml_unescape(raw))
}

/// Parse the existing off-machine (or local-only) destination from a launchd
/// plist so a `storage_path`-only refresh can preserve CLI-installed `--dest`
/// or `--url` + `FERRISCRIBE_BACKUP_APPEND_TOKEN` destinations when SQLite
/// `app_config` has no backup destination configured.
fn parse_plist_destination(xml: &str) -> Option<EffectiveDestination> {
    let args = parse_plist_program_args(xml)?;
    if let Some(dest) = plist_flag_value(&args, "--dest").filter(|s| !s.trim().is_empty()) {
        return Some(EffectiveDestination::Folder { path: dest });
    }
    if let Some(url) = plist_flag_value(&args, "--url").filter(|s| !s.trim().is_empty()) {
        let token = parse_plist_env_var(xml, "FERRISCRIBE_BACKUP_APPEND_TOKEN")
            .or_else(|| plist_flag_value(&args, "--token"))
            .unwrap_or_default();
        return Some(EffectiveDestination::Agent { url, token });
    }
    Some(EffectiveDestination::LocalOnly)
}

fn paths_match(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Extract the first `ProgramArguments` string (the staged sidecar path) from
/// an installed FerriScribe launchd plist.
fn parse_plist_binary_path(xml: &str) -> Option<PathBuf> {
    let first = parse_plist_program_args(xml)?.into_iter().next()?;
    (!first.trim().is_empty()).then(|| PathBuf::from(first))
}

/// Atomically write raw plist bytes with owner-only (0600) permissions on Unix,
/// refusing pre-planted symlink destinations and syncing the parent directory
/// after rename (matching `crates/backup/src/schedule.rs::write_plist_atomically`).
fn write_plist_bytes_private(path: &std::path::Path, bytes: &[u8]) -> AppResult<()> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::Config("plist path has no parent directory".into()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| AppError::Config(format!("plist parent dir: {e}")))?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(AppError::Config(
                "refusing to write launchd plist through a symlink".into(),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(AppError::Config(format!(
                "plist metadata check failed: {e}"
            )));
        }
    }
    let tmp = parent.join(format!(
        ".ferriscribe-plist-{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let write_res: std::io::Result<()> = (|| {
        use std::io::Write;
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)?;
            // Enforce exact 0600 on the open descriptor regardless of umask.
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file
        };
        #[cfg(not(unix))]
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(AppError::Config(format!("plist write failed: {e}")));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(AppError::Config(format!("plist rename failed: {e}")));
    }
    #[cfg(unix)]
    {
        let df = std::fs::File::open(parent)
            .map_err(|e| AppError::Config(format!("plist parent dir open failed: {e}")))?;
        df.sync_all()
            .map_err(|e| AppError::Config(format!("plist parent dir sync failed: {e}")))?;
    }
    Ok(())
}

/// Invoke `launchctl load <plist>` (program injected for unit tests) and fail
/// loudly on spawn failure or non-zero exit status, matching `schedule::install`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn run_launchctl_load(program: &str, path: &std::path::Path) -> AppResult<()> {
    let status = std::process::Command::new(program)
        .args(["load", &path.to_string_lossy()])
        .status()
        .map_err(|e| AppError::Config(format!("failed to invoke launchctl load: {e}")))?;
    if !status.success() {
        return Err(AppError::Config(format!(
            "launchctl load failed with exit status {status}"
        )));
    }
    Ok(())
}

/// Reload a launchd plist via `launchctl` (best-effort unload, strict load —
/// matching `schedule::install`).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn reload_launchd_plist(path: &std::path::Path) -> AppResult<()> {
    let p = path.to_string_lossy();
    let _ = std::process::Command::new("launchctl")
        .args(["unload", &p])
        .status();
    run_launchctl_load("launchctl", path)
}

/// Roll back a plist file after a DB commit failure: restore previous bytes if
/// a plist existed beforehand, otherwise remove the newly installed plist.
pub(crate) fn restore_plist_at_path(
    plist_path: &std::path::Path,
    prev_bytes: Option<Vec<u8>>,
    run_launchctl: bool,
) {
    match prev_bytes {
        Some(bytes) => {
            if let Err(e) = write_plist_bytes_private(plist_path, &bytes) {
                warn!(error = %e, "failed to roll back backup schedule plist");
            } else if run_launchctl && let Err(e) = reload_launchd_plist(plist_path) {
                warn!(error = %e, "failed to reload rolled-back backup schedule plist");
            }
        }
        None => {
            if run_launchctl {
                let p = plist_path.to_string_lossy();
                let _ = std::process::Command::new("launchctl")
                    .args(["unload", &p])
                    .status();
            }
            let _ = std::fs::remove_file(plist_path);
        }
    }
}

/// Build a `ScheduleConfig` from an `EffectiveDestination` and app paths.
/// Scheduled launchd plists intentionally omit `--recordings-dir` (`None`) so
/// `ferriscribe-backup backup-and-push` always resolves the live `storage_path`
/// read-only from `medical.db`.
fn build_schedule_config(
    binary_path: PathBuf,
    hour: u32,
    minute: u32,
    destination: &EffectiveDestination,
    data_dir: &std::path::Path,
) -> schedule::ScheduleConfig {
    schedule::ScheduleConfig {
        binary_path,
        hour,
        minute,
        url: match destination {
            EffectiveDestination::Agent { url, .. } => url.clone(),
            _ => String::new(),
        },
        token: match destination {
            EffectiveDestination::Agent { token, .. } => token.clone(),
            _ => String::new(),
        },
        dest_dir: match destination {
            EffectiveDestination::Folder { path } => Some(PathBuf::from(path)),
            _ => None,
        },
        snapshots_dir: data_dir.join("backups"),
        data_dir: data_dir.to_path_buf(),
        recordings_dir: None,
        log_dir: data_dir.join("logs"),
    }
}

/// If a launchd schedule plist already exists at `plist_path`, rewrite it to
/// reflect the updated destination/credentials (and strip any legacy baked
/// `--recordings-dir`) while preserving the scheduled `(hour, minute)`.
/// Returns `Ok(Some(previous_bytes))` when an existing plist was updated (so
/// the caller can roll back on DB failure), or `Ok(None)` when no plist was
/// installed (never installs a new schedule).
fn sync_plist_at_path(
    plist_path: &std::path::Path,
    data_dir: &std::path::Path,
    _config: &medical_core::types::settings::AppConfig,
    destination: &EffectiveDestination,
    run_launchctl: bool,
) -> AppResult<Option<Vec<u8>>> {
    sync_plist_at_path_with_reload(plist_path, data_dir, destination, |p| {
        if run_launchctl {
            reload_launchd_plist(p)
        } else {
            Ok(())
        }
    })
}

fn sync_plist_at_path_with_reload<R>(
    plist_path: &std::path::Path,
    data_dir: &std::path::Path,
    destination: &EffectiveDestination,
    reload_fn: R,
) -> AppResult<Option<Vec<u8>>>
where
    R: Fn(&std::path::Path) -> AppResult<()>,
{
    match std::fs::symlink_metadata(plist_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(AppError::Config(
                "refusing to sync launchd plist through a symlink".into(),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(AppError::Config(format!(
                "failed to inspect installed backup schedule: {e}"
            )));
        }
    }
    let prev_bytes = std::fs::read(plist_path)
        .map_err(|e| AppError::Config(format!("failed to read installed backup schedule: {e}")))?;
    let xml = String::from_utf8_lossy(&prev_bytes);
    let (hour, minute) = parse_plist_schedule_time(&xml).ok_or_else(|| {
        AppError::Config(
            "installed backup schedule plist could not be parsed — remove and reinstall the \
             schedule so updated destination/credentials take effect"
                .into(),
        )
    })?;
    let binary_path = schedule::ensure_binary_copy(&data_dir.join("bin"))
        .ok()
        .or_else(|| parse_plist_binary_path(&xml))
        .unwrap_or_else(|| data_dir.join("bin").join("ferriscribe-backup"));
    let cfg = build_schedule_config(binary_path, hour, minute, destination, data_dir);
    let rendered = schedule::render_plist(&cfg);
    write_plist_bytes_private(plist_path, rendered.as_bytes())?;
    if let Err(e) = reload_fn(plist_path) {
        if let Err(rb_err) = write_plist_bytes_private(plist_path, &prev_bytes) {
            warn!(
                error = %rb_err,
                "failed to roll back backup schedule plist after launchctl load failure"
            );
        } else {
            let _ = reload_fn(plist_path);
        }
        return Err(e);
    }
    Ok(Some(prev_bytes))
}

/// Reload an installed launchd plist on macOS (exposed for `commands::settings`
/// coordinated plist sync on `storage_path` change).
pub(crate) fn sync_plist_reload_for_settings(plist_path: &std::path::Path) -> AppResult<()> {
    reload_launchd_plist(plist_path)
}

/// Refresh any installed macOS launchd plist when `storage_path` changes so
/// legacy plists carrying an explicit `--recordings-dir` (or missing
/// `--data-dir`) are updated before SQLite commits the new `storage_path`.
///
/// - Checks plist existence BEFORE inspecting SQLite backup config so legacy or
///   incomplete backup config never blocks `storage_path` saves when no plist
///   is installed.
/// - Skips rewriting (`Ok(None)`) when an existing plist already omits
///   `--recordings-dir` and already carries a matching `--data-dir` (leaving
///   freshly installed CLI/GUI schedules untouched).
/// - When rewriting IS needed, falls back to the existing plist's destination
///   (`--dest`, or `--url` + `FERRISCRIBE_BACKUP_APPEND_TOKEN`) if SQLite
///   `app_config` resolves to `LocalOnly` or fails `merge_destination`, so
///   CLI-installed off-machine schedules are never silently downgraded.
pub(crate) fn sync_plist_for_storage_path_change_with_reload<R>(
    data_dir: &std::path::Path,
    config: &medical_core::types::settings::AppConfig,
    plist_override: Option<&std::path::Path>,
    reload_fn: R,
) -> AppResult<Option<(PathBuf, Vec<u8>)>>
where
    R: Fn(&std::path::Path) -> AppResult<()>,
{
    let plist_path = match plist_override {
        Some(p) => p.to_path_buf(),
        None => {
            if !cfg!(target_os = "macos") {
                return Ok(None);
            }
            schedule::plist_path().map_err(backup_err)?
        }
    };
    match std::fs::symlink_metadata(&plist_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(AppError::Config(
                "refusing to sync launchd plist through a symlink".into(),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(AppError::Config(format!(
                "failed to inspect installed backup schedule: {e}"
            )));
        }
    }
    let prev_bytes = std::fs::read(&plist_path)
        .map_err(|e| AppError::Config(format!("failed to read installed backup schedule: {e}")))?;
    let xml = String::from_utf8_lossy(&prev_bytes);
    if let Some(args) = parse_plist_program_args(&xml) {
        let has_recordings_dir = plist_has_flag(&args, "--recordings-dir");
        let has_matching_data_dir = plist_flag_value(&args, "--data-dir")
            .is_some_and(|v| paths_match(std::path::Path::new(&v), data_dir));
        if !has_recordings_dir && has_matching_data_dir {
            return Ok(None);
        }
    }

    let mut cfg_clone = config.clone();
    cfg_clone.migrate();
    let plist_dest = parse_plist_destination(&xml);
    let destination = match merge_destination(&mut cfg_clone, None, None, None) {
        Ok(EffectiveDestination::LocalOnly) => {
            plist_dest.unwrap_or(EffectiveDestination::LocalOnly)
        }
        Ok(dest) => dest,
        Err(merge_err) => match plist_dest {
            Some(dest) => dest,
            None => return Err(merge_err),
        },
    };
    match sync_plist_at_path_with_reload(&plist_path, data_dir, &destination, reload_fn)? {
        Some(prev) => Ok(Some((plist_path, prev))),
        None => Ok(None),
    }
}

/// macOS-only production wrapper around [`sync_plist_at_path`]. No-op on
/// non-macOS platforms or when no schedule plist is installed.
fn sync_installed_plist_if_present(
    data_dir: &std::path::Path,
    config: &medical_core::types::settings::AppConfig,
    destination: &EffectiveDestination,
) -> AppResult<Option<(PathBuf, Vec<u8>)>> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let plist_path = schedule::plist_path().map_err(backup_err)?;
    match sync_plist_at_path(&plist_path, data_dir, config, destination, true)? {
        Some(prev) => Ok(Some((plist_path, prev))),
        None => Ok(None),
    }
}

/// Testable core of [`backup_install_schedule`]: validates destination
/// writability and merges destination args, runs `install_fn` to stage the
/// sidecar + install the plist BEFORE committing SQLite, and invokes
/// `rollback_fn` if the DB commit fails so DB and plist never diverge.
#[allow(clippy::too_many_arguments)]
fn install_schedule_inner<F, R>(
    db: &medical_db::Database,
    data_dir: &std::path::Path,
    hour: u32,
    minute: u32,
    url: Option<String>,
    token: Option<String>,
    dest_path: Option<String>,
    install_fn: F,
    rollback_fn: R,
) -> AppResult<(PathBuf, String)>
where
    F: FnOnce(&schedule::ScheduleConfig) -> AppResult<(PathBuf, String)>,
    R: FnOnce(),
{
    if hour > 23 || minute > 59 {
        return Err(AppError::InvalidInput(
            "time must be a valid 24h hour/minute".into(),
        ));
    }
    // Require an already-escrowed wrapping key BEFORE staging/installing a
    // launchd schedule so scheduled nightly backups can never run without an
    // escrowed recovery copy.
    let _wrapping = require_existing_wrapping_key()?;
    let validated_dest = match dest_path
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        Some(d) => {
            let expanded = expand_tilde(d);
            let canonical = crate::commands::validate_writable_directory(
                &expanded.to_string_lossy(),
                "backup",
            )?;
            Some(canonical.to_string_lossy().into_owned())
        }
        None => None,
    };

    let conn = db.conn()?;
    let mut config = SettingsRepo::load_config(&conn)?;
    config.migrate();
    let destination = merge_destination(&mut config, url, token, validated_dest)?;
    let recordings_dir = recordings_dir_for(&config, data_dir);
    if let EffectiveDestination::Folder { ref path } = destination {
        reject_overlapping_backup_destination(
            std::path::Path::new(path),
            data_dir,
            &recordings_dir,
        )?;
    }

    // Stage binary + install plist BEFORE committing DB so a failed install
    // never leaves SQLite pointing at an unscheduled/invalid destination.
    let placeholder_cfg = build_schedule_config(
        data_dir.join("bin").join("ferriscribe-backup"),
        hour,
        minute,
        &destination,
        data_dir,
    );
    let (binary_path, plist_name) = match install_fn(&placeholder_cfg) {
        Ok(res) => res,
        Err(e) => {
            rollback_fn();
            return Err(e);
        }
    };

    let commit_res: AppResult<()> = (|| {
        let tx = medical_db::unchecked_transaction_immediate(&conn)?;
        SettingsRepo::save_config(&tx, &config)?;
        if !config.onboarding_completed {
            SettingsRepo::set(&tx, "onboarding_started", "1")?;
        }
        tx.commit().map_err(medical_db::DbError::from)?;
        Ok(())
    })();
    if let Err(e) = commit_res {
        rollback_fn();
        return Err(e);
    }
    Ok((binary_path, plist_name))
}

/// Run [`install_schedule_inner`] serialized behind `cohere_settings_lock` on
/// Tokio's blocking pool so OS keychain access (`require_existing_wrapping_key`),
/// filesystem staging, and `launchctl` never block an async worker thread.
#[allow(clippy::too_many_arguments)]
async fn install_schedule_blocking<P, F, R>(
    db: std::sync::Arc<medical_db::Database>,
    data_dir: PathBuf,
    hour: u32,
    minute: u32,
    url: Option<String>,
    token: Option<String>,
    dest_path: Option<String>,
    prepare_hooks: P,
) -> AppResult<(PathBuf, String)>
where
    P: FnOnce(&std::path::Path) -> AppResult<(F, R)> + Send + 'static,
    F: FnOnce(&schedule::ScheduleConfig) -> AppResult<(PathBuf, String)>,
    R: FnOnce(),
{
    if hour > 23 || minute > 59 {
        return Err(AppError::InvalidInput(
            "time must be a valid 24h hour/minute".into(),
        ));
    }
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || -> AppResult<(PathBuf, String)> {
        let _mutation = mutation;
        let (install_fn, rollback_fn) = prepare_hooks(&data_dir)?;
        install_schedule_inner(
            &db,
            &data_dir,
            hour,
            minute,
            url,
            token,
            dest_path,
            install_fn,
            rollback_fn,
        )
    })
    .await
    .map_err(|e| AppError::Config(format!("schedule task: {e}")))?
}

/// Install the daily launchd agent (macOS only). Stages the bundled
/// sidecar to the stable `bin/` copy the plist points at, writes + loads
/// the plist BEFORE committing the target URL + append token to AppConfig
/// (encrypted DB) so a failed install leaves the previous config intact
/// and a failed DB commit rolls back the plist.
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

    let db = std::sync::Arc::clone(&state.db);
    let data_dir = state.data_dir.clone();
    let (binary_path, plist_name) =
        install_schedule_blocking(db, data_dir, hour, minute, url, token, dest_path, |dir| {
            let plist_target = schedule::plist_path().map_err(backup_err)?;
            let prev_plist_bytes = std::fs::read(&plist_target).ok();
            let bin_dir = dir.join("bin");
            let install_fn = move |template: &schedule::ScheduleConfig| {
                let binary = schedule::ensure_binary_copy(&bin_dir).map_err(backup_err)?;
                let cfg = schedule::ScheduleConfig {
                    binary_path: binary.clone(),
                    hour: template.hour,
                    minute: template.minute,
                    url: template.url.clone(),
                    token: template.token.clone(),
                    dest_dir: template.dest_dir.clone(),
                    data_dir: template.data_dir.clone(),
                    snapshots_dir: template.snapshots_dir.clone(),
                    recordings_dir: template.recordings_dir.clone(),
                    log_dir: template.log_dir.clone(),
                };
                let plist = schedule::install(&cfg).map_err(backup_err)?;
                let name = plist
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                Ok((binary, name))
            };
            let rollback_fn = move || restore_plist_at_path(&plist_target, prev_plist_bytes, true);
            Ok((install_fn, rollback_fn))
        })
        .await?;

    Ok(format!(
        "Daily backup scheduled at {hour:02}:{minute:02} ({plist_name}); tool staged at {}",
        binary_path.display()
    ))
}

async fn uninstall_schedule_with<F>(uninstall_fn: F) -> AppResult<String>
where
    F: FnOnce() -> AppResult<()> + Send + 'static,
{
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || {
        let _mutation = mutation;
        uninstall_fn()
    })
    .await
    .map_err(|e| AppError::Config(format!("schedule task: {e}")))??;
    Ok("Scheduled backup removed".into())
}

/// Remove the launchd agent. Idempotent.
#[tauri::command]
pub async fn backup_uninstall_schedule() -> AppResult<String> {
    if !cfg!(target_os = "macos") {
        return Err(AppError::Config("macOS-only".into()));
    }
    uninstall_schedule_with(|| schedule::uninstall().map_err(backup_err)).await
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

/// Load the EXISTING backup wrapping key for `backup_run_now`. Never mints a
/// fresh key silently — an un-escrowed wrapping key in the keychain with no
/// printed recovery sheet or USB file would make backups permanently
/// unrecoverable after machine loss (P1 #18).
pub(crate) fn require_existing_wrapping_key() -> AppResult<[u8; 32]> {
    match keys::load_wrapping_key() {
        Ok(key) => Ok(key),
        Err(medical_backup::BackupError::MissingKey(_)) => Err(AppError::Config(
            "no backup recovery key is set up yet — generate and print your recovery sheet \
             in Settings → Backup before running a backup"
                .into(),
        )),
        Err(e) => Err(backup_err(e)),
    }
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
        phase: &'static str,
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
    let wrapping = tokio::task::spawn_blocking(require_existing_wrapping_key)
        .await
        .map_err(|e| AppError::Config(format!("keychain task: {e}")))??;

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
        // Machine-bound config/keys.json is never copied into new production snapshots.
        keystore_path: None,
        target,
        keep_local: 14,
        staging_root: None,
        source_expectation,
        transport_loopback_test: false,
    };

    // Stage03 B1b1: the in-app job BORROWS the AppState's owner lease as
    // its source proof (never reacquires — AppOwner is exclusive), kept
    // alive through capture inside the blocking closure. Events stream LIVE
    // to the webview as each backup phase occurs.
    let app_for_job = app.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let state = app_for_job.state::<AppState>();
        let proof: &medical_db::ownership::DataDirLease = &state._data_dir_ownership;
        job::run_backup_job_with_progress(&cfg, db_key, wrapping, proof, |event| {
            let kind = match event.kind {
                job::JobEventKind::Ok => "ok",
                job::JobEventKind::Fail => "fail",
                job::JobEventKind::Step => "step",
            };
            let phase = event.phase.as_str();
            let _ = app_for_job.emit(
                "backup-job",
                JobEventPayload {
                    kind,
                    line: event.line.clone(),
                    phase,
                },
            );
        })
    })
    .await
    .map_err(|e| AppError::Config(format!("job task: {e}")))?;

    if !outcome.success() {
        warn!("in-app backup job outcome: {:?}", outcome.outcome());
    }
    Ok(BackupJobResultDto {
        outcome: outcome.outcome().as_str().to_string(),
        status_write_failed: outcome.status_write_failed.is_some(),
    })
}

/// Result of standalone recovery-key verification (`backup_verify_recovery_key`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyRecoveryKeyDto {
    pub matches: bool,
    pub message: String,
}

fn verify_recovery_key_inner(
    file_path: Option<String>,
    key_hex: Option<String>,
    check_code: Option<String>,
    current_wrapping: &[u8; 32],
) -> AppResult<VerifyRecoveryKeyDto> {
    let key_hex = key_hex.map(zeroize::Zeroizing::new);
    let submitted = zeroize::Zeroizing::new(
        if let Some(p) = file_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let bytes = read_validated_escrow_artifact_bytes(p)?;
            escrow::parse_key_from_artifact_bytes(&bytes).map_err(|e| {
                AppError::InvalidInput(format!("Could not verify recovery file: {e}"))
            })?
        } else if let Some(hex) = key_hex
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            escrow::parse_key_hex_flexible(hex, check_code.as_deref())
                .map_err(|e| AppError::InvalidInput(format!("{e}")))?
        } else {
            return Err(AppError::InvalidInput(
                "Choose a recovery file (.escrow / .txt) or type your 64-character recovery key."
                    .into(),
            ));
        },
    );
    let expected_tag = keys::escrow_canary_tag(current_wrapping);
    let actual_tag = keys::escrow_canary_tag(&submitted);
    let mut diff = 0u8;
    for (a, b) in expected_tag.iter().zip(actual_tag.iter()) {
        diff |= a ^ b;
    }
    if diff == 0 {
        Ok(VerifyRecoveryKeyDto {
            matches: true,
            message: "Your recovery key matches this computer's backups.".into(),
        })
    } else {
        Ok(VerifyRecoveryKeyDto {
            matches: false,
            message: "That key does not match this computer's backups.".into(),
        })
    }
}

/// Verify a user-supplied recovery file (`.escrow` / `.txt`) or typed 64-hex key
/// (+ optional check code) against this computer's existing wrapping key in
/// constant time. Never mints a key; never logs or returns key bytes.
#[tauri::command]
pub async fn backup_verify_recovery_key(
    file_path: Option<String>,
    key_hex: Option<String>,
    check_code: Option<String>,
) -> AppResult<VerifyRecoveryKeyDto> {
    tokio::task::spawn_blocking(move || {
        let current = zeroize::Zeroizing::new(require_existing_wrapping_key()?);
        verify_recovery_key_inner(file_path, key_hex, check_code, &current)
    })
    .await
    .map_err(|e| AppError::Config(format!("verify recovery key task: {e}")))?
}

/// Result of standalone non-destructive restore drill (`backup_run_restore_drill`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreDrillResultDto {
    pub passed: bool,
    pub snapshot_id: String,
    pub created_at: Option<String>,
    pub notes_checked: u64,
    pub audio_files_checked: u64,
    pub qualification: String,
    pub failures: Vec<String>,
}

fn run_restore_drill_inner(
    data_dir: &std::path::Path,
    dest: &EffectiveDestination,
    wrapping: &[u8; 32],
) -> AppResult<RestoreDrillResultDto> {
    let staging = crate::commands::recovery::LockedStagingDir::create_in(data_dir, ".drill-")?;
    let (snapshot_dir, summary) = match dest {
        EffectiveDestination::Folder { path } => {
            let store_root = PathBuf::from(path);
            let preview =
                medical_backup::restore_flow::inspect_restore_source(&store_root, wrapping)
                    .map_err(backup_err)?;
            if preview.has_unorderable_skipped {
                return Err(AppError::Config(
                    "The latest backup in your backup folder could not be verified because one or \
                     more committed backup receipts are missing or damaged."
                        .into(),
                ));
            }
            let newest = preview.snapshots.first().cloned().ok_or_else(|| {
                AppError::Config("No completed backups found in your backup folder yet.".into())
            })?;
            if preview
                .skipped_snapshots
                .iter()
                .any(|s| s.created_at.is_some_and(|t| t >= newest.created_at))
            {
                return Err(AppError::Config(
                    "The newest backup snapshot in your backup folder could not be read or \
                     decrypted — restore drill failed."
                        .into(),
                ));
            }
            let assembled = medical_backup::store::assemble_from_folder(
                &store_root,
                Some(&newest.snapshot_id),
                staging.path(),
                wrapping,
            )
            .map_err(backup_err)?;
            (assembled, newest)
        }
        EffectiveDestination::LocalOnly => {
            let backups_dir = data_dir.join("backups");
            let entries = match std::fs::read_dir(&backups_dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(AppError::Config(
                        "No local backups exist yet — run a backup first.".into(),
                    ));
                }
                Err(e) => {
                    return Err(AppError::Config(format!(
                        "Could not read local backups directory: {e}"
                    )));
                }
            };
            let mut candidates: Vec<(
                PathBuf,
                medical_backup::restore_flow::RestoreSnapshotSummary,
            )> = Vec::new();
            let mut unreadable_timestamps: Vec<chrono::DateTime<chrono::Utc>> = Vec::new();
            let mut has_damaged_receipt = false;

            for entry in entries {
                let entry = entry.map_err(|e| {
                    AppError::Config(format!("Could not read local backup entry: {e}"))
                })?;
                let file_type = entry.file_type().map_err(|e| {
                    AppError::Config(format!("Could not inspect local backup entry: {e}"))
                })?;
                if file_type.is_symlink() || !file_type.is_dir() {
                    continue;
                }
                let file_name = entry.file_name();
                let Some(dir_name) = file_name.to_str() else {
                    has_damaged_receipt = true;
                    continue;
                };
                if dir_name.starts_with('.') {
                    continue;
                }
                let p = entry.path();
                let receipt_path = p.join(medical_backup::snapshot::RECEIPT_FILE);
                let Ok(receipt_bytes) =
                    medical_security::secure_fs::read_file_nofollow(&receipt_path)
                else {
                    has_damaged_receipt = true;
                    continue;
                };
                let Ok(receipt) = serde_json::from_slice::<medical_backup::snapshot::SnapshotReceipt>(
                    &receipt_bytes,
                ) else {
                    has_damaged_receipt = true;
                    continue;
                };
                if receipt.snapshot_id != dir_name {
                    has_damaged_receipt = true;
                    continue;
                }
                let manifest_path = p.join(medical_backup::snapshot::MANIFEST_FILE);
                let inspect_res = medical_security::secure_fs::read_file_nofollow(&manifest_path)
                    .map_err(medical_backup::BackupError::from)
                    .and_then(|manifest_bytes| {
                        medical_backup::restore_flow::summarize_snapshot_metadata(
                            &receipt,
                            &manifest_bytes,
                            wrapping,
                        )
                    });
                match inspect_res {
                    Ok(summary) => candidates.push((p, summary)),
                    Err(_) => unreadable_timestamps.push(receipt.created_at),
                }
            }

            if has_damaged_receipt {
                return Err(AppError::Config(
                    "The latest local backup could not be verified because one or more local \
                     backup receipts are missing or damaged."
                        .into(),
                ));
            }
            candidates.sort_by(|(_, a), (_, b)| {
                b.created_at
                    .cmp(&a.created_at)
                    .then_with(|| b.snapshot_id.cmp(&a.snapshot_id))
            });
            let (newest_dir, newest) = candidates.into_iter().next().ok_or_else(|| {
                if !unreadable_timestamps.is_empty() {
                    AppError::Config(
                        "The newest local backup snapshot could not be read or decrypted — \
                         restore drill failed."
                            .into(),
                    )
                } else {
                    AppError::Config("No local backups exist yet — run a backup first.".into())
                }
            })?;
            if unreadable_timestamps
                .iter()
                .any(|&t| t >= newest.created_at)
            {
                return Err(AppError::Config(
                    "The newest local backup snapshot could not be read or decrypted — \
                     restore drill failed."
                        .into(),
                ));
            }
            (newest_dir, newest)
        }
        EffectiveDestination::Agent { .. } => {
            return Err(AppError::InvalidInput(
                "Test restore runs locally for USB/folder and local backups; Backup Server \
                 snapshots are verified independently by your server's verifier."
                    .into(),
            ));
        }
    };

    let scratch_root = staging.path().join("drill-scratch");
    std::fs::create_dir_all(&scratch_root)
        .map_err(|e| AppError::Other(format!("create drill scratch root: {e}")))?;
    let outcome =
        medical_backup::drill::run_drill_with_scratch_root(&snapshot_dir, wrapping, &scratch_root);
    Ok(RestoreDrillResultDto {
        passed: outcome.passed,
        snapshot_id: summary.snapshot_id,
        created_at: Some(summary.created_at.to_rfc3339()),
        notes_checked: summary.recording_count,
        audio_files_checked: summary.audio_file_count,
        qualification: summary.qualification,
        failures: outcome
            .failures
            .into_iter()
            .map(|f| sanitize_failure(&f))
            .collect(),
    })
}

/// Run a non-destructive test restore of the latest backup into a lock-protected
/// scratch directory inside `data_dir` (`KeyInstall::Skip`, coexisting safely
/// with the live `AppOwner` lease).
#[tauri::command]
pub async fn backup_run_restore_drill(
    state: tauri::State<'_, AppState>,
) -> AppResult<RestoreDrillResultDto> {
    let mut config = load_config(&state).await?;
    let dest = merge_destination(&mut config, None, None, None)?;
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let wrapping = zeroize::Zeroizing::new(require_existing_wrapping_key()?);
        run_restore_drill_inner(&data_dir, &dest, &wrapping)
    })
    .await
    .map_err(|e| AppError::Config(format!("restore drill task: {e}")))?
}

/// Return the rendered printable recovery sheet text for direct in-app printing.
/// Loads ONLY an existing wrapping key (never mints one).
#[tauri::command]
pub async fn backup_escrow_print_content() -> AppResult<String> {
    tokio::task::spawn_blocking(|| {
        let wrapping = zeroize::Zeroizing::new(require_existing_wrapping_key()?);
        Ok(escrow::render_recovery_sheet(&wrapping))
    })
    .await
    .map_err(|e| AppError::Config(format!("print sheet task: {e}")))?
}

/// Cross-platform testable check for Windows handle file attributes:
/// rejects any reparse point (symlink, junction, mount point) or non-regular file.
#[cfg(any(windows, test))]
const WIN_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

#[cfg(any(windows, test))]
fn validate_windows_handle_attributes(file_attributes: u32, is_file: bool) -> AppResult<()> {
    if (file_attributes & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(AppError::InvalidInput(
            "Refusing to remove a symbolic link or reparse point.".into(),
        ));
    }
    if !is_file {
        return Err(AppError::InvalidInput(
            "Refusing to remove non-regular file.".into(),
        ));
    }
    Ok(())
}

/// TOCTOU-safe, descriptor-verified local removal of a FerriScribe recovery
/// artifact (`.txt` sheet or `.escrow` USB file).
///
/// Validates the raw path BEFORE any canonicalization so symlinks cannot be
/// disguised, opens with non-following semantics (`O_NOFOLLOW` on Unix;
/// `FILE_FLAG_OPEN_REPARSE_POINT` + exclusive `share_mode(0)` + `DELETE` access
/// on Windows), verifies regular-file type, bounded size, and FerriScribe
/// header/magic through THAT open descriptor/handle, overwrites with zeros +
/// `sync_all()` through that descriptor/handle, and deletes safely:
/// - Unix: re-verifies `(dev, ino)` identity before unlink.
/// - Windows: verifies non-reparse handle identity via `GetFileInformationByHandle`
///   and deletes directly through that verified handle via
///   `SetFileInformationByHandle(FileDispositionInfo)` (no pathname reopen).
pub(crate) fn delete_escrow_artifact_inner(path_str: &str) -> AppResult<()> {
    delete_escrow_artifact_with_hook(path_str, |_| {})
}

fn delete_escrow_artifact_with_hook<F: FnOnce(&std::path::Path)>(
    path_str: &str,
    before_unlink: F,
) -> AppResult<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let raw = PathBuf::from(path_str.trim());
    if !raw.is_absolute() {
        return Err(AppError::InvalidInput(
            "Artifact path must be absolute.".into(),
        ));
    }
    if raw
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(AppError::InvalidInput(
            "Artifact path must not contain '..' traversal.".into(),
        ));
    }
    let parent = raw.parent().ok_or_else(|| {
        AppError::InvalidInput("Artifact path must have a parent directory.".into())
    })?;
    let canon_parent = std::fs::canonicalize(parent)
        .map_err(|e| AppError::InvalidInput(format!("Parent directory unavailable: {e}")))?;
    crate::commands::check_unix_system_dirs(&canon_parent)?;
    #[cfg(target_os = "windows")]
    {
        let parent_str = canon_parent.to_string_lossy();
        crate::commands::check_windows_system_dirs(&parent_str)?;
    }

    let pre_meta = std::fs::symlink_metadata(&raw)
        .map_err(|e| AppError::InvalidInput(format!("Artifact not found: {e}")))?;
    if pre_meta.file_type().is_symlink() {
        return Err(AppError::InvalidInput(
            "Refusing to remove a symbolic link.".into(),
        ));
    }

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&raw)
            .map_err(|e| AppError::InvalidInput(format!("Refusing to open artifact: {e}")))?
    };
    #[cfg(windows)]
    let mut file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const DELETE_ACCESS: u32 = 0x0001_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE_ACCESS)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&raw)
            .map_err(|e| AppError::InvalidInput(format!("Refusing to open artifact: {e}")))?
    };
    #[cfg(not(any(unix, windows)))]
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&raw)
        .map_err(|e| AppError::InvalidInput(format!("Refusing to open artifact: {e}")))?;

    let fd_meta = file
        .metadata()
        .map_err(|e| AppError::Other(format!("inspect artifact descriptor: {e}")))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        validate_windows_handle_attributes(fd_meta.file_attributes(), fd_meta.is_file())?;
    }
    #[cfg(not(windows))]
    if !fd_meta.is_file() {
        return Err(AppError::InvalidInput(
            "Refusing to remove non-regular file.".into(),
        ));
    }
    let len = fd_meta.len();
    if len == 0 || len > MAX_ESCROW_ARTIFACT_BYTES {
        return Err(AppError::InvalidInput(
            "File size does not match a FerriScribe recovery artifact.".into(),
        ));
    }

    let mut content = zeroize::Zeroizing::new(Vec::with_capacity(len as usize));
    file.read_to_end(&mut content)
        .map_err(|e| AppError::Other(format!("read artifact descriptor: {e}")))?;

    let is_usb_escrow = content.len() == 68 && content.starts_with(b"FBK1");
    let is_recovery_sheet = std::str::from_utf8(&content).is_ok_and(|text| {
        text.starts_with("FerriScribe Backup Recovery Sheet")
            && text.contains("-----BEGIN RECOVERY KEY-----")
            && text.contains("-----END RECOVERY KEY-----")
    });
    if !is_usb_escrow && !is_recovery_sheet {
        return Err(AppError::InvalidInput(
            "Selected file is not a recognized FerriScribe recovery sheet or .escrow key file."
                .into(),
        ));
    }

    let zeros = vec![0u8; content.len()];
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.write_all(&zeros))
        .and_then(|()| file.sync_all())
        .map_err(|e| AppError::Other(format!("overwrite artifact before removal: {e}")))?;

    before_unlink(&raw);

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct FileDispositionInfo {
            delete_file: u8,
        }
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        #[repr(C)]
        struct ByHandleFileInformation {
            file_attributes: u32,
            creation_time: FileTime,
            last_access_time: FileTime,
            last_write_time: FileTime,
            volume_serial_number: u32,
            file_size_high: u32,
            file_size_low: u32,
            number_of_links: u32,
            file_index_high: u32,
            file_index_low: u32,
        }
        const FILE_DISPOSITION_INFO_CLASS: u32 = 4;
        unsafe extern "system" {
            fn GetFileInformationByHandle(
                handle: *mut std::ffi::c_void,
                info: *mut ByHandleFileInformation,
            ) -> i32;
            fn SetFileInformationByHandle(
                handle: *mut std::ffi::c_void,
                class: u32,
                info: *const std::ffi::c_void,
                size: u32,
            ) -> i32;
        }
        let mut handle_info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
        let ok_info =
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), handle_info.as_mut_ptr()) };
        if ok_info == 0 {
            return Err(AppError::Other(
                "verify Windows handle identity before deletion failed".into(),
            ));
        }
        let handle_info = unsafe { handle_info.assume_init() };
        validate_windows_handle_attributes(handle_info.file_attributes, true)?;
        let disp = FileDispositionInfo { delete_file: 1 };
        let ok_del = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FILE_DISPOSITION_INFO_CLASS,
                (&disp as *const FileDispositionInfo).cast(),
                std::mem::size_of::<FileDispositionInfo>() as u32,
            )
        };
        if ok_del == 0 {
            return Err(AppError::Other(format!(
                "mark verified Windows handle for deletion failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        drop(file);
        return Ok(());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let post_meta = std::fs::symlink_metadata(&raw)
            .map_err(|e| AppError::Other(format!("re-check artifact before unlink: {e}")))?;
        if post_meta.file_type().is_symlink()
            || post_meta.dev() != fd_meta.dev()
            || post_meta.ino() != fd_meta.ino()
        {
            return Err(AppError::InvalidInput(
                "Artifact changed on disk during removal — refusing to unlink.".into(),
            ));
        }
    }
    #[cfg(not(windows))]
    {
        drop(file);
        std::fs::remove_file(&raw)
            .map_err(|e| AppError::Other(format!("remove local recovery artifact: {e}")))?;
        Ok(())
    }
}

#[tauri::command]
pub async fn backup_delete_escrow_artifact(path: String) -> AppResult<()> {
    tokio::task::spawn_blocking(move || delete_escrow_artifact_inner(&path))
        .await
        .map_err(|e| AppError::Other(format!("delete artifact task: {e}")))?
}

/// Serialized core of [`backup_refresh_tool_copy`]: acquires the shared
/// settings mutation lock BEFORE reading `AppConfig` from SQLite and holds it
/// across both sidecar staging and launchd plist sync so concurrent destination
/// changes or token rotations can never be overwritten with a stale snapshot.
async fn refresh_tool_copy_serialized<FStage, FSync>(
    db: std::sync::Arc<medical_db::Database>,
    data_dir: PathBuf,
    stage_binary_fn: FStage,
    sync_plist_fn: FSync,
) -> AppResult<String>
where
    FStage: FnOnce(&std::path::Path) -> AppResult<PathBuf> + Send + 'static,
    FSync: FnOnce(
            &std::path::Path,
            &medical_core::types::settings::AppConfig,
            &EffectiveDestination,
        ) -> AppResult<()>
        + Send
        + 'static,
{
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || -> AppResult<String> {
        let _mutation = mutation;
        stage_binary_fn(&data_dir.join("bin"))?;
        let conn = db.conn()?;
        let mut cfg = SettingsRepo::load_config(&conn)?;
        cfg.migrate();
        if let Ok(dest) = merge_destination(&mut cfg, None, None, None) {
            sync_plist_fn(&data_dir, &cfg, &dest)?;
        }
        Ok("Backup tool updated to the latest version".into())
    })
    .await
    .map_err(|e| AppError::Config(format!("tool refresh task: {e}")))?
}

/// Re-stage the bundled `ferriscribe-backup` sidecar binary into the stable
/// `data_dir/bin/` path and refresh any installed macOS launchd plist so
/// scheduled backups run the latest tool copy.
#[tauri::command]
pub async fn backup_refresh_tool_copy(state: tauri::State<'_, AppState>) -> AppResult<String> {
    if !cfg!(target_os = "macos") {
        return Err(AppError::Config(
            "Scheduled backup tool updates are only needed on macOS".into(),
        ));
    }
    let db = std::sync::Arc::clone(&state.db);
    let data_dir = state.data_dir.clone();
    refresh_tool_copy_serialized(
        db,
        data_dir,
        |bin_dir| schedule::ensure_binary_copy(bin_dir).map_err(backup_err),
        |dir, cfg, dest| {
            let _ = sync_installed_plist_if_present(dir, cfg, dest)?;
            Ok(())
        },
    )
    .await
}

/// Wizard-time destination probe: does the folder exist, can we write
/// to it, how much space is free, and does it pose internal-drive or
/// self-referential app-data risks. PHI-free by construction.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DestinationProbe {
    pub writable: bool,
    pub free_bytes: Option<u64>,
    pub problem: Option<String>,
    pub is_inside_app_data: bool,
    pub is_removable_volume: Option<bool>,
    pub estimated_backup_bytes: Option<u64>,
}

/// Canonicalize `path`, or when it doesn't yet exist, canonicalize its deepest
/// existing ancestor and re-append the remaining normal components.
fn canonicalize_or_deepest_ancestor(path: &std::path::Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }
    let mut cur = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(mut canon) = std::fs::canonicalize(&cur) {
            for part in tail.into_iter().rev() {
                canon.push(part);
            }
            return Some(canon);
        }
        let name = cur.file_name()?.to_os_string();
        tail.push(name);
        if !cur.pop() {
            return None;
        }
    }
}

/// Find the deepest existing ancestor of `path` (canonicalized) for OS volume
/// metadata queries.
fn deepest_existing_canonical(path: &std::path::Path) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&cur) {
            return Some(canon);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// Best-effort heuristic for whether a path lives on an external/removable
/// mount. Returns `None` when uncertain so UI can phrase guidance honestly.
pub(crate) fn guess_removable_volume(path: &std::path::Path) -> Option<bool> {
    let s = path.to_string_lossy();
    #[cfg(target_os = "macos")]
    {
        if let Some(rest) = s.strip_prefix("/Volumes/") {
            let vol = rest.split('/').next().unwrap_or("");
            if !vol.is_empty() && !vol.eq_ignore_ascii_case("Macintosh HD") {
                return Some(true);
            }
        }
        if s.starts_with("/Users/") || s.starts_with("/var/") || s.starts_with("/tmp/") {
            return Some(false);
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        if s.starts_with("/media/") || s.starts_with("/run/media/") || s.starts_with("/mnt/") {
            return Some(true);
        }
        if s.starts_with("/home/") || s.starts_with("/var/") || s.starts_with("/tmp/") {
            return Some(false);
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(root) = windows_volume_root(&s) {
            if root.starts_with("\\\\") {
                return Some(true);
            }
            let sys_drive = std::env::var("SystemDrive")
                .unwrap_or_else(|_| "C:".into())
                .to_ascii_uppercase();
            return Some(root != sys_drive);
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = s;
        None
    }
}

/// Extract a normalized Windows volume root (`"C:"` uppercase or
/// `"\\\\server\\share"` lowercase) from a path string. Pure & testable on
/// every platform.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_volume_root(raw: &str) -> Option<String> {
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    if let Some(unc) = stripped
        .strip_prefix(r"UNC\")
        .or_else(|| stripped.strip_prefix(r"\\"))
    {
        let mut parts = unc.split(['\\', '/']).filter(|p| !p.is_empty());
        let server = parts.next()?;
        let share = parts.next()?;
        return Some(format!(
            "\\\\{}\\{}",
            server.to_ascii_lowercase(),
            share.to_ascii_lowercase()
        ));
    }
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()));
    }
    None
}

/// Bounded recursive file-size walk (PHI-free: sizes only, never logs paths).
fn bounded_dir_bytes(root: &std::path::Path, max_entries: usize) -> u64 {
    let mut total: u64 = 0;
    let mut visited: usize = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > max_entries {
                return total;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() && !meta.file_type().is_symlink() {
                stack.push(entry.path());
            }
        }
    }
    total
}

fn estimate_backup_bytes(
    data_dir: &std::path::Path,
    recordings_dir: &std::path::Path,
) -> Option<u64> {
    let mut total: u64 = 0;
    for name in ["medical.db", "medical.db-wal"] {
        if let Ok(meta) = std::fs::metadata(data_dir.join(name)) {
            total = total.saturating_add(meta.len());
        }
    }
    if recordings_dir.is_dir() {
        total = total.saturating_add(bounded_dir_bytes(recordings_dir, 50_000));
    }
    Some(total)
}

const OVERLAPPING_APP_DATA_MSG: &str = "This folder is inside FerriScribe's own data directory. Choose an external drive or a separate folder so backups don't copy themselves.";

/// Returns `true` when `dest` overlaps `data_dir` or `recordings_dir` (either
/// is a parent/child of, or equal to, the other). Allowing a folder destination
/// inside `data_dir` (especially `data_dir/backups`) causes `StoreLayout::Folder`
/// and `StoreLayout::Local` to collide on the same directory and anchor state.
fn destination_overlaps_app_data(
    dest: &std::path::Path,
    data_dir: &std::path::Path,
    recordings_dir: &std::path::Path,
) -> bool {
    let canon_dest = canonicalize_or_deepest_ancestor(dest).unwrap_or_else(|| dest.to_path_buf());
    let overlaps_data = canonicalize_or_deepest_ancestor(data_dir)
        .is_some_and(|d| canon_dest.starts_with(&d) || d.starts_with(&canon_dest));
    let overlaps_rec = canonicalize_or_deepest_ancestor(recordings_dir)
        .is_some_and(|r| canon_dest.starts_with(&r) || r.starts_with(&canon_dest));
    overlaps_data || overlaps_rec
}

pub(crate) fn reject_overlapping_backup_destination(
    dest: &std::path::Path,
    data_dir: &std::path::Path,
    recordings_dir: &std::path::Path,
) -> AppResult<()> {
    if destination_overlaps_app_data(dest, data_dir, recordings_dir) {
        return Err(AppError::InvalidInput(OVERLAPPING_APP_DATA_MSG.into()));
    }
    Ok(())
}

pub(crate) fn probe_destination_inner(
    dest_path: &str,
    data_dir: &std::path::Path,
    recordings_dir: &std::path::Path,
) -> AppResult<DestinationProbe> {
    let expanded = expand_tilde(dest_path);
    let path = crate::commands::validate_user_path(&expanded.to_string_lossy())?;
    let estimated_backup_bytes = estimate_backup_bytes(data_dir, recordings_dir);
    if !path.is_dir() {
        return Ok(DestinationProbe {
            writable: false,
            free_bytes: None,
            problem: Some("folder not found — connect the drive and pick it again".into()),
            is_inside_app_data: false,
            is_removable_volume: guess_removable_volume(&path),
            estimated_backup_bytes,
        });
    }
    let canon_dest = canonicalize_or_deepest_ancestor(&path).unwrap_or_else(|| path.clone());
    let is_inside_app_data = destination_overlaps_app_data(&canon_dest, data_dir, recordings_dir);
    let is_removable_volume = guess_removable_volume(&canon_dest);
    let free_bytes = medical_backup::coverage::available_space(&canon_dest).ok();
    if is_inside_app_data {
        return Ok(DestinationProbe {
            writable: false,
            free_bytes,
            problem: Some(OVERLAPPING_APP_DATA_MSG.into()),
            is_inside_app_data: true,
            is_removable_volume,
            estimated_backup_bytes,
        });
    }
    let writable =
        crate::commands::validate_writable_directory(&canon_dest.to_string_lossy(), "backup")
            .is_ok();
    Ok(DestinationProbe {
        writable,
        free_bytes,
        problem: if writable {
            None
        } else {
            Some("FerriScribe can't write to this folder — check the drive's permissions".into())
        },
        is_inside_app_data: false,
        is_removable_volume,
        estimated_backup_bytes,
    })
}

#[tauri::command]
pub async fn backup_test_destination(
    state: tauri::State<'_, AppState>,
    dest_path: String,
) -> AppResult<DestinationProbe> {
    let config = load_config(&state).await?;
    let data_dir = state.data_dir.clone();
    let recordings_dir = recordings_dir_for(&config, &data_dir);
    tokio::task::spawn_blocking(move || {
        probe_destination_inner(&dest_path, &data_dir, &recordings_dir)
    })
    .await
    .map_err(|e| AppError::Config(format!("probe task: {e}")))?
}

/// Result of comparing two folders to warn against storing the recovery key on
/// the same drive/filesystem as the backups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SameVolumeCheck {
    /// `Some(true)` if both paths reside on the same OS volume/filesystem,
    /// `Some(false)` if they are on distinct volumes, or `None` when volume
    /// identity could not be determined.
    pub same_volume: Option<bool>,
    /// True if one canonical path is identical to or nested inside the other.
    pub overlaps_path: bool,
}

pub(crate) fn check_same_volume_inner(path_a: &str, path_b: &str) -> AppResult<SameVolumeCheck> {
    let a_trimmed = path_a.trim();
    let b_trimmed = path_b.trim();
    if a_trimmed.is_empty() || b_trimmed.is_empty() {
        return Ok(SameVolumeCheck {
            same_volume: None,
            overlaps_path: false,
        });
    }
    let exp_a = expand_tilde(a_trimmed);
    let exp_b = expand_tilde(b_trimmed);
    let canon_a = canonicalize_or_deepest_ancestor(&exp_a);
    let canon_b = canonicalize_or_deepest_ancestor(&exp_b);
    let overlaps_path = match (&canon_a, &canon_b) {
        (Some(a), Some(b)) => a.starts_with(b) || b.starts_with(a),
        _ => false,
    };

    #[cfg(unix)]
    let same_volume = {
        use std::os::unix::fs::MetadataExt;
        let meta_a = deepest_existing_canonical(&exp_a).and_then(|p| std::fs::metadata(p).ok());
        let meta_b = deepest_existing_canonical(&exp_b).and_then(|p| std::fs::metadata(p).ok());
        match (meta_a, meta_b) {
            (Some(ma), Some(mb)) => Some(ma.dev() == mb.dev()),
            _ => None,
        }
    };

    #[cfg(windows)]
    let same_volume = {
        let ra = canon_a
            .as_deref()
            .and_then(|p| windows_volume_root(&p.to_string_lossy()))
            .or_else(|| windows_volume_root(&exp_a.to_string_lossy()));
        let rb = canon_b
            .as_deref()
            .and_then(|p| windows_volume_root(&p.to_string_lossy()))
            .or_else(|| windows_volume_root(&exp_b.to_string_lossy()));
        match (ra, rb) {
            (Some(a), Some(b)) => Some(a == b),
            _ => None,
        }
    };

    #[cfg(not(any(unix, windows)))]
    let same_volume: Option<bool> = None;

    Ok(SameVolumeCheck {
        same_volume,
        overlaps_path,
    })
}

/// Compare two folder paths using canonical paths and OS volume/filesystem
/// identity so Step 2 can warn when a clinician picks the same drive/volume
/// for their recovery key and their backups.
#[tauri::command]
pub async fn backup_check_same_volume(
    path_a: String,
    path_b: String,
) -> AppResult<SameVolumeCheck> {
    tokio::task::spawn_blocking(move || check_same_volume_inner(&path_a, &path_b))
        .await
        .map_err(|e| AppError::Config(format!("volume check task: {e}")))?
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

async fn backup_test_agent_inner(
    db: &std::sync::Arc<medical_db::Database>,
    data_dir: &std::path::Path,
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
    // Enforce bare HTTPS origin up front so the append bearer token is never
    // transmitted over plaintext `http://`, even when `qualification_json` is omitted.
    if let Err(e) = validate_https_origin(&url) {
        return Ok(AgentProbe {
            ok: false,
            problem: Some(e.to_string()),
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
        let db = std::sync::Arc::clone(db);
        let config = tokio::task::spawn_blocking(move || -> AppResult<_> {
            let conn = db.conn()?;
            let mut config = SettingsRepo::load_config(&conn)?;
            config.migrate();
            Ok(config)
        })
        .await
        .map_err(|e| AppError::Config(format!("config task: {e}")))??;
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
    let scratch = data_dir.join("backups");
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
                None => {
                    match medical_backup::client::BackupClient::qualified_production(
                        &url,
                        &effective_token,
                    ) {
                        Ok(client) => match client.list_snapshots().await {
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
                        Err(e) => AgentProbe {
                            ok: false,
                            problem: Some(format!("Invalid backup target URL: {e}")),
                            qualified: None,
                        },
                    }
                }
            }
        }))
    })
    .await
    .map_err(|e| AppError::Config(format!("probe task: {e}")))?
}

#[tauri::command]
pub async fn backup_test_agent(
    state: tauri::State<'_, AppState>,
    url: String,
    token: String,
    qualification_json: Option<String>,
) -> AppResult<AgentProbe> {
    backup_test_agent_inner(&state.db, &state.data_dir, url, token, qualification_json).await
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
    qualification_json: Option<String>,
) -> AppResult<ConfigureAgentResultDto> {
    configure_agent_with_plist(
        &state.db,
        Some(&state.data_dir),
        &url,
        token,
        qualification_json,
        None,
        true,
    )
    .await
}

pub(crate) async fn configure_agent_with_plist(
    db: &std::sync::Arc<medical_db::Database>,
    data_dir: Option<&std::path::Path>,
    url: &str,
    token: Option<String>,
    qualification_json: Option<String>,
    plist_override: Option<PathBuf>,
    run_launchctl: bool,
) -> AppResult<ConfigureAgentResultDto> {
    let url = url.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return Err(AppError::InvalidInput(
            "the target URL cannot be blank".into(),
        ));
    }
    let parsed_expect = match qualification_json
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => {
            let expect = source_remote::parse_qualification_json(raw)
                .map_err(|e| AppError::InvalidInput(format!("trust export rejected: {e}")))?;
            if !expect.matches_target_url(&url) {
                return Err(AppError::InvalidInput(format!(
                    "the trust export is for target {} — it does not match {}",
                    expect.target_url, url
                )));
            }
            Some(expect)
        }
        None => None,
    };
    let db = std::sync::Arc::clone(db);
    let data_dir = data_dir.map(PathBuf::from);
    let token = token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(move || -> AppResult<ConfigureAgentResultDto> {
        let _mutation = mutation;
        let conn = db.conn()?;
        // URL-switch rule: a different target needs an explicit token AND
        // matching trust export — never a silently reused credential.
        let mut config = SettingsRepo::load_config(&conn)?;
        config.migrate();
        let stored_url = config
            .backup_target_url
            .clone()
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_string();
        let same_target = !stored_url.is_empty() && stored_url.eq_ignore_ascii_case(&url);
        if !same_target && token.is_none() {
            return Err(AppError::InvalidInput(
                "switching the target URL requires entering the append token again".into(),
            ));
        }
        let expect = match parsed_expect {
            Some(e) => e,
            None => {
                // Allow rotating the append token for the SAME already-qualified
                // target URL without forcing the clinician to re-paste the trust
                // export JSON. Refuse on first setup or any URL change.
                if !same_target {
                    return Err(AppError::InvalidInput(
                        "paste or load the admin trust export (nonsecret qualification JSON)"
                            .into(),
                    ));
                }
                match config.backup_source_qualification.clone() {
                    Some(existing) if existing.matches_target_url(&url) => existing,
                    _ => {
                        return Err(AppError::InvalidInput(
                            "paste or load the admin trust export (nonsecret qualification JSON)"
                                .into(),
                        ));
                    }
                }
            }
        };
        let merged = merge_destination(&mut config, Some(url.clone()), token, None)?;
        let EffectiveDestination::Agent { .. } = &merged else {
            return Err(AppError::InvalidInput(
                "expected an agent destination after merge".into(),
            ));
        };
        config.backup_source_qualification = Some(expect.clone());
        // If a macOS launchd schedule is already installed, keep its URL +
        // append token in sync BEFORE committing DB so stale credentials never
        // linger in ~/Library/LaunchAgents; roll back the plist if DB commit fails.
        let plist_rollback = match (&data_dir, &plist_override) {
            (Some(dd), Some(plist_path)) => {
                sync_plist_at_path(plist_path, dd, &config, &merged, run_launchctl)?
                    .map(|prev| (plist_path.clone(), prev))
            }
            (Some(dd), None) if run_launchctl => {
                sync_installed_plist_if_present(dd, &config, &merged)?
            }
            _ => None,
        };
        // ONE transaction: destination + expectations save or fail
        // together; a failed save leaves the old config intact.
        let commit_res: AppResult<()> = (|| {
            let tx = medical_db::unchecked_transaction_immediate(&conn)?;
            SettingsRepo::save_config(&tx, &config)?;
            if !config.onboarding_completed {
                SettingsRepo::set(&tx, "onboarding_started", "1")?;
            }
            tx.commit().map_err(medical_db::DbError::from)?;
            Ok(())
        })();
        if let Err(e) = commit_res {
            if let Some((plist_path, prev_bytes)) = plist_rollback {
                restore_plist_at_path(&plist_path, Some(prev_bytes), run_launchctl);
            }
            return Err(e);
        }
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
/// agent credentials/expectations via `merge_destination`, syncs any already-
/// installed macOS launchd plist so stale agent credentials never linger, and
/// returns the committed `AppConfig` so the frontend store stays synchronized.
#[tauri::command]
pub async fn backup_configure_folder(
    state: tauri::State<'_, AppState>,
    dest_path: String,
) -> AppResult<medical_core::types::settings::AppConfig> {
    backup_configure_folder_with_plist(&state.db, Some(&state.data_dir), &dest_path, None, true)
        .await
}

/// Testable core of [`backup_configure_folder`] (does not touch the host user's
/// `~/Library/LaunchAgents` plist).
#[cfg(test)]
pub(crate) async fn backup_configure_folder_inner(
    db: &std::sync::Arc<medical_db::Database>,
    dest_path: &str,
) -> AppResult<medical_core::types::settings::AppConfig> {
    backup_configure_folder_with_plist(db, None, dest_path, None, false).await
}

/// Shared implementation of [`backup_configure_folder`] with optional plist
/// sync target (for macOS production and isolated unit tests).
pub(crate) async fn backup_configure_folder_with_plist(
    db: &std::sync::Arc<medical_db::Database>,
    data_dir: Option<&std::path::Path>,
    dest_path: &str,
    plist_path_override: Option<PathBuf>,
    run_launchctl: bool,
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
    let data_dir = data_dir.map(PathBuf::from);
    let mutation = medical_stt_providers::models::cohere_settings_lock().await;
    tokio::task::spawn_blocking(
        move || -> AppResult<medical_core::types::settings::AppConfig> {
            let _mutation = mutation;
            let canonical = crate::commands::validate_writable_directory(&expanded_str, "backup")?;
            let canonical_str = canonical.to_string_lossy().into_owned();

            let conn = db.conn()?;
            let mut config = SettingsRepo::load_config(&conn)?;
            config.migrate();
            if let Some(dir) = data_dir.as_deref() {
                let recordings_dir = recordings_dir_for(&config, dir);
                reject_overlapping_backup_destination(&canonical, dir, &recordings_dir)?;
            }
            let merged = merge_destination(&mut config, None, None, Some(canonical_str))?;
            let EffectiveDestination::Folder { .. } = &merged else {
                return Err(AppError::InvalidInput(
                    "expected a folder destination after merge".into(),
                ));
            };
            // Keep any already-installed launchd plist in sync BEFORE committing
            // DB so old agent URL / append token never linger on disk.
            let plist_rollback = match (plist_path_override, data_dir.as_deref()) {
                (Some(plist_path), Some(dir)) => {
                    sync_plist_at_path(&plist_path, dir, &config, &merged, run_launchctl)?
                        .map(|prev| (plist_path, prev))
                }
                (None, Some(dir)) => sync_installed_plist_if_present(dir, &config, &merged)?,
                _ => None,
            };
            let commit_res: AppResult<()> = (|| {
                let tx = medical_db::unchecked_transaction_immediate(&conn)?;
                SettingsRepo::save_config(&tx, &config)?;
                if !config.onboarding_completed {
                    SettingsRepo::set(&tx, "onboarding_started", "1")?;
                }
                tx.commit().map_err(medical_db::DbError::from)?;
                Ok(())
            })();
            if let Err(e) = commit_res {
                if let Some((plist_path, prev_bytes)) = plist_rollback {
                    restore_plist_at_path(&plist_path, Some(prev_bytes), run_launchctl);
                }
                return Err(e);
            }
            crate::commands::settings::scrub_config_secrets(&mut config);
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
            has_append_token: true,
            dest_path: None,
            dest_display_name: None,
            target_url: Some("https://t.example".into()),
            schedule_hour: None,
            schedule_minute: None,
            failure_code: None,
            recovery_domain: None,
        };
        let json = serde_json::to_value(&status).unwrap();
        let obj = json.as_object().unwrap();
        for key in [
            "lastAttemptOutcome",
            "remoteVerificationState",
            "remoteCandidateState",
            "sourceQualificationConfigured",
            "hasAppendToken",
        ] {
            assert!(obj.contains_key(key), "camelCase {key} present");
        }
        assert_eq!(obj["hasAppendToken"], serde_json::json!(true));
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
        for v in [
            "awaitingVerification",
            "current",
            "superseded",
            "unqualified",
        ] {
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
            has_append_token: true,
            dest_path: None,
            dest_display_name: None,
            target_url: Some("https://t.example".into()),
            schedule_hour: None,
            schedule_minute: None,
            failure_code: None,
            recovery_domain: None,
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
        config.backup_target_url = Some("https://t.example:8741".into());
        config.backup_append_token = Some(SecretString("secret".into()));

        let d = merge_destination(&mut config, None, None, None).expect("merge");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "https://t.example:8741".into(),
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
        config.backup_target_url = Some("https://t.example:8741".into());
        config.backup_append_token = Some(SecretString("secret".into()));

        let d = merge_destination(&mut config, Some("  ".into()), Some("".into()), None)
            .expect("merge");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "https://t.example:8741".into(),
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
        config.backup_target_url = Some("https://old.example:8443".into());
        let d = merge_destination(
            &mut config,
            Some("https://new.example:8443".into()),
            Some("tok".into()),
            None,
        )
        .expect("merge");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "https://new.example:8443".into(),
                token: "tok".into()
            }
        );
    }

    /// A URL with no token anywhere must be rejected AT INSTALL TIME —
    /// not discovered by a failing unattended 3am push.
    #[test]
    fn merge_destination_rejects_url_without_token() {
        let mut config = AppConfig::default();
        let err = merge_destination(
            &mut config,
            Some("https://t.example:8741".into()),
            None,
            None,
        );
        assert!(err.is_err(), "fresh config + URL + no token must fail");

        // Also when a token was never stored and only the URL is re-sent.
        config.backup_target_url = Some("https://t.example:8741".into());
        config.backup_append_token = None;
        assert!(
            merge_destination(
                &mut config,
                Some("https://t.example:8741".into()),
                None,
                None
            )
            .is_err()
        );

        // A stored token satisfies the requirement.
        config.backup_append_token = Some(SecretString("kept".into()));
        let d = merge_destination(
            &mut config,
            Some("https://t.example:8741".into()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "https://t.example:8741".into(),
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
        config.backup_target_url = Some("https://t.example:8741".into());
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
            Some("https://t.example:8741".into()),
            Some("tok".into()),
            None,
        )
        .expect("switch");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "https://t.example:8741".into(),
                token: "tok".into()
            }
        );
        assert_eq!(config.backup_dest_path, None);
    }

    #[test]
    fn merge_destination_rejects_blank_dest() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("https://t.example:8741".into());
        config.backup_append_token = Some(SecretString("tok".into()));
        // A whitespace-only dest must neither switch destinations nor
        // clear the stored agent credentials.
        assert!(merge_destination(&mut config, None, None, Some("   ".into())).is_err());
        assert_eq!(
            config.backup_target_url.as_deref(),
            Some("https://t.example:8741")
        );
        assert!(config.backup_append_token.is_some());
    }

    #[test]
    fn merge_destination_rejects_both_passed_in_one_call() {
        let mut config = AppConfig::default();
        assert!(
            merge_destination(
                &mut config,
                Some("https://t.example:8741".into()),
                None,
                Some("/Volumes/BK".into())
            )
            .is_err()
        );
    }

    #[test]
    fn merge_destination_rejects_both_lingering_in_stored_config() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("https://t.example:8741".into());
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
        use medical_backup::drill::run_drill_with_scratch_root;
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
            let drill_scratch = tmp.path().join("drill-scratch");
            std::fs::create_dir_all(&drill_scratch).expect("drill scratch");
            let drill = run_drill_with_scratch_root(&snap_dir, &wrapping_key, &drill_scratch);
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

    /// P1 #17: switching target URL without a fresh append token MUST be
    /// rejected (never leaking the old server's credential onto the new URL),
    /// must leave the existing config untouched on rejection, and must enforce
    /// a bare HTTPS origin.
    #[test]
    fn p1_17_merge_destination_blocks_url_switch_token_leak_and_enforces_https_origin() {
        let mut config = AppConfig::default();
        config.backup_target_url = Some("https://old.example:8443".into());
        config.backup_append_token = Some(SecretString("old-server-secret".into()));
        config.backup_source_qualification = Some(
            source_remote::parse_qualification_json(
                r#"{"version":1,"target_url":"https://old.example:8443/","target_id":"0f0e0d0c-0b0a-4901-8201-030405060708","recovery_domain":"a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8a1b2c3d4e5f6a7b8","key_epoch":1,"verifier_epoch":1,"scope":"DEVICE","trust_root_pem":null}"#,
            )
            .expect("valid qualification"),
        );

        // Switching URL with None or blank token MUST fail and NOT leak old token.
        for tok in [None, Some(String::new()), Some("   ".into())] {
            let mut candidate = config.clone();
            let err = merge_destination(
                &mut candidate,
                Some("https://evil.example:8443".into()),
                tok,
                None,
            )
            .expect_err("URL switch without fresh token must be rejected");
            assert!(
                err.to_string().contains("append token"),
                "actionable error: {err}"
            );
            assert_eq!(
                candidate.backup_target_url.as_deref(),
                Some("https://old.example:8443"),
                "rejected merge must not mutate stored URL"
            );
            assert_eq!(
                candidate.backup_append_token.as_ref().map(|t| t.0.as_str()),
                Some("old-server-secret"),
                "rejected merge must not mutate stored token"
            );
            assert!(
                candidate.backup_source_qualification.is_some(),
                "rejected merge must not mutate stored qualification"
            );
        }

        // Same URL (different case + trailing slash) with None token preserves both.
        let mut same = config.clone();
        let d = merge_destination(
            &mut same,
            Some("https://OLD.EXAMPLE:8443/".into()),
            None,
            None,
        )
        .expect("same-target reinstall preserves token");
        assert_eq!(
            d,
            EffectiveDestination::Agent {
                url: "https://OLD.EXAMPLE:8443/".into(),
                token: "old-server-secret".into(),
            }
        );
        assert!(same.backup_source_qualification.is_some());

        // Non-HTTPS and non-origin URLs are all rejected.
        for bad_url in [
            "http://backup.example:8443",
            "https://user:pass@backup.example:8443",
            "https://backup.example:8443/subpath",
            "https://backup.example:8443/?q=1",
            "https://backup.example:8443/#frag",
            "not-a-url",
        ] {
            let mut c = AppConfig::default();
            assert!(
                merge_destination(&mut c, Some(bad_url.into()), Some("tok".into()), None).is_err(),
                "bad URL must be rejected: {bad_url}"
            );
        }
    }

    /// P1 #18: `require_existing_wrapping_key` refuses with an actionable
    /// error when no wrapping key exists and performs ZERO keychain writes
    /// (never silently mints an un-escrowed key).
    #[test]
    fn p1_18_require_existing_wrapping_key_refuses_and_never_mints() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _serial = medical_security::keychain::serial_test_lock();
        let writes = Arc::new(AtomicUsize::new(0));
        struct EmptyCountingProvider {
            writes: Arc<AtomicUsize>,
        }
        impl medical_security::keychain::SecretProvider for EmptyCountingProvider {
            fn get_secret(
                &self,
                _account: &str,
            ) -> Result<Option<[u8; 32]>, medical_security::keychain::KeychainError> {
                Ok(None)
            }
            fn set_secret(
                &self,
                _account: &str,
                _key: [u8; 32],
            ) -> Result<(), medical_security::keychain::KeychainError> {
                self.writes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn delete_secret(
                &self,
                _account: &str,
            ) -> Result<(), medical_security::keychain::KeychainError> {
                Ok(())
            }
        }
        let writes_clone = Arc::clone(&writes);
        medical_security::keychain::with_test_provider(
            EmptyCountingProvider {
                writes: writes_clone,
            },
            || {
                let err = require_existing_wrapping_key()
                    .expect_err("missing wrapping key must be refused");
                let msg = err.to_string().to_lowercase();
                assert!(
                    msg.contains("recovery"),
                    "error must direct user to generate/print recovery key: {msg}"
                );
            },
        );
        assert_eq!(
            writes.load(Ordering::SeqCst),
            0,
            "run-now must NEVER silently mint a wrapping key"
        );
    }

    /// P2: `verify_escrow_file_inner` validates paths (rejects relative/system/
    /// non-regular/oversized files) and propagates keychain errors instead of
    /// swallowing them with `.ok()`.
    #[test]
    fn p2_verify_escrow_file_validates_path_size_cap_and_propagates_keychain_errors() {
        let _serial = medical_security::keychain::serial_test_lock();
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();

        // Rejects blank, relative, system, directory, and oversized files.
        assert!(verify_escrow_file_inner("   ").is_err());
        assert!(verify_escrow_file_inner("relative/sheet.txt").is_err());
        assert!(verify_escrow_file_inner("/etc/hosts").is_err());
        assert!(verify_escrow_file_inner(&base.path().to_string_lossy()).is_err());

        let huge = base.path().join("huge.txt");
        std::fs::write(&huge, vec![b'A'; (MAX_ESCROW_ARTIFACT_BYTES + 1) as usize]).unwrap();
        let err = verify_escrow_file_inner(&huge.to_string_lossy()).unwrap_err();
        assert!(
            err.to_string().contains("size limit"),
            "oversized file must hit size cap: {err}"
        );

        // Write a real escrow sheet for key [0x42; 32].
        let key = [0x42u8; 32];
        let sheet = base.path().join("recovery-sheet.txt");
        escrow::write_recovery_sheet(&sheet, &key).unwrap();

        // Keychain error MUST propagate — never silently downgraded to None.
        struct FailingKeychain;
        impl medical_security::keychain::SecretProvider for FailingKeychain {
            fn get_secret(
                &self,
                _account: &str,
            ) -> Result<Option<[u8; 32]>, medical_security::keychain::KeychainError> {
                Err(medical_security::keychain::KeychainError::Access(
                    "user denied keychain access".into(),
                ))
            }
            fn set_secret(
                &self,
                _account: &str,
                _key: [u8; 32],
            ) -> Result<(), medical_security::keychain::KeychainError> {
                Ok(())
            }
            fn delete_secret(
                &self,
                _account: &str,
            ) -> Result<(), medical_security::keychain::KeychainError> {
                Ok(())
            }
        }
        medical_security::keychain::with_test_provider(FailingKeychain, || {
            let err = verify_escrow_file_inner(&sheet.to_string_lossy())
                .expect_err("keychain failure must propagate");
            assert!(
                err.to_string().contains("keychain"),
                "keychain error surfaced: {err}"
            );
        });

        // Matching key verifies cleanly; missing key (clean machine) verifies too.
        struct FixedKey(Option<[u8; 32]>);
        impl medical_security::keychain::SecretProvider for FixedKey {
            fn get_secret(
                &self,
                _account: &str,
            ) -> Result<Option<[u8; 32]>, medical_security::keychain::KeychainError> {
                Ok(self.0)
            }
            fn set_secret(
                &self,
                _account: &str,
                _key: [u8; 32],
            ) -> Result<(), medical_security::keychain::KeychainError> {
                Ok(())
            }
            fn delete_secret(
                &self,
                _account: &str,
            ) -> Result<(), medical_security::keychain::KeychainError> {
                Ok(())
            }
        }
        medical_security::keychain::with_test_provider(FixedKey(Some(key)), || {
            let msg = verify_escrow_file_inner(&sheet.to_string_lossy()).expect("matching key");
            assert!(msg.contains("verified"));
        });
        medical_security::keychain::with_test_provider(FixedKey(Some([0x99u8; 32])), || {
            assert!(verify_escrow_file_inner(&sheet.to_string_lossy()).is_err());
        });
        medical_security::keychain::with_test_provider(FixedKey(None), || {
            let msg = verify_escrow_file_inner(&sheet.to_string_lossy()).expect("clean machine");
            assert!(msg.contains("verified"));
        });
    }

    /// P2: `install_schedule_inner` validates folder writability and stages/
    /// installs the plist BEFORE mutating SQLite, and `sync_plist_at_path`
    /// updates existing plists on reconfiguration without creating new ones.
    #[tokio::test]
    async fn p2_schedule_install_stages_before_db_and_reconfig_syncs_existing_plist() {
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        {
            let conn = db.conn().unwrap();
            let mut initial = AppConfig::default();
            initial.backup_target_url = Some("https://old.example:8443".into());
            initial.backup_append_token = Some(SecretString("old-tok".into()));
            SettingsRepo::save_config(&conn, &initial).unwrap();
        }
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // 1. Failing plist installer leaves SQLite completely untouched.
        let folder = base.path().join("bk-folder");
        std::fs::create_dir_all(&folder).unwrap();
        let err = {
            let _serial = medical_security::keychain::serial_test_lock();
            let provider = medical_security::keychain::TestProvider::with_secrets(
                std::collections::HashMap::from([(
                    medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT.to_string(),
                    [0x41u8; 32],
                )]),
            );
            medical_security::keychain::with_test_provider(provider, || {
                let err = install_schedule_inner(
                    &db,
                    &data_dir,
                    4,
                    15,
                    None,
                    None,
                    Some(folder.to_string_lossy().into_owned()),
                    |_cfg| Err(AppError::Config("simulated sidecar staging failure".into())),
                    || {},
                )
                .expect_err("failed installer must return error");
                // 2. Non-existent folder fails BEFORE install_fn is invoked.
                let missing = base.path().join("missing-bk");
                let mut installer_called = false;
                assert!(
                    install_schedule_inner(
                        &db,
                        &data_dir,
                        4,
                        15,
                        None,
                        None,
                        Some(missing.to_string_lossy().into_owned()),
                        |_cfg| {
                            installer_called = true;
                            Ok((PathBuf::from("/bin/true"), "p.plist".into()))
                        },
                        || {},
                    )
                    .is_err()
                );
                assert!(
                    !installer_called,
                    "invalid folder must reject before staging/install"
                );
                err
            })
        };
        assert!(err.to_string().contains("simulated"));
        {
            let conn = db.conn().unwrap();
            let persisted = SettingsRepo::load_config(&conn).unwrap();
            assert_eq!(
                persisted.backup_target_url.as_deref(),
                Some("https://old.example:8443"),
                "failed schedule install must NOT mutate DB"
            );
            assert_eq!(
                persisted.backup_append_token.as_ref().map(|t| t.0.as_str()),
                Some("old-tok")
            );
            assert!(persisted.backup_dest_path.is_none());
        }

        // 3. `sync_plist_at_path`: no-op when no plist exists (never creates one).
        let plist_path = base.path().join("com.cortexuvula.ferriscribe.backup.plist");
        let cfg_initial = SettingsRepo::load_config(&db.conn().unwrap()).unwrap();
        let none_synced = sync_plist_at_path(
            &plist_path,
            &data_dir,
            &cfg_initial,
            &EffectiveDestination::Agent {
                url: "https://new.example:8443".into(),
                token: "new-tok".into(),
            },
            false,
        )
        .unwrap();
        assert!(none_synced.is_none());
        assert!(!plist_path.exists());

        // 4. Write an existing agent plist at 04:15 with old credentials, then
        //    sync to a new agent URL/token and verify 04:15 preserved + old token gone.
        let initial_plist = schedule::render_plist(&build_schedule_config(
            data_dir.join("bin").join("ferriscribe-backup"),
            4,
            15,
            &EffectiveDestination::Agent {
                url: "https://old.example:8443".into(),
                token: "old-tok".into(),
            },
            &data_dir,
        ));
        write_plist_bytes_private(&plist_path, initial_plist.as_bytes()).unwrap();
        assert_eq!(parse_plist_schedule_time(&initial_plist), Some((4, 15)));

        let prev = sync_plist_at_path(
            &plist_path,
            &data_dir,
            &cfg_initial,
            &EffectiveDestination::Agent {
                url: "https://new.example:8443".into(),
                token: "fresh-rotated-tok".into(),
            },
            false,
        )
        .unwrap();
        assert!(prev.is_some());
        let updated_agent_xml = std::fs::read_to_string(&plist_path).unwrap();
        assert_eq!(parse_plist_schedule_time(&updated_agent_xml), Some((4, 15)));
        assert!(updated_agent_xml.contains("https://new.example:8443"));
        assert!(updated_agent_xml.contains("fresh-rotated-tok"));
        assert!(!updated_agent_xml.contains("old-tok"));
        assert!(!updated_agent_xml.contains("https://old.example:8443"));

        // 5. Reconfiguring to a folder via `backup_configure_folder_with_plist`
        //    updates the existing plist to --dest and strips URL + append token.
        backup_configure_folder_with_plist(
            &db,
            Some(&data_dir),
            &folder.to_string_lossy(),
            Some(plist_path.clone()),
            false,
        )
        .await
        .expect("folder reconfig with plist sync");
        let updated_folder_xml = std::fs::read_to_string(&plist_path).unwrap();
        assert_eq!(
            parse_plist_schedule_time(&updated_folder_xml),
            Some((4, 15))
        );
        assert!(updated_folder_xml.contains("--dest"));
        assert!(!updated_folder_xml.contains("FERRISCRIBE_BACKUP_APPEND_TOKEN"));
        assert!(!updated_folder_xml.contains("fresh-rotated-tok"));
        assert!(!updated_folder_xml.contains("https://new.example:8443"));
    }

    #[test]
    fn write_plist_bytes_private_is_owner_only_and_refuses_symlinks() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("agent.plist");
        write_plist_bytes_private(&path, b"<plist>v1</plist>").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"<plist>v1</plist>");

        // No leftover temp sibling.
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["agent.plist".to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "plist must be 0600");

            // Re-writing over a pre-existing looser-mode plist heals it atomically.
            std::fs::remove_file(&path).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o644)
                .open(&path)
                .unwrap();
            write_plist_bytes_private(&path, b"<plist>v2</plist>").unwrap();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "existing plist healed to 0600");
            assert_eq!(std::fs::read(&path).unwrap(), b"<plist>v2</plist>");

            // Pre-planted symlink must be refused without modifying its target.
            let target = dir.path().join("victim.txt");
            std::fs::write(&target, b"untouched").unwrap();
            let link = dir.path().join("linked.plist");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let err = write_plist_bytes_private(&link, b"<plist>evil</plist>")
                .expect_err("symlinked plist path must be refused");
            assert!(err.to_string().contains("symlink"), "{err}");
            assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_launchctl_load_checks_exit_status() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("agent.plist");
        std::fs::write(&path, b"<plist/>").unwrap();

        run_launchctl_load("/usr/bin/true", &path).expect("exit 0 succeeds");
        let err = run_launchctl_load("/usr/bin/false", &path)
            .expect_err("non-zero launchctl exit must fail");
        assert!(err.to_string().contains("launchctl load failed"), "{err}");
    }

    #[test]
    fn sanitize_failure_preserves_benign_slash_words_and_redacts_spaced_paths_urls_and_unicode() {
        // Benign slash words stay readable.
        let io = sanitize_failure("disk I/O error on read/write and/or flush");
        assert!(io.contains("I/O"), "must keep I/O: {io}");
        assert!(io.contains("read/write"), "must keep read/write: {io}");
        assert!(io.contains("and/or"), "must keep and/or: {io}");

        // Quoted path with spaces & synthetic patient-name sentinel: ENTIRE span redacted.
        let quoted = sanitize_failure(
            r#"failed to open "/Users/Dr Jane Doe/Patients/John Q Patient/file.wav": permission denied"#,
        );
        assert!(
            !quoted.contains("Jane"),
            "must redact quoted name: {quoted}"
        );
        assert!(
            !quoted.contains("John"),
            "must redact patient sentinel: {quoted}"
        );
        assert!(
            !quoted.contains("Patient"),
            "must redact middle token: {quoted}"
        );
        assert!(
            quoted.contains("[path]"),
            "must insert placeholder: {quoted}"
        );
        assert!(
            quoted.contains("permission denied"),
            "keep reason: {quoted}"
        );

        // Unquoted path with spaces.
        let unquoted =
            sanitize_failure("cannot write /Users/Dr Jane Doe/Backups/snap.bin (disk full)");
        assert!(
            !unquoted.contains("Jane"),
            "must redact unquoted spaced path: {unquoted}"
        );
        assert!(unquoted.contains("[path]"), "{unquoted}");
        assert!(unquoted.contains("(disk full)"), "{unquoted}");

        // Unquoted path ending in space-separated components (no trailing slash).
        let unquoted_terminal =
            sanitize_failure("backup destination not available: /Volumes/John Q Patient");
        assert!(!unquoted_terminal.contains("John"), "{unquoted_terminal}");
        assert!(!unquoted_terminal.contains("Q"), "{unquoted_terminal}");
        assert!(
            !unquoted_terminal.contains("Patient"),
            "{unquoted_terminal}"
        );
        assert_eq!(
            unquoted_terminal,
            "backup destination not available: [path]"
        );

        let unquoted_paren =
            sanitize_failure("backup destination not available: /Volumes/John Q Patient (site 3)");
        assert!(!unquoted_paren.contains("John"), "{unquoted_paren}");
        assert!(!unquoted_paren.contains("Patient"), "{unquoted_paren}");
        assert_eq!(
            unquoted_paren,
            "backup destination not available: [path] (site 3)"
        );

        let unquoted_colon =
            sanitize_failure("cannot open /Volumes/John Q Patient: permission denied");
        assert!(!unquoted_colon.contains("John"), "{unquoted_colon}");
        assert!(!unquoted_colon.contains("Patient"), "{unquoted_colon}");
        assert_eq!(unquoted_colon, "cannot open [path]: permission denied");

        let unquoted_windows =
            sanitize_failure(r"failed to open C:\Users\Dr Jane Doe\Clinic Notes");
        assert!(!unquoted_windows.contains("Jane"), "{unquoted_windows}");
        assert!(!unquoted_windows.contains("Clinic"), "{unquoted_windows}");
        assert!(!unquoted_windows.contains("Notes"), "{unquoted_windows}");
        assert_eq!(unquoted_windows, "failed to open [path]");

        // URL with embedded credentials.
        let cred_url = sanitize_failure(
            "upload failed to https://admin:SuperSecretToken123@backup.clinic.org/v1?tok=abc",
        );
        assert!(!cred_url.contains("SuperSecretToken123"), "{cred_url}");
        assert!(!cred_url.contains("tok=abc"), "{cred_url}");
        assert!(cred_url.contains("[url]"), "{cred_url}");

        // Multibyte Unicode boundary truncation must never panic and stays <= 221 chars.
        let unicode = "é".repeat(300);
        let trunc = sanitize_failure(&unicode);
        assert_eq!(trunc.chars().count(), 221);
        assert!(trunc.ends_with('…'));
    }

    #[test]
    fn scrub_url_and_failure_classifier_cover_expected_cases() {
        assert_eq!(
            scrub_url_for_display("https://user:pass@backup.example.org:8443/api/?q=1#frag")
                .as_deref(),
            Some("https://backup.example.org:8443/api")
        );
        assert_eq!(scrub_url_for_display("   "), None);

        assert_eq!(
            classify_failure_code(Some("anything"), true).as_deref(),
            Some("destination_missing")
        );
        assert_eq!(
            classify_failure_code(Some("No space left on device (ENOSPC)"), false).as_deref(),
            Some("disk_full")
        );
        assert_eq!(
            classify_failure_code(Some("401 Unauthorized: invalid token"), false).as_deref(),
            Some("auth_failed")
        );
        assert_eq!(
            classify_failure_code(Some("disk I/O failure"), false).as_deref(),
            Some("io_error")
        );
        assert_eq!(
            classify_failure_code(Some("skipped: concurrent run"), false).as_deref(),
            Some("already_running")
        );
    }

    #[test]
    fn recovery_domain_matches_retention_hmac_and_never_exposes_key_bytes() {
        let wrapping = [0xA7u8; 32];
        let domain = medical_backup::retention::recovery_domain(&wrapping);
        let raw_key_hex = hex::encode(wrapping);
        assert_ne!(domain, raw_key_hex, "domain must not expose raw key bytes");
        assert!(!domain.contains(&raw_key_hex[..16]));
        // Must pass `validate_against_local` when embedded in a qualification struct.
        let expect = medical_core::types::settings::BackupSourceQualification {
            version: 1,
            target_url: "https://backup.clinic.test".into(),
            target_id: "target-1".into(),
            recovery_domain: domain.clone(),
            key_epoch: 1,
            verifier_epoch: 1,
            scope: "DEVICE".into(),
            trust_root_pem: None,
        };
        source_remote::validate_against_local(&expect, "https://backup.clinic.test", &wrapping)
            .expect("retention::recovery_domain must satisfy validate_against_local");
    }

    #[test]
    fn check_same_volume_detects_siblings_aliases_and_windows_roots() {
        let dir = tempfile::TempDir::new().unwrap();
        let a = dir.path().join("Desktop");
        let b = dir.path().join("Backups");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        // Sibling directories on the same OS volume must be detected even without overlap.
        let res = check_same_volume_inner(&a.to_string_lossy(), &b.to_string_lossy()).unwrap();
        assert_eq!(res.same_volume, Some(true), "sibling dirs share volume");
        assert!(!res.overlaps_path);

        // Nested overlap is detected.
        let child = b.join("sub");
        let res_nested =
            check_same_volume_inner(&b.to_string_lossy(), &child.to_string_lossy()).unwrap();
        assert!(res_nested.overlaps_path);
        assert_eq!(res_nested.same_volume, Some(true));

        // Symlink alias resolves to the real target and detects overlap + same volume.
        #[cfg(unix)]
        {
            let alias = dir.path().join("alias-to-backups");
            std::os::unix::fs::symlink(&b, &alias).unwrap();
            let res_alias =
                check_same_volume_inner(&alias.to_string_lossy(), &b.to_string_lossy()).unwrap();
            assert!(res_alias.overlaps_path);
            assert_eq!(res_alias.same_volume, Some(true));
        }

        // Windows drive casing + UNC roots (platform-independent helper tests).
        assert_eq!(
            windows_volume_root(r"c:\Users\Doc\Desktop"),
            windows_volume_root(r"C:\Backups")
        );
        assert_ne!(
            windows_volume_root(r"C:\Users\Doc"),
            windows_volume_root(r"E:\ClinicBackup")
        );
        assert_eq!(
            windows_volume_root(r"\\ClinicNAS\Backups\a"),
            windows_volume_root(r"\\clinicnas\backups\b")
        );
        assert_ne!(
            windows_volume_root(r"\\ClinicNAS\Backups\a"),
            windows_volume_root(r"\\ClinicNAS\OtherShare\a")
        );
    }

    #[test]
    fn probe_destination_blocks_inside_app_data_and_estimates_size() {
        let base = dirs::home_dir().unwrap_or_else(|| std::env::current_dir().unwrap());
        let root = tempfile::Builder::new()
            .prefix(".ferriscribe-probe-test-")
            .tempdir_in(&base)
            .unwrap();
        let data_dir = root.path().join("app-data");
        let rec_dir = data_dir.join("recordings");
        let inside = data_dir.join("backups-here");
        let outside = root.path().join("external-dest");
        std::fs::create_dir_all(&rec_dir).unwrap();
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(data_dir.join("medical.db"), vec![0u8; 4096]).unwrap();
        std::fs::write(rec_dir.join("take.wav.enc"), vec![0u8; 2048]).unwrap();

        let blocked =
            probe_destination_inner(&inside.to_string_lossy(), &data_dir, &rec_dir).unwrap();
        assert!(blocked.is_inside_app_data);
        assert!(!blocked.writable);
        assert!(
            blocked
                .problem
                .as_deref()
                .unwrap_or("")
                .contains("FerriScribe's own data")
        );
        assert_eq!(blocked.estimated_backup_bytes, Some(6144));

        let ok = probe_destination_inner(&outside.to_string_lossy(), &data_dir, &rec_dir).unwrap();
        assert!(!ok.is_inside_app_data);
        assert!(ok.writable);
        assert_eq!(ok.estimated_backup_bytes, Some(6144));
    }

    #[tokio::test]
    async fn configure_agent_allows_same_url_token_rotation_without_repasting_trust_json() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = std::sync::Arc::new(
            medical_db::Database::open(&dir.path().join("medical.db"), None).unwrap(),
        );
        let wrapping = [0x33u8; 32];
        let domain = medical_backup::retention::recovery_domain(&wrapping);
        let target_id = uuid::Uuid::new_v4().to_string();
        let trust_json = serde_json::json!({
            "version": 1,
            "target_url": "https://backup.clinic.test:8443",
            "target_id": target_id,
            "recovery_domain": domain,
            "key_epoch": 1,
            "verifier_epoch": 1,
            "scope": "DEVICE"
        })
        .to_string();

        // First setup requires trust JSON.
        let err = configure_agent_with_plist(
            &db,
            Some(dir.path()),
            "https://backup.clinic.test:8443",
            Some("tok-v1".into()),
            None,
            None,
            false,
        )
        .await
        .expect_err("first setup without trust export must fail");
        assert!(err.to_string().contains("trust export"));

        // Initial valid save stores URL, token, and trust expectations.
        let saved = configure_agent_with_plist(
            &db,
            Some(dir.path()),
            "https://backup.clinic.test:8443",
            Some("tok-v1".into()),
            Some(trust_json),
            None,
            false,
        )
        .await
        .expect("initial save succeeds");
        assert_eq!(saved.target_id, target_id);

        // Same-URL token rotation succeeds with qualification_json = None.
        let rotated = configure_agent_with_plist(
            &db,
            Some(dir.path()),
            "https://backup.clinic.test:8443",
            Some("tok-v2".into()),
            None,
            None,
            false,
        )
        .await
        .expect("same-URL token rotation without trust JSON succeeds");
        assert_eq!(rotated.target_id, target_id);

        let conn = db.conn().unwrap();
        let cfg = SettingsRepo::load_config(&conn).unwrap();
        assert_eq!(
            cfg.backup_append_token.as_ref().map(|t| t.0.as_str()),
            Some("tok-v2")
        );

        // Switching to a different URL without trust JSON is STILL refused.
        let switch_err = configure_agent_with_plist(
            &db,
            Some(dir.path()),
            "https://other.clinic.test:8443",
            Some("tok-v3".into()),
            None,
            None,
            false,
        )
        .await
        .expect_err("URL switch without trust JSON must fail");
        assert!(switch_err.to_string().contains("trust export"));
    }

    #[tokio::test]
    async fn refresh_tool_copy_waits_for_settings_lock_and_syncs_latest_destination() {
        let dir = tempfile::TempDir::new().unwrap();
        let db = std::sync::Arc::new(
            medical_db::Database::open(&dir.path().join("medical.db"), None).unwrap(),
        );
        // Seed an initial destination before the concurrent mutation begins.
        {
            let conn = db.conn().unwrap();
            let mut initial = AppConfig::default();
            initial.backup_dest_path = Some("/Volumes/OldDrive".into());
            SettingsRepo::save_config(&conn, &initial).unwrap();
        }

        // Hold the shared settings mutation lock (as `backup_configure_folder` /
        // `backup_configure_agent` does) while launching tool refresh.
        let guard = medical_stt_providers::models::cohere_settings_lock().await;
        let seen_dest = std::sync::Arc::new(std::sync::Mutex::new(None::<EffectiveDestination>));
        let seen_dest_clone = std::sync::Arc::clone(&seen_dest);
        let db_clone = std::sync::Arc::clone(&db);
        let data_dir = dir.path().to_path_buf();

        let refresh_task = tokio::spawn(async move {
            refresh_tool_copy_serialized(
                db_clone,
                data_dir,
                |bin_dir| Ok(bin_dir.join("ferriscribe-backup")),
                move |_dir, _cfg, dest| {
                    *seen_dest_clone.lock().unwrap() = Some(dest.clone());
                    Ok(())
                },
            )
            .await
        });

        // Give the spawned refresh task time to block on `cohere_settings_lock()`.
        tokio::task::yield_now().await;
        assert!(
            seen_dest.lock().unwrap().is_none(),
            "refresh must wait while another settings mutation holds the lock"
        );

        // Commit the newer destination before releasing the lock.
        {
            let conn = db.conn().unwrap();
            let mut updated = SettingsRepo::load_config(&conn).unwrap();
            updated.backup_dest_path = Some("/Volumes/NewDrive".into());
            SettingsRepo::save_config(&conn, &updated).unwrap();
        }
        drop(guard);

        let msg = refresh_task
            .await
            .expect("refresh task join")
            .expect("refresh succeeds");
        assert!(msg.contains("updated"), "{msg}");
        assert_eq!(
            seen_dest.lock().unwrap().clone(),
            Some(EffectiveDestination::Folder {
                path: "/Volumes/NewDrive".into(),
            }),
            "refresh must sync the post-mutation destination, never a stale snapshot"
        );
    }

    #[test]
    fn verify_recovery_key_matches_and_rejects_wrong_key_for_file_and_typed_hex() {
        #[cfg(unix)]
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let dir = tempfile::TempDir::new().unwrap();
        let current = [0x44u8; 32];
        let other = [0x55u8; 32];
        let sheet = dir.path().join(escrow::SHEET_FILENAME);
        let usb = dir.path().join(escrow::USB_FILENAME);
        escrow::write_recovery_sheet(&sheet, &current).unwrap();
        escrow::write_usb_file(&usb, &other).unwrap();

        let ok_sheet = verify_recovery_key_inner(
            Some(sheet.to_string_lossy().into_owned()),
            None,
            None,
            &current,
        )
        .unwrap();
        assert!(ok_sheet.matches);

        let wrong_usb = verify_recovery_key_inner(
            Some(usb.to_string_lossy().into_owned()),
            None,
            None,
            &current,
        )
        .unwrap();
        assert!(!wrong_usb.matches);

        let canary = hex::encode(keys::escrow_canary_tag(&current));
        let spaced = format!(
            "{} {}",
            &hex::encode(current)[..32],
            &hex::encode(current)[32..]
        );
        let ok_hex =
            verify_recovery_key_inner(None, Some(spaced), Some(canary[..16].to_string()), &current)
                .unwrap();
        assert!(ok_hex.matches);
    }

    #[test]
    fn restore_drill_inner_verifies_folder_backup_while_app_owner_lease_is_held() {
        let data = tempfile::TempDir::new().unwrap();
        let store = tempfile::TempDir::new().unwrap();
        let db_key = [0x66u8; 32];
        let wrapping = [0x67u8; 32];
        let db_path = data.path().join("medical.db");
        let rec_dir = data.path().join("recordings");
        std::fs::create_dir_all(&rec_dir).unwrap();
        let db = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
        let conn = db.conn().unwrap();
        let rec_id = uuid::Uuid::new_v4();
        let audio_path = rec_dir.join(format!("{rec_id}.wav.enc"));
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        std::fs::write(
            &audio_path,
            medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF-drill-audio")
                .unwrap(),
        )
        .unwrap();
        let mut rec =
            medical_core::types::recording::Recording::new(format!("{rec_id}.wav.enc"), audio_path);
        rec.id = rec_id;
        medical_db::recordings::RecordingsRepo::insert(&conn, &rec).unwrap();
        drop(conn);
        drop(db);

        // Hold live AppOwner on data_dir throughout the drill (proving coexistence).
        let _app_lease = medical_db::ownership::try_acquire_exclusive(
            data.path(),
            medical_db::ownership::LeaseMode::AppOwner,
        )
        .unwrap();
        let cfg = job::JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path,
            recordings_dir: rec_dir,
            keystore_path: None,
            target: Some(job::BackupTarget::Folder {
                path: store.path().to_path_buf(),
            }),
            keep_local: 5,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let out = job::run_backup_job(&cfg, db_key, wrapping, &_app_lease);
        assert_eq!(out.outcome(), job::JobAttemptOutcome::Verified);

        let drill_res = run_restore_drill_inner(
            data.path(),
            &EffectiveDestination::Folder {
                path: store.path().to_string_lossy().into_owned(),
            },
            &wrapping,
        )
        .expect("standalone restore drill passes while AppOwner lease is held");
        assert!(drill_res.passed);
        assert_eq!(drill_res.notes_checked, 1);
        assert_eq!(drill_res.audio_files_checked, 1);
        assert!(drill_res.failures.is_empty());
    }

    #[test]
    fn delete_escrow_artifact_removes_genuine_txt_and_escrow_and_rejects_symlinks_non_escrow_and_oversized()
     {
        let base = dirs::home_dir().unwrap_or_else(|| std::env::current_dir().unwrap());
        let dir = tempfile::Builder::new()
            .prefix(".ferriscribe-escrow-del-test-")
            .tempdir_in(&base)
            .unwrap();
        let key = [0x88u8; 32];

        // 1. Genuine .txt recovery sheet is removed cleanly.
        let sheet = dir.path().join(escrow::SHEET_FILENAME);
        escrow::write_recovery_sheet(&sheet, &key).unwrap();
        delete_escrow_artifact_inner(&sheet.to_string_lossy()).expect("delete .txt sheet");
        assert!(!sheet.exists());

        // 2. Genuine .escrow USB file is removed cleanly.
        let usb = dir.path().join(escrow::USB_FILENAME);
        escrow::write_usb_file(&usb, &key).unwrap();
        delete_escrow_artifact_inner(&usb.to_string_lossy()).expect("delete .escrow");
        assert!(!usb.exists());

        // 3. Non-escrow text file is refused and untouched.
        let normal = dir.path().join("notes.txt");
        std::fs::write(&normal, b"do not delete my notes").unwrap();
        assert!(delete_escrow_artifact_inner(&normal.to_string_lossy()).is_err());
        assert_eq!(std::fs::read(&normal).unwrap(), b"do not delete my notes");

        // 4. Oversized file (>64 KiB) is refused and untouched.
        let huge = dir.path().join("huge.txt");
        let mut huge_bytes = b"FerriScribe Backup Recovery Sheet\n-----BEGIN RECOVERY KEY-----\n-----END RECOVERY KEY-----\n".to_vec();
        huge_bytes.resize(70 * 1024, b'A');
        std::fs::write(&huge, &huge_bytes).unwrap();
        assert!(delete_escrow_artifact_inner(&huge.to_string_lossy()).is_err());
        assert!(huge.exists());

        // 5. Symlink pointing to a genuine sheet is refused and target survives.
        #[cfg(unix)]
        {
            let real_sheet = dir.path().join("real-sheet.txt");
            escrow::write_recovery_sheet(&real_sheet, &key).unwrap();
            let link = dir.path().join("symlink-sheet.txt");
            std::os::unix::fs::symlink(&real_sheet, &link).unwrap();
            assert!(delete_escrow_artifact_inner(&link.to_string_lossy()).is_err());
            assert!(
                real_sheet.exists(),
                "symlink target must never be wiped/unlinked"
            );
        }

        // 6. Windows handle attribute validator rejects reparse points and non-regular files.
        assert!(validate_windows_handle_attributes(0x0080, true).is_ok());
        assert!(
            validate_windows_handle_attributes(WIN_FILE_ATTRIBUTE_REPARSE_POINT, true).is_err()
        );
        assert!(validate_windows_handle_attributes(0x0080, false).is_err());

        // 7. Concurrent path swap before unlink is refused (Unix) or blocked by exclusive handle (Windows),
        //    leaving the replacement file intact.
        let raced = dir.path().join("raced-sheet.txt");
        let replacement = dir.path().join("replacement.txt");
        escrow::write_recovery_sheet(&raced, &key).unwrap();
        std::fs::write(&replacement, b"precious clinical note").unwrap();
        let swap_err = delete_escrow_artifact_with_hook(&raced.to_string_lossy(), |p| {
            let _ = std::fs::rename(&replacement, p);
        });
        #[cfg(unix)]
        {
            assert!(
                swap_err.is_err(),
                "concurrent path swap before unlink must be refused"
            );
            assert_eq!(
                std::fs::read(&raced).unwrap(),
                b"precious clinical note",
                "swapped-in file must NOT be unlinked"
            );
        }
        #[cfg(windows)]
        {
            // Under exclusive share_mode(0), the concurrent rename is rejected by Windows
            // and the verified handle is deleted while `replacement` survives intact.
            swap_err.expect("exclusive handle deletion completes");
            assert!(!raced.exists());
            assert_eq!(
                std::fs::read(&replacement).unwrap(),
                b"precious clinical note"
            );
        }
    }

    #[tokio::test]
    async fn p1_22_backup_test_agent_rejects_plaintext_http_without_sending_bearer_token() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let hit = Arc::new(AtomicBool::new(false));
        let hit_clone = Arc::clone(&hit);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((_stream, _)) = listener.accept().await {
                hit_clone.store(true, Ordering::SeqCst);
            }
        });

        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        let data = tempfile::tempdir().unwrap();
        let probe = backup_test_agent_inner(
            &db,
            data.path(),
            format!("http://{addr}"),
            "secret-append-token".into(),
            None,
        )
        .await
        .expect("probe returns structured AgentProbe");
        assert!(!probe.ok, "plaintext http:// must be rejected");
        assert!(
            probe
                .problem
                .as_deref()
                .is_some_and(|p| p.contains("HTTPS")),
            "expected HTTPS error, got: {:?}",
            probe.problem
        );
        assert!(
            !hit.load(Ordering::SeqCst),
            "append bearer token must NEVER be sent over plaintext HTTP"
        );
        server.abort();
    }

    #[test]
    fn p1_23_install_schedule_rolls_back_plist_when_installer_fails_midway() {
        let _serial = medical_security::keychain::serial_test_lock();
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let folder = base.path().join("dest");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&folder).unwrap();

        let plist_path = base.path().join("com.cortexuvula.ferriscribe.backup.plist");
        let original_bytes = b"<plist>original-schedule</plist>".to_vec();
        std::fs::write(&plist_path, &original_bytes).unwrap();
        let prev_bytes = std::fs::read(&plist_path).ok();

        let plist_for_install = plist_path.clone();
        let plist_for_rollback = plist_path.clone();
        let provider = medical_security::keychain::TestProvider::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT.to_string(),
                [0x42u8; 32],
            )]),
        );
        let err = medical_security::keychain::with_test_provider(provider, || {
            install_schedule_inner(
                &db,
                &data_dir,
                3,
                30,
                None,
                None,
                Some(folder.to_string_lossy().into_owned()),
                move |_cfg| {
                    // Simulate schedule::install overwriting the plist before launchctl load fails.
                    std::fs::write(&plist_for_install, b"<plist>uncommitted-broken</plist>")
                        .unwrap();
                    Err(AppError::Config("simulated launchctl load failure".into()))
                },
                move || restore_plist_at_path(&plist_for_rollback, prev_bytes, false),
            )
            .expect_err("mid-way schedule::install failure must return error")
        });
        assert!(err.to_string().contains("launchctl load"));
        assert_eq!(
            std::fs::read(&plist_path).unwrap(),
            original_bytes,
            "previous plist must be restored when schedule::install fails mid-way"
        );
    }

    #[test]
    fn p1_25_verify_recovery_key_enforces_path_type_and_size_validation() {
        let current = [0x77u8; 32];
        #[cfg(unix)]
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let dir = tempfile::tempdir().unwrap();

        // 1. Relative path is rejected.
        assert!(
            verify_recovery_key_inner(Some("relative/sheet.txt".into()), None, None, &current)
                .is_err()
        );

        // 2. Directory (non-regular file) is rejected.
        assert!(
            verify_recovery_key_inner(
                Some(dir.path().to_string_lossy().into_owned()),
                None,
                None,
                &current,
            )
            .is_err()
        );

        // 3. Oversized file (> MAX_ESCROW_ARTIFACT_BYTES) is rejected before unbounded read.
        let huge = dir.path().join("huge-recovery.txt");
        let mut huge_bytes = Vec::new();
        huge_bytes.resize((MAX_ESCROW_ARTIFACT_BYTES as usize) + 1024, b'X');
        std::fs::write(&huge, &huge_bytes).unwrap();
        let err = verify_recovery_key_inner(
            Some(huge.to_string_lossy().into_owned()),
            None,
            None,
            &current,
        )
        .expect_err("oversized recovery artifact must be rejected");
        assert!(
            err.to_string().contains("size limit"),
            "expected size limit error, got: {err}"
        );

        // 4. Valid sheet still verifies cleanly.
        let sheet = dir.path().join("valid-sheet.txt");
        escrow::write_recovery_sheet(&sheet, &current).unwrap();
        let ok = verify_recovery_key_inner(
            Some(sheet.to_string_lossy().into_owned()),
            None,
            None,
            &current,
        )
        .expect("valid recovery sheet must verify");
        assert!(ok.matches);
    }

    #[tokio::test]
    async fn p2_22_configure_folder_and_install_schedule_reject_app_data_overlap() {
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("app-data");
        let backups_sub = data_dir.join("backups");
        let custom_recordings = base.path().join("custom-recordings");
        std::fs::create_dir_all(&backups_sub).unwrap();
        std::fs::create_dir_all(&custom_recordings).unwrap();
        {
            let conn = db.conn().unwrap();
            let mut cfg = AppConfig::default();
            cfg.storage_path = Some(custom_recordings.to_string_lossy().into_owned());
            SettingsRepo::save_config(&conn, &cfg).unwrap();
        }

        // Overlapping data_dir/backups rejected by backup_configure_folder_with_plist.
        let err_data = backup_configure_folder_with_plist(
            &db,
            Some(&data_dir),
            &backups_sub.to_string_lossy(),
            None,
            false,
        )
        .await
        .expect_err("data_dir/backups overlap must be rejected");
        assert!(err_data.to_string().contains("data directory"));

        // Overlapping custom recordings_dir rejected by backup_configure_folder_with_plist.
        let err_rec = backup_configure_folder_with_plist(
            &db,
            Some(&data_dir),
            &custom_recordings.to_string_lossy(),
            None,
            false,
        )
        .await
        .expect_err("recordings_dir overlap must be rejected");
        assert!(err_rec.to_string().contains("data directory"));

        // Both overlaps rejected by install_schedule_inner BEFORE installer runs.
        let _serial = medical_security::keychain::serial_test_lock();
        let provider = medical_security::keychain::TestProvider::with_secrets(
            std::collections::HashMap::from([(
                medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT.to_string(),
                [0x43u8; 32],
            )]),
        );
        medical_security::keychain::with_test_provider(provider, || {
            for bad_dest in [&backups_sub, &custom_recordings] {
                let mut installer_called = false;
                let err = install_schedule_inner(
                    &db,
                    &data_dir,
                    2,
                    0,
                    None,
                    None,
                    Some(bad_dest.to_string_lossy().into_owned()),
                    |_cfg| {
                        installer_called = true;
                        Ok((PathBuf::from("/bin/true"), "p.plist".into()))
                    },
                    || {},
                )
                .expect_err("overlapping destination must be rejected by install_schedule_inner");
                assert!(err.to_string().contains("data directory"));
                assert!(!installer_called);
            }
        });
    }

    #[tokio::test]
    async fn p2_23_backup_uninstall_schedule_serializes_with_cohere_settings_lock() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let ran = Arc::new(AtomicBool::new(false));
        let ran_clone = Arc::clone(&ran);

        let guard = medical_stt_providers::models::cohere_settings_lock().await;
        let handle = tokio::spawn(async move {
            uninstall_schedule_with(move || {
                ran_clone.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !ran.load(Ordering::SeqCst),
            "uninstall must block until cohere_settings_lock is released"
        );

        drop(guard);
        let msg = handle
            .await
            .unwrap()
            .expect("uninstall succeeds after lock release");
        assert!(ran.load(Ordering::SeqCst));
        assert!(msg.contains("removed"));
    }

    #[test]
    fn restore_drill_fails_closed_when_newest_snapshot_manifest_or_receipt_is_damaged() {
        let _serial = medical_security::keychain::serial_test_lock();
        let data_dir = tempfile::tempdir().unwrap();
        let store_root = tempfile::tempdir().unwrap();
        let db_key = [0x81u8; 32];
        let wrapping = [0x82u8; 32];

        let build_and_push = |wrap: [u8; 32]| {
            let src = tempfile::tempdir().unwrap();
            let snap_root = tempfile::tempdir().unwrap();
            let db_path = src.path().join("medical.db");
            let rec_dir = src.path().join("recordings");
            std::fs::create_dir_all(&rec_dir).unwrap();
            drop(medical_db::Database::open(&db_path, Some(db_key)).unwrap());
            let lease = medical_db::ownership::try_acquire_exclusive(
                src.path(),
                medical_db::ownership::LeaseMode::AppOwner,
            )
            .unwrap();
            let receipt = medical_backup::snapshot::build_snapshot(
                &medical_backup::snapshot::BuildOptions {
                    db_path,
                    recordings_dir: rec_dir,
                    keystore_path: None,
                    dest_dir: snap_root.path().to_path_buf(),
                    db_key,
                    wrapping_key: wrap,
                    staging: medical_backup::snapshot::StagingMode::PrivateCopy,
                    scope: medical_backup::coverage::BackupScope::Device,
                    staging_root: None,
                    capacity_probe: None,
                    capture_observer: None,
                },
                &lease,
            )
            .unwrap();
            let snap_dir = snap_root.path().join(&receipt.snapshot_id);
            medical_backup::store::push_to_folder(&snap_dir, store_root.path(), None, &wrap)
                .unwrap();
            receipt.snapshot_id
        };

        let make_writable = |p: &std::path::Path| {
            let mut perms = std::fs::metadata(p).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(p, perms).unwrap();
        };

        // 1. Seed older healthy snapshot, then sleep briefly so newer snapshot has strictly greater created_at.
        let older_id = build_and_push(wrapping);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newest_id = build_and_push(wrapping);

        // Corrupt newest snapshot's manifest.json.enc -> drill MUST fail closed (must not drill older_id).
        let newest_manifest = store_root
            .path()
            .join(&newest_id)
            .join(medical_backup::snapshot::MANIFEST_FILE);
        let saved_manifest = std::fs::read(&newest_manifest).unwrap();
        make_writable(&newest_manifest);
        std::fs::write(&newest_manifest, b"corrupted-newest-manifest").unwrap();

        let dest = EffectiveDestination::Folder {
            path: store_root.path().to_string_lossy().into_owned(),
        };
        let err = run_restore_drill_inner(data_dir.path(), &dest, &wrapping)
            .expect_err("drill must fail closed when newest snapshot manifest is corrupted");
        assert!(err.to_string().contains("newest backup"), "{err}");

        // Restore newest manifest, then damage newest receipt.json -> drill MUST fail closed!
        std::fs::write(&newest_manifest, &saved_manifest).unwrap();
        let newest_receipt = store_root
            .path()
            .join(&newest_id)
            .join(medical_backup::snapshot::RECEIPT_FILE);
        let saved_receipt = std::fs::read(&newest_receipt).unwrap();
        make_writable(&newest_receipt);
        std::fs::write(&newest_receipt, b"{broken-receipt").unwrap();

        // Inspection still unlocks older_id so the Restore Wizard isn't locked out.
        let preview =
            medical_backup::restore_flow::inspect_restore_source(store_root.path(), &wrapping)
                .expect("inspect still recovers older healthy snapshot");
        assert_eq!(preview.snapshots.len(), 1);
        assert_eq!(preview.snapshots[0].snapshot_id, older_id);
        assert!(preview.has_unorderable_skipped);

        let receipt_err = run_restore_drill_inner(data_dir.path(), &dest, &wrapping)
            .expect_err("drill must fail closed when a committed receipt is damaged");
        assert!(
            receipt_err.to_string().contains("receipts"),
            "{receipt_err}"
        );

        // Restore newest receipt and corrupt OLDER manifest -> drill MUST succeed on healthy newest_id!
        std::fs::write(&newest_receipt, &saved_receipt).unwrap();
        let older_manifest = store_root
            .path()
            .join(&older_id)
            .join(medical_backup::snapshot::MANIFEST_FILE);
        make_writable(&older_manifest);
        std::fs::write(&older_manifest, b"corrupted-older-manifest").unwrap();

        let drill_ok = run_restore_drill_inner(data_dir.path(), &dest, &wrapping)
            .expect("drill succeeds on healthy newest snapshot even when older snapshot is bad");
        assert!(drill_ok.passed);
        assert_eq!(drill_ok.snapshot_id, newest_id);
    }

    #[test]
    fn install_schedule_refuses_without_wrapping_key_and_escrow_init_writes_before_commit() {
        let _serial = medical_security::keychain::serial_test_lock();
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let db = std::sync::Arc::new(medical_db::Database::open_in_memory().unwrap());
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let dest = base.path().join("dest");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&dest).unwrap();

        medical_security::keychain::with_test_provider(
            medical_security::keychain::TestProvider::empty(),
            || {
                // 1. GUI install_schedule_inner refuses without existing wrapping key and
                //    invokes neither installer nor keychain write.
                let mut installer_called = false;
                let err = install_schedule_inner(
                    &db,
                    &data_dir,
                    3,
                    0,
                    None,
                    None,
                    Some(dest.to_string_lossy().into_owned()),
                    |_cfg| {
                        installer_called = true;
                        Ok((PathBuf::from("/bin/true"), "p.plist".into()))
                    },
                    || {},
                )
                .expect_err("install_schedule_inner must refuse without wrapping key");
                assert!(err.to_string().to_lowercase().contains("recovery"));
                assert!(!installer_called);
                assert_eq!(
                    medical_security::keychain::get_secret(
                        medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT
                    )
                    .unwrap(),
                    None
                );

                // 2. GUI backup_escrow_init refuses overwriting pre-existing recovery artifacts
                //    when keychain is empty and leaves keychain empty.
                let existing_dir = base.path().join("existing-escrow");
                std::fs::create_dir_all(&existing_dir).unwrap();
                let old_sheet = existing_dir.join(escrow::SHEET_FILENAME);
                escrow::write_recovery_sheet(&old_sheet, &[0x99u8; 32]).unwrap();
                let orig_bytes = std::fs::read(&old_sheet).unwrap();

                assert!(
                    rt.block_on(backup_escrow_init(
                        existing_dir.to_string_lossy().into_owned()
                    ))
                    .is_err()
                );
                assert_eq!(std::fs::read(&old_sheet).unwrap(), orig_bytes);
                assert_eq!(
                    medical_security::keychain::get_secret(
                        medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT
                    )
                    .unwrap(),
                    None
                );

                // 3. GUI backup_escrow_init into a clean dir writes both files and commits key.
                let fresh_dir = base.path().join("fresh-escrow");
                std::fs::create_dir_all(&fresh_dir).unwrap();
                let res = rt
                    .block_on(backup_escrow_init(fresh_dir.to_string_lossy().into_owned()))
                    .expect("fresh escrow init succeeds");
                let persisted = medical_security::keychain::get_secret(
                    medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT,
                )
                .unwrap()
                .expect("wrapping key persisted");
                assert_eq!(
                    escrow::read_key_from_sheet(std::path::Path::new(&res.sheet_path)).unwrap(),
                    persisted
                );
                assert_eq!(
                    escrow::read_key_from_usb(std::path::Path::new(&res.usb_path)).unwrap(),
                    persisted
                );
            },
        );
    }

    #[test]
    fn storage_path_sync_preserves_cli_schedules_and_ignores_incomplete_config_without_plist() {
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let missing_plist = base.path().join("no-such.plist");

        // 1. No plist installed: incomplete/legacy SQLite backup configs must NOT
        //    block storage_path saves.
        for bad_cfg in [
            AppConfig {
                backup_target_url: Some("http://insecure.clinic.local:8741".into()),
                ..Default::default()
            },
            AppConfig {
                backup_target_url: Some("https://backup.clinic.local:8443".into()),
                backup_append_token: None,
                ..Default::default()
            },
            AppConfig {
                backup_target_url: Some("https://backup.clinic.local:8443".into()),
                backup_append_token: Some(SecretString("tok".into())),
                backup_dest_path: Some("/Volumes/ClinicUSB".into()),
                ..Default::default()
            },
        ] {
            let reloaded = std::sync::atomic::AtomicBool::new(false);
            let res = sync_plist_for_storage_path_change_with_reload(
                &data_dir,
                &bad_cfg,
                Some(&missing_plist),
                |_| {
                    reloaded.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            )
            .expect("missing plist must return Ok(None) even with broken backup config");
            assert!(res.is_none());
            assert!(!reloaded.load(std::sync::atomic::Ordering::SeqCst));
        }

        // 2. Fresh CLI-installed plist (no --recordings-dir, matching --data-dir,
        //    --dest /Volumes/ClinicUSB) with LocalOnly SQLite config: skipped
        //    completely without touching bytes or calling reload_fn.
        let fresh_plist_path = base.path().join("fresh-cli.plist");
        let fresh_xml = schedule::render_plist(&schedule::ScheduleConfig {
            binary_path: PathBuf::from("/usr/local/bin/ferriscribe-backup"),
            hour: 1,
            minute: 30,
            url: String::new(),
            token: String::new(),
            dest_dir: Some(PathBuf::from("/Volumes/ClinicUSB")),
            data_dir: data_dir.clone(),
            snapshots_dir: data_dir.join("backups"),
            recordings_dir: None,
            log_dir: data_dir.join("logs"),
        });
        std::fs::write(&fresh_plist_path, fresh_xml.as_bytes()).unwrap();
        let fresh_reloaded = std::sync::atomic::AtomicBool::new(false);
        let fresh_res = sync_plist_for_storage_path_change_with_reload(
            &data_dir,
            &AppConfig::default(),
            Some(&fresh_plist_path),
            |_| {
                fresh_reloaded.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("fresh CLI plist skips rewrite cleanly");
        assert!(fresh_res.is_none());
        assert!(!fresh_reloaded.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            std::fs::read_to_string(&fresh_plist_path).unwrap(),
            fresh_xml
        );

        // 3. Legacy CLI-installed folder plist (with --recordings-dir and XML-escaped
        //    --dest under /Volumes) while SQLite is LocalOnly: strips --recordings-dir
        //    while preserving --dest, StartOnMount, and (hour, minute).
        let legacy_folder_plist = base.path().join("legacy-cli-folder.plist");
        let legacy_folder_xml = schedule::render_plist(&schedule::ScheduleConfig {
            binary_path: PathBuf::from("/usr/local/bin/ferriscribe-backup"),
            hour: 3,
            minute: 15,
            url: String::new(),
            token: String::new(),
            dest_dir: Some(PathBuf::from("/Volumes/Dr & Clinic")),
            data_dir: data_dir.clone(),
            snapshots_dir: data_dir.join("backups"),
            recordings_dir: Some(base.path().join("old-recordings")),
            log_dir: data_dir.join("logs"),
        });
        std::fs::write(&legacy_folder_plist, legacy_folder_xml.as_bytes()).unwrap();
        let folder_reloaded = std::sync::atomic::AtomicBool::new(false);
        let folder_res = sync_plist_for_storage_path_change_with_reload(
            &data_dir,
            &AppConfig::default(),
            Some(&legacy_folder_plist),
            |_| {
                folder_reloaded.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        )
        .expect("legacy CLI folder plist refreshes cleanly");
        assert!(folder_res.is_some());
        assert!(folder_reloaded.load(std::sync::atomic::Ordering::SeqCst));
        let updated_folder = std::fs::read_to_string(&legacy_folder_plist).unwrap();
        assert!(!updated_folder.contains("--recordings-dir"));
        assert!(updated_folder.contains("--dest"));
        assert!(updated_folder.contains("/Volumes/Dr &amp; Clinic"));
        assert!(updated_folder.contains("<key>StartOnMount</key>"));
        assert!(updated_folder.contains("<integer>3</integer>"));
        assert!(updated_folder.contains("<integer>15</integer>"));

        // 4. Legacy CLI-installed agent plist (with --recordings-dir, --url, and
        //    FERRISCRIBE_BACKUP_APPEND_TOKEN) while SQLite has incomplete config:
        //    strips --recordings-dir while preserving --url, token, and (hour, minute).
        let legacy_agent_plist = base.path().join("legacy-cli-agent.plist");
        let legacy_agent_xml = schedule::render_plist(&schedule::ScheduleConfig {
            binary_path: PathBuf::from("/usr/local/bin/ferriscribe-backup"),
            hour: 4,
            minute: 20,
            url: "https://backup.clinic.test:8443".into(),
            token: "cli-secret&<1>".into(),
            dest_dir: None,
            data_dir: data_dir.clone(),
            snapshots_dir: data_dir.join("backups"),
            recordings_dir: Some(base.path().join("old-recordings")),
            log_dir: data_dir.join("logs"),
        });
        std::fs::write(&legacy_agent_plist, legacy_agent_xml.as_bytes()).unwrap();
        let incomplete_cfg = AppConfig {
            backup_target_url: Some("http://stale-broken.local".into()),
            ..Default::default()
        };
        let agent_res = sync_plist_for_storage_path_change_with_reload(
            &data_dir,
            &incomplete_cfg,
            Some(&legacy_agent_plist),
            |_| Ok(()),
        )
        .expect("legacy CLI agent plist refreshes cleanly using plist destination fallback");
        assert!(agent_res.is_some());
        let updated_agent = std::fs::read_to_string(&legacy_agent_plist).unwrap();
        assert!(!updated_agent.contains("--recordings-dir"));
        assert!(updated_agent.contains("https://backup.clinic.test:8443"));
        assert!(updated_agent.contains("<key>FERRISCRIBE_BACKUP_APPEND_TOKEN</key>"));
        assert!(updated_agent.contains("cli-secret&amp;&lt;1&gt;"));
        assert!(updated_agent.contains("<integer>4</integer>"));
        assert!(updated_agent.contains("<integer>20</integer>"));
    }

    #[test]
    fn restore_drill_local_only_fails_closed_on_damaged_receipt_or_unreadable_newest_snapshot() {
        let _serial = medical_security::keychain::serial_test_lock();
        let data_dir = tempfile::tempdir().unwrap();
        let backups_dir = data_dir.path().join("backups");
        std::fs::create_dir_all(&backups_dir).unwrap();
        let db_key = [0x91u8; 32];
        let wrapping = [0x92u8; 32];

        let build_local = || {
            let src = tempfile::tempdir().unwrap();
            let db_path = src.path().join("medical.db");
            let rec_dir = src.path().join("recordings");
            std::fs::create_dir_all(&rec_dir).unwrap();
            drop(medical_db::Database::open(&db_path, Some(db_key)).unwrap());
            let lease = medical_db::ownership::try_acquire_exclusive(
                src.path(),
                medical_db::ownership::LeaseMode::AppOwner,
            )
            .unwrap();
            medical_backup::snapshot::build_snapshot(
                &medical_backup::snapshot::BuildOptions {
                    db_path,
                    recordings_dir: rec_dir,
                    keystore_path: None,
                    dest_dir: backups_dir.clone(),
                    db_key,
                    wrapping_key: wrapping,
                    staging: medical_backup::snapshot::StagingMode::PrivateCopy,
                    scope: medical_backup::coverage::BackupScope::Device,
                    staging_root: None,
                    capacity_probe: None,
                    capture_observer: None,
                },
                &lease,
            )
            .unwrap()
        };

        let older_receipt = build_local();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let newest_receipt = build_local();

        // Dot-prefixed staging dirs and symlinks inside backups/ are ignored.
        std::fs::create_dir_all(backups_dir.join(".tmp-in-progress")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            backups_dir.join(&older_receipt.snapshot_id),
            backups_dir.join("symlink-ignored"),
        )
        .unwrap();

        let ok =
            run_restore_drill_inner(data_dir.path(), &EffectiveDestination::LocalOnly, &wrapping)
                .expect("healthy newest local snapshot drills cleanly");
        assert!(ok.passed);
        assert_eq!(ok.snapshot_id, newest_receipt.snapshot_id);

        // 1. Corrupt newest manifest -> MUST fail closed (never drill older).
        let newest_manifest = backups_dir
            .join(&newest_receipt.snapshot_id)
            .join(medical_backup::snapshot::MANIFEST_FILE);
        let saved_newest_manifest = std::fs::read(&newest_manifest).unwrap();
        std::fs::write(&newest_manifest, b"corrupt-local-manifest").unwrap();
        let err_manifest =
            run_restore_drill_inner(data_dir.path(), &EffectiveDestination::LocalOnly, &wrapping)
                .expect_err("corrupt newest local manifest must fail closed");
        assert!(err_manifest.to_string().contains("newest local backup"));
        std::fs::write(&newest_manifest, &saved_newest_manifest).unwrap();

        // 2. Timestamp tie with corrupt manifest -> MUST fail closed.
        let older_receipt_path = backups_dir
            .join(&older_receipt.snapshot_id)
            .join(medical_backup::snapshot::RECEIPT_FILE);
        let saved_older_receipt = std::fs::read(&older_receipt_path).unwrap();
        let older_manifest = backups_dir
            .join(&older_receipt.snapshot_id)
            .join(medical_backup::snapshot::MANIFEST_FILE);
        let saved_older_manifest = std::fs::read(&older_manifest).unwrap();
        let mut tied_older = older_receipt.clone();
        tied_older.created_at = newest_receipt.created_at;
        std::fs::write(
            &older_receipt_path,
            serde_json::to_vec_pretty(&tied_older).unwrap(),
        )
        .unwrap();
        std::fs::write(&older_manifest, b"corrupt-tied-local-manifest").unwrap();
        assert!(
            run_restore_drill_inner(data_dir.path(), &EffectiveDestination::LocalOnly, &wrapping)
                .is_err(),
            "timestamp-tied unreadable local snapshot must fail closed"
        );
        std::fs::write(&older_receipt_path, &saved_older_receipt).unwrap();

        // 3. Corrupt strictly older manifest (strictly older timestamp) -> drill
        //    succeeds on healthy newest snapshot.
        let ok_older_bad =
            run_restore_drill_inner(data_dir.path(), &EffectiveDestination::LocalOnly, &wrapping)
                .expect("corrupt strictly older local snapshot must not block healthy newest");
        assert!(ok_older_bad.passed);
        assert_eq!(ok_older_bad.snapshot_id, newest_receipt.snapshot_id);
        std::fs::write(&older_manifest, &saved_older_manifest).unwrap();

        // 4. Malformed or missing local receipt -> MUST fail closed.
        let newest_receipt_path = backups_dir
            .join(&newest_receipt.snapshot_id)
            .join(medical_backup::snapshot::RECEIPT_FILE);
        let saved_newest_receipt = std::fs::read(&newest_receipt_path).unwrap();
        std::fs::write(&newest_receipt_path, b"{not-json").unwrap();
        let err_receipt =
            run_restore_drill_inner(data_dir.path(), &EffectiveDestination::LocalOnly, &wrapping)
                .expect_err("malformed local receipt must fail closed");
        assert!(
            err_receipt.to_string().contains("receipts"),
            "{err_receipt}"
        );

        std::fs::remove_file(&newest_receipt_path).unwrap();
        let err_missing_receipt =
            run_restore_drill_inner(data_dir.path(), &EffectiveDestination::LocalOnly, &wrapping)
                .expect_err("missing local receipt must fail closed");
        assert!(
            err_missing_receipt.to_string().contains("receipts"),
            "{err_missing_receipt}"
        );
        std::fs::write(&newest_receipt_path, &saved_newest_receipt).unwrap();
    }

    #[test]
    fn install_schedule_blocking_checks_wrapping_key_once_off_async_worker() {
        use std::sync::{Arc, Mutex};

        struct RecordingProvider {
            key: [u8; 32],
            call_threads: Arc<Mutex<Vec<std::thread::ThreadId>>>,
        }

        impl medical_security::keychain::SecretProvider for RecordingProvider {
            fn get_secret(
                &self,
                account: &str,
            ) -> Result<Option<[u8; 32]>, medical_security::keychain::KeychainError> {
                self.call_threads
                    .lock()
                    .unwrap()
                    .push(std::thread::current().id());
                if account == medical_security::keychain::KEYCHAIN_BACKUP_KEY_ACCOUNT {
                    Ok(Some(self.key))
                } else {
                    Ok(None)
                }
            }

            fn set_secret(
                &self,
                _account: &str,
                _key: [u8; 32],
            ) -> Result<(), medical_security::keychain::KeychainError> {
                Ok(())
            }

            fn delete_secret(
                &self,
                _account: &str,
            ) -> Result<(), medical_security::keychain::KeychainError> {
                Ok(())
            }
        }

        let _serial = medical_security::keychain::serial_test_lock();
        let call_threads = Arc::new(Mutex::new(Vec::new()));
        let provider = RecordingProvider {
            key: [0x5Au8; 32],
            call_threads: Arc::clone(&call_threads),
        };
        let db = Arc::new(medical_db::Database::open_in_memory().unwrap());
        #[cfg(unix)]
        let base = tempfile::tempdir_in("/tmp").unwrap();
        #[cfg(not(unix))]
        let base = tempfile::tempdir().unwrap();
        let data_dir = base.path().join("data");
        let dest = base.path().join("dest");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&dest).unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        medical_security::keychain::with_test_provider(provider, || {
            rt.block_on(async {
                let async_worker_tid = std::thread::current().id();

                // Invalid hour fails before any keychain access.
                assert!(
                    install_schedule_blocking(
                        Arc::clone(&db),
                        data_dir.clone(),
                        25,
                        0,
                        None,
                        None,
                        None,
                        |_| Ok((
                            |_cfg: &schedule::ScheduleConfig| {
                                Ok((PathBuf::from("/bin/true"), "p.plist".into()))
                            },
                            || {},
                        )),
                    )
                    .await
                    .is_err()
                );
                assert!(
                    call_threads.lock().unwrap().is_empty(),
                    "invalid schedule time must not touch the keychain"
                );

                // Valid call invokes require_existing_wrapping_key() exactly once,
                // strictly on a blocking-pool thread (never the async worker).
                install_schedule_blocking(
                    Arc::clone(&db),
                    data_dir.clone(),
                    2,
                    30,
                    None,
                    None,
                    Some(dest.to_string_lossy().into_owned()),
                    |_| {
                        Ok((
                            |_cfg: &schedule::ScheduleConfig| {
                                Ok((PathBuf::from("/bin/true"), "p.plist".into()))
                            },
                            || {},
                        ))
                    },
                )
                .await
                .expect("schedule install succeeds");

                let threads = call_threads.lock().unwrap();
                assert_eq!(
                    threads.len(),
                    1,
                    "wrapping key must be checked exactly once (no redundant async-worker check)"
                );
                assert_ne!(
                    threads[0], async_worker_tid,
                    "wrapping key lookup must run on Tokio's blocking pool, not the async worker"
                );
            });
        });
    }
}

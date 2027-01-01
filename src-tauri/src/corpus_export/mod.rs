//! Orchestrates the training-corpus export pipeline.
//!
//! Filters promoted rows → applies redaction (static + per-recording
//! extensions) → writes JSONL + manifest + README atomically with owner-only
//! permissions → records a HIPAA audit-log entry.

pub mod jsonl_writer;
pub mod manifest;
pub mod readme;

use medical_core::types::settings::{AppConfig, SoapTemplate};
use medical_db::Connection;
use medical_db::audit::{AuditRepo, actions};
use medical_db::generations::{Generation, GenerationsRepo};
use medical_db::settings::SettingsRepo;
use medical_processing::document_generator::{
    build_letter_prompt, build_referral_prompt, build_synopsis_prompt,
};
use medical_processing::peer_discussion::{
    PeerDiscussionPromptConfig, build_peer_discussion_prompt,
};
use medical_processing::soap_generator::{SoapPromptConfig, build_soap_prompt};
use medical_processing::specialty::{DocType, LoadedPack, PackSource, discover_packs};
use medical_security::phi_redactor::datetime::build_datetime_extension;
use medical_security::phi_redactor::names::{
    build_patient_names_extension, build_patient_names_extension_aggressive,
    contains_ambiguous_bare_surname,
};
use medical_security::phi_redactor::{Extension, PhiRedactor, build_aggressive_extensions};
use serde::Serialize;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Cap on the number of exported recording UUIDs listed inline in the
/// `audit_log.details` field so large corpus exports keep bounded audit rows.
const MAX_AUDIT_RECORDING_IDS: usize = 50;

pub struct ExportOptions {
    pub output_dir: PathBuf,            // user-chosen
    pub data_dir: Option<PathBuf>,      // app data dir for user specialty packs
    pub base_model_filter: Vec<String>, // empty = all
    pub redaction_strictness: RedactionStrictness,
    pub ferri_scribe_version: String,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactionStrictness {
    Standard,
    Aggressive,
}

impl RedactionStrictness {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            RedactionStrictness::Standard => "standard",
            RedactionStrictness::Aggressive => "aggressive",
        }
    }

    fn rules_applied(self) -> Vec<String> {
        let mut rules: Vec<String> = vec![
            "SSN".into(),
            "PHN".into(),
            "SIN".into(),
            "PHONE".into(),
            "EMAIL".into(),
            "DOB".into(),
            "MRN".into(),
            "ADDRESS".into(),
            "ZIP".into(),
            "POSTAL".into(),
            "PT_NAME".into(),
            "DATE".into(),
        ];
        if self == RedactionStrictness::Aggressive {
            rules.push("FACILITY".into());
            rules.push("LOCATION".into());
            rules.push("PROVIDER".into());
        }
        rules
    }
}

pub struct ExportResult {
    pub corpus_dir: PathBuf,
    pub pairs_written: u32,
    pub warnings: Vec<manifest::Warning>,
}

/// RAII guard that removes a sibling temporary file unless disarmed after a
/// successful atomic rename.
struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Atomically write a file with owner-only permissions (`0o600` on Unix):
/// 1. Creates a sibling temp file with `create_new(true)` and a random UUID
///    suffix (immune to symlink / pre-creation races).
/// 2. Invokes `write_fn` to write contents.
/// 3. Flushes and calls `sync_all()` (`fsync`), then closes the handle.
/// 4. Atomically `rename`s the temp file onto `dest`.
///
/// Any failure or panic before `rename` succeeds removes the temp file via RAII.
pub(crate) fn write_file_atomic<F, T>(dest: &Path, write_fn: F) -> std::io::Result<T>
where
    F: FnOnce(&mut std::fs::File) -> std::io::Result<T>,
{
    match std::fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination path must not be a symlink",
            ));
        }
        Ok(meta) if meta.is_dir() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "destination path is a directory",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let parent = dest.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination path has no parent directory",
        )
    })?;
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("export");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }

    let file = open_opts.open(&tmp_path)?;
    let mut guard = TempFileGuard::new(tmp_path.clone());

    // Move `file` into an inner scope so the OS handle is always closed BEFORE
    // `std::fs::rename` (required on Windows) and BEFORE `guard` drops on any
    // error or panic unwind.
    let out = {
        let mut file = file;
        let res = write_fn(&mut file)?;
        file.flush()?;
        file.sync_all()?;
        res
    };

    std::fs::rename(&tmp_path, dest)?;
    guard.disarm();
    Ok(out)
}

/// Create the timestamped leaf export directory with owner-only `0o700`
/// permissions on Unix without altering permissions on the existing parent
/// directory (which may be `~/Documents`, `~/Desktop`, etc.).
fn create_corpus_dir(parent: &Path) -> Result<PathBuf, String> {
    if !parent.exists() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir parent: {e}"))?;
    }

    let timestamp = chrono::Utc::now().format("%Y-%m-%d-%H%M%S").to_string();
    let base_candidate = parent.join(format!("training-corpus-{timestamp}"));

    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }

    match builder.create(&base_candidate) {
        Ok(()) => Ok(base_candidate),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let short_id = uuid::Uuid::new_v4().simple().to_string();
            let unique_candidate =
                parent.join(format!("training-corpus-{timestamp}-{}", &short_id[..8]));
            builder
                .create(&unique_candidate)
                .map_err(|err| format!("mkdir: {err}"))?;
            Ok(unique_candidate)
        }
        Err(e) => Err(format!("mkdir: {e}")),
    }
}

/// Run the full export pipeline. Synchronous (caller should
/// `spawn_blocking` on this).
pub fn export(conn: &Connection, opts: ExportOptions) -> Result<ExportResult, String> {
    // 1. Create the timestamped output directory with owner-only perms (0700 on Unix).
    let corpus_dir = create_corpus_dir(&opts.output_dir)?;

    // 2. Pull all promoted rows with final_text NOT NULL, applying
    //    the base-model filter if any.
    let promoted: Vec<Generation> = fetch_promoted(conn, &opts.base_model_filter)?;

    // 3. Load AppConfig and any selected specialty pack ONCE so every exported
    //    row carries the real clinical system prompt (never a literal template
    //    identifier like "soap").
    let mut config = SettingsRepo::load_config(conn).unwrap_or_default();
    config.migrate();
    let selected_pack = load_selected_specialty_pack(&config, opts.data_dir.as_deref());

    // 4. Build per-recording redaction extensions:
    //    all distinct patient names (recordings.patient_name +
    //    recordings.metadata.patient_context.patient_name +
    //    generations.input_context_json) + the static datetime extension
    //    (+ aggressive provider/facility/location extensions when Aggressive).
    let datetime_ext = build_datetime_extension();
    let is_aggressive = opts.redaction_strictness == RedactionStrictness::Aggressive;
    let aggressive_exts: Vec<Extension> = if is_aggressive {
        build_aggressive_extensions()
    } else {
        Vec::new()
    };
    // Static + non-patient-name extensions for scrubbing raw user-supplied custom
    // prompts and user specialty pack bodies BEFORE SAFETY_BLOCK & placeholder
    // assembly (never runs per-recording bare-surname checks over compiled-in
    // prompt text).
    let mut system_extensions: Vec<Extension> = Vec::with_capacity(1 + aggressive_exts.len());
    system_extensions.push(datetime_ext.clone());
    if is_aggressive {
        system_extensions.extend(aggressive_exts.iter().cloned());
    }
    let mut warnings: Vec<manifest::Warning> = Vec::new();
    let mut training_records: Vec<jsonl_writer::TrainingRecord> = Vec::new();
    let mut exported_recording_ids: Vec<uuid::Uuid> = Vec::new();
    let mut seen_recording_ids: HashSet<uuid::Uuid> = HashSet::new();
    let mut input_tokens_est: u64 = 0;
    let mut output_tokens_est: u64 = 0;

    for (idx, row) in promoted.iter().enumerate() {
        let patient_names =
            lookup_patient_names(conn, &row.recording_id, row.input_context_json.as_deref());
        let mut extensions: Vec<Extension> = Vec::new();
        let pt_ext = if is_aggressive {
            build_patient_names_extension_aggressive(&patient_names)
        } else {
            build_patient_names_extension(&patient_names)
        };
        if let Some(ext) = pt_ext {
            extensions.push(ext);
        }
        extensions.push(datetime_ext.clone()); // Extension derives Clone
        if is_aggressive {
            extensions.extend(aggressive_exts.iter().cloned());
        }

        let (system_prompt, system_has_residual_phi) =
            resolve_system_prompt(row, &config, selected_pack.as_ref(), &system_extensions);

        let user_input = format_user_input(row);
        let final_text_raw = row.final_text.as_deref().unwrap_or("");
        let redacted_user = PhiRedactor::redact_with(&user_input, &extensions);
        let redacted_final = PhiRedactor::redact_with(final_text_raw, &extensions);

        // If any known patient name for this recording has an ambiguous
        // common-word surname (excluded from blind bare-surname regex to avoid
        // corrupting clinical terms) and that surname token still appears in
        // the redacted output, exclude the row for manual review rather than
        // treating the same-pattern residual check as proof of de-identification (#29).
        let ambiguous_surname_residual = patient_names.iter().any(|name| {
            contains_ambiguous_bare_surname(name, &redacted_user)
                || contains_ambiguous_bare_surname(name, &redacted_final)
        });

        if ambiguous_surname_residual {
            warnings.push(manifest::Warning {
                row_index: idx as u32,
                reason: "ambiguous patient surname requires manual review; row excluded"
                    .to_string(),
            });
            continue;
        }

        if PhiRedactor::contains_phi_with(&redacted_user, &extensions)
            || PhiRedactor::contains_phi_with(&redacted_final, &extensions)
            || system_has_residual_phi
        {
            // A row the redactor could not fully clean must never reach
            // the exported corpus — record it and skip it.
            warnings.push(manifest::Warning {
                row_index: idx as u32,
                reason: "residual PHI detected after redaction; row excluded".to_string(),
            });
            continue;
        }

        input_tokens_est +=
            manifest::estimate_tokens(&system_prompt) + manifest::estimate_tokens(&redacted_user);
        output_tokens_est += manifest::estimate_tokens(&redacted_final);

        if seen_recording_ids.insert(row.recording_id) {
            exported_recording_ids.push(row.recording_id);
        }

        training_records.push(jsonl_writer::TrainingRecord {
            system: system_prompt,
            user: redacted_user,
            assistant: redacted_final,
        });
    }

    // 5. Write JSONL atomically with 0600 permissions.
    let jsonl_path = corpus_dir.join("train.jsonl");
    let pairs = write_file_atomic(&jsonl_path, |file| {
        let mut writer = std::io::BufWriter::new(file);
        let n = jsonl_writer::write_jsonl(&mut writer, training_records)?;
        writer.flush()?;
        Ok(n)
    })
    .map_err(|e| format!("write train.jsonl: {e}"))?;

    // 6. Manifest (atomic 0600 via write_manifest).
    let strictness_str = opts.redaction_strictness.as_str();
    let m = manifest::Manifest {
        schema_version: 1,
        exported_at: chrono::Utc::now().to_rfc3339(),
        ferri_scribe_version: opts.ferri_scribe_version.clone(),
        corpus_size: manifest::CorpusSize {
            pairs: pairs as u32,
            input_tokens_est,
            output_tokens_est,
        },
        base_model_filter: opts.base_model_filter.clone(),
        prompt_template_filter: vec![], // v1: not filtered separately
        redaction_strictness: strictness_str.to_string(),
        redaction_rules_applied: opts.redaction_strictness.rules_applied(),
        warnings: warnings.clone(),
    };
    manifest::write_manifest(&m, &corpus_dir.join("manifest.json"))
        .map_err(|e| format!("write manifest: {e}"))?;

    // 7. README (atomic 0600).
    let readme_text = readme::render_readme(
        pairs as u32,
        &opts.base_model_filter,
        &opts.ferri_scribe_version,
        opts.redaction_strictness,
    );
    write_file_atomic(&corpus_dir.join("README.md"), |file| {
        file.write_all(readme_text.as_bytes())
    })
    .map_err(|e| format!("write readme: {e}"))?;

    // 8. HIPAA export audit entry (PHI-free: counts, strictness, recording UUIDs only).
    record_corpus_export_audit(
        conn,
        pairs,
        warnings.len(),
        strictness_str,
        &exported_recording_ids,
    );

    tracing::info!(
        pairs = pairs,
        warnings = warnings.len(),
        strictness = strictness_str,
        recordings = exported_recording_ids.len(),
        "corpus export complete"
    );

    Ok(ExportResult {
        corpus_dir,
        pairs_written: pairs as u32,
        warnings,
    })
}

fn record_corpus_export_audit(
    conn: &Connection,
    pairs: usize,
    warning_count: usize,
    strictness: &str,
    exported_recording_ids: &[uuid::Uuid],
) {
    let ids_summary = if exported_recording_ids.is_empty() {
        "none".to_string()
    } else {
        let mut parts: Vec<String> = exported_recording_ids
            .iter()
            .take(MAX_AUDIT_RECORDING_IDS)
            .map(|id| id.to_string())
            .collect();
        if exported_recording_ids.len() > MAX_AUDIT_RECORDING_IDS {
            parts.push(format!(
                "+{}_more",
                exported_recording_ids.len() - MAX_AUDIT_RECORDING_IDS
            ));
        }
        parts.join(",")
    };

    let details = format!(
        "format=training_corpus_jsonl;pairs={pairs};warnings={warning_count};strictness={strictness};recording_count={};recording_ids={ids_summary}",
        exported_recording_ids.len()
    );

    if let Err(e) = AuditRepo::append(
        conn,
        actions::EXPORT_RUN,
        "user",
        "training_corpus/export",
        Some(&details),
    ) {
        tracing::warn!(
            error_kind = crate::phi_safe_log::db_error_kind(&e),
            sqlite_extended_code = crate::phi_safe_log::db_error_sqlite_code(&e),
            "failed to append training corpus export audit entry"
        );
    }
}

fn fetch_promoted(conn: &Connection, model_filter: &[String]) -> Result<Vec<Generation>, String> {
    // Page all promoted rows; v1 expects at most a few thousand so
    // a single paginated loop with limit 200 is sufficient.
    let mut all: Vec<Generation> = Vec::new();
    let mut offset: u32 = 0;
    loop {
        let (page, _total) = GenerationsRepo::list_by_status(conn, "promoted", 200, offset)
            .map_err(|e| format!("list_by_status: {e}"))?;
        if page.is_empty() {
            break;
        }
        let n = page.len() as u32;
        all.extend(page);
        offset += n;
    }
    // Filter to final_text IS NOT NULL and (optionally) by model.
    let filtered: Vec<Generation> = all
        .into_iter()
        .filter(|g| g.final_text.is_some())
        .filter(|g| model_filter.is_empty() || model_filter.iter().any(|m| m == &g.ai_model))
        .collect();
    Ok(filtered)
}

fn push_unique_name(out: &mut Vec<String>, candidate: Option<&str>) {
    let Some(trimmed) = candidate.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if !out
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        out.push(trimmed.to_string());
    }
}

fn extract_patient_names_from_json(json_str: &str, out: &mut Vec<String>) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) else {
        return;
    };
    if let Some(pc) = val.get("patient_context").and_then(|v| v.as_object()) {
        push_unique_name(out, pc.get("patient_name").and_then(|v| v.as_str()));
        push_unique_name(out, pc.get("name").and_then(|v| v.as_str()));
    }
    push_unique_name(out, val.get("patient_name").and_then(|v| v.as_str()));
}

/// Collect all distinct non-empty patient names for a recording from:
/// 1. `recordings.patient_name` column,
/// 2. `recordings.metadata` JSON (`patient_context.patient_name`, `patient_context.name`,
///    and top-level `patient_name`), and
/// 3. `generations.input_context_json` (`patient_context.patient_name`, etc.),
///    which may carry a name snapshot captured at generation time even if the
///    recording's metadata was later cleared or updated.
///
/// Deduplicated case-insensitively and sorted longest-first so multi-word
/// variants match before shorter subsets.
fn lookup_patient_names(
    conn: &Connection,
    recording_id: &uuid::Uuid,
    input_context_json: Option<&str>,
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();

    if let Ok((col_name, metadata_json)) = conn.query_row(
        "SELECT patient_name, metadata FROM recordings WHERE id = ?",
        [recording_id.to_string()],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        },
    ) {
        push_unique_name(&mut names, col_name.as_deref());
        if let Some(meta) = metadata_json.as_deref() {
            extract_patient_names_from_json(meta, &mut names);
        }
    }

    if let Some(ctx_json) = input_context_json {
        extract_patient_names_from_json(ctx_json, &mut names);
    }

    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names
}

fn load_selected_specialty_pack(config: &AppConfig, data_dir: Option<&Path>) -> Option<LoadedPack> {
    let specialty_id = config
        .specialty
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let user_packs_dir = data_dir.map(|d| d.join("specialties"));
    let (packs, _) = discover_packs(user_packs_dir.as_deref());
    let found = packs.into_iter().find(|p| p.id() == specialty_id);
    if found.is_none() {
        tracing::warn!(
            pack_id = %specialty_id,
            "selected specialty pack did not resolve during corpus export; using built-in prompt"
        );
    }
    found
}

fn parse_soap_template_name(raw: Option<&str>, fallback: &SoapTemplate) -> SoapTemplate {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("follow_up" | "followup" | "follow-up") => SoapTemplate::FollowUp,
        Some("new_patient" | "newpatient" | "new-patient") => SoapTemplate::NewPatient,
        Some("telehealth") => SoapTemplate::Telehealth,
        Some("emergency") => SoapTemplate::Emergency,
        Some("pediatric") => SoapTemplate::Pediatric,
        Some("geriatric") => SoapTemplate::Geriatric,
        _ => fallback.clone(),
    }
}

/// Scrub ONLY a raw user-supplied prompt body (custom prompt or user specialty
/// pack artifact) using static + non-patient-name extensions BEFORE `SAFETY_BLOCK`
/// and built-in placeholders (`{icd_label}`, `{template_guidance}`, etc.) are
/// assembled, returning `(scrubbed_body, has_residual_phi)`.
fn scrub_user_prompt_body(raw_body: &str, system_extensions: &[Extension]) -> (String, bool) {
    let scrubbed = PhiRedactor::redact_with(raw_body, system_extensions);
    let has_residual_phi = PhiRedactor::contains_phi_with(&scrubbed, system_extensions);
    (scrubbed, has_residual_phi)
}

/// Resolve the actual clinical system prompt for a generation row, mirroring
/// FerriScribe's generation precedence:
///   user `custom_*_prompt` > selected specialty pack > compiled-in default.
///
/// Any user-supplied custom prompt or user-installed specialty pack body is
/// scrubbed via [`PhiRedactor::redact_with`] with `system_extensions` (static +
/// non-patient-name extensions) BEFORE `SAFETY_BLOCK` and built-in placeholders
/// are assembled, so compiled-in prompt text is never corrupted or subjected to
/// per-recording bare-surname checks.
///
/// Returns `(assembled_system_prompt, user_body_has_residual_phi)`.
fn resolve_system_prompt(
    row: &Generation,
    config: &AppConfig,
    selected_pack: Option<&LoadedPack>,
    system_extensions: &[Extension],
) -> (String, bool) {
    let scrub_inputs =
        |raw_custom: Option<&str>, doc: DocType| -> (Option<String>, Option<String>, bool) {
            if let Some(custom) = raw_custom.filter(|s| !s.trim().is_empty()) {
                let (scrubbed, residual) = scrub_user_prompt_body(custom, system_extensions);
                return (Some(scrubbed), None, residual);
            }
            match selected_pack.and_then(|p| p.artifacts.get(&doc).map(|body| (body, p.source))) {
                Some((body, PackSource::User)) => {
                    let (scrubbed, residual) = scrub_user_prompt_body(body, system_extensions);
                    (None, Some(scrubbed), residual)
                }
                Some((body, PackSource::Bundled)) => (None, Some(body.clone()), false),
                None => (None, None, false),
            }
        };

    match row.output_type.as_str() {
        "referral" => {
            let (custom, specialty, residual) =
                scrub_inputs(config.custom_referral_prompt.as_deref(), DocType::Referral);
            let (system, _) = build_referral_prompt(
                "",
                "specialist",
                "routine",
                custom.as_deref(),
                specialty.as_deref(),
                None,
            );
            (system, residual)
        }
        "letter" => {
            let (custom, specialty, residual) =
                scrub_inputs(config.custom_letter_prompt.as_deref(), DocType::Letter);
            let (system, _) = build_letter_prompt(
                "",
                "follow-up",
                None,
                custom.as_deref(),
                specialty.as_deref(),
                None,
            );
            (system, residual)
        }
        "synopsis" => {
            let (custom, specialty, residual) =
                scrub_inputs(config.custom_synopsis_prompt.as_deref(), DocType::Synopsis);
            let (system, _) =
                build_synopsis_prompt("", custom.as_deref(), specialty.as_deref(), None);
            (system, residual)
        }
        "peer_discussion" => {
            let (custom, specialty, residual) = scrub_inputs(
                config.custom_peer_discussion_prompt.as_deref(),
                DocType::PeerDiscussion,
            );
            let prompt = build_peer_discussion_prompt(&PeerDiscussionPromptConfig {
                physician_name: "Consultant".to_string(),
                specialty: "relevant".to_string(),
                reason: "clinical consultation".to_string(),
                custom_prompt: custom,
                specialty_prompt: specialty,
            });
            (prompt, residual)
        }
        // "soap" (and any unrecognized legacy output_type)
        _ => {
            let template = parse_soap_template_name(
                row.prompt_template_name.as_deref(),
                &config.soap_template,
            );
            let (custom, specialty, residual) =
                scrub_inputs(config.custom_soap_prompt.as_deref(), DocType::Soap);
            let prompt = build_soap_prompt(&SoapPromptConfig {
                template,
                icd_version: config.icd_version.clone(),
                custom_prompt: custom,
                specialty_prompt: specialty,
                icd_candidates: Vec::new(),
            });
            (prompt, residual)
        }
    }
}

fn format_user_input(row: &Generation) -> String {
    // For v1: concatenate transcript + context_json. The fine-tune
    // sees the same input shape as the SOAP generation pipeline.
    let mut s = row.input_transcript.clone();
    if let Some(ctx) = &row.input_context_json
        && !ctx.trim().is_empty()
        && ctx != "null"
    {
        s.push_str("\n\n[Context]\n");
        s.push_str(ctx);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::Database;
    use medical_db::generations::GenerationInsert;
    use medical_db::recordings::RecordingsRepo;

    fn safe_temp_dir() -> tempfile::TempDir {
        #[cfg(unix)]
        {
            tempfile::tempdir_in("/tmp").unwrap()
        }
        #[cfg(not(unix))]
        {
            tempfile::tempdir().unwrap()
        }
    }

    fn default_opts(output_dir: PathBuf) -> ExportOptions {
        ExportOptions {
            output_dir,
            data_dir: None,
            base_model_filter: vec![],
            redaction_strictness: RedactionStrictness::Standard,
            ferri_scribe_version: "0.78.0".to_string(),
        }
    }

    fn seed_promoted_recording(
        conn: &Connection,
        col_patient_name: Option<&str>,
        metadata: serde_json::Value,
        prompt_template_name: Option<&str>,
        transcript: &str,
        input_context_json: Option<&str>,
        final_text: &str,
    ) -> uuid::Uuid {
        let mut rec = Recording::new("visit.wav", PathBuf::from("visit.wav"));
        rec.patient_name = col_patient_name.map(str::to_string);
        rec.metadata = metadata;
        RecordingsRepo::insert(conn, &rec).unwrap();

        let generation = GenerationsRepo::record_generation(
            conn,
            GenerationInsert {
                recording_id: rec.id,
                output_type: "soap",
                ai_provider: "ollama",
                ai_model: "qwen3:8b",
                prompt_template_name,
                input_transcript: transcript,
                input_context_json,
                draft_text: "Initial draft.",
            },
        )
        .unwrap();
        GenerationsRepo::update_final_text(conn, rec.id, "soap", final_text).unwrap();
        GenerationsRepo::set_corpus_status(conn, generation.id, "promoted").unwrap();
        rec.id
    }

    #[test]
    fn redacts_patient_name_stored_only_in_metadata_patient_context_and_differing_column_name() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        // Row 1: recordings.patient_name is NULL; name lives ONLY in metadata.patient_context.patient_name.
        seed_promoted_recording(
            &conn,
            None,
            serde_json::json!({
                "patient_context": {
                    "patient_name": "Octavia Vance-Sterling"
                }
            }),
            Some("follow_up"),
            "Octavia Vance-Sterling presents with persistent migraine. Mrs. Vance-Sterling takes sumatriptan.",
            None,
            "Subjective: Octavia Vance-Sterling reports headaches. Plan: continue sumatriptan for Octavia.",
        );

        // Row 2: recordings.patient_name ("Jane Smith") differs from
        // metadata.patient_context.patient_name ("Jane Marie Pemberton") AND
        // input_context_json carries another variant ("Pemberton, Jane").
        seed_promoted_recording(
            &conn,
            Some("Jane Smith"),
            serde_json::json!({
                "patient_context": {
                    "patient_name": "Jane Marie Pemberton"
                }
            }),
            Some("new_patient"),
            "Jane Marie Pemberton (formerly Jane Smith) presents for annual exam.",
            Some(r#"{"context":null,"patient_context":{"patient_name":"Pemberton, Jane"}}"#),
            "Assessment: Healthy adult. Discussed screening with Mrs. Smith and Pemberton.",
        );

        // Row 3: patient name ONLY in metadata.patient_context.patient_name with an
        // ambiguous common-word surname ("Pain") — MUST trigger exclusion warning.
        seed_promoted_recording(
            &conn,
            None,
            serde_json::json!({
                "patient_context": {
                    "patient_name": "Avery Pain"
                }
            }),
            None,
            "Patient reports worsening lower back Pain after gardening.",
            None,
            "Assessment: Lumbar Pain; start NSAIDs.",
        );

        let result = export(&conn, default_opts(out_dir.path().to_path_buf())).unwrap();
        assert_eq!(result.pairs_written, 2);
        assert_eq!(result.warnings.len(), 1);
        assert!(
            result.warnings[0]
                .reason
                .contains("ambiguous patient surname")
        );

        let jsonl = std::fs::read_to_string(result.corpus_dir.join("train.jsonl")).unwrap();
        for forbidden in [
            "Octavia",
            "Vance-Sterling",
            "Vance",
            "Sterling",
            "Jane",
            "Marie",
            "Pemberton",
            "Smith",
            "Avery",
        ] {
            assert!(
                !jsonl.contains(forbidden),
                "leaked patient name token {forbidden:?} in train.jsonl"
            );
        }
        assert!(jsonl.contains("sumatriptan"));
        assert!(jsonl.contains("[PT_NAME]"));
    }

    #[test]
    fn records_hipaa_export_audit_entry_with_phi_free_details() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        let rec_id = seed_promoted_recording(
            &conn,
            Some("Zebulon Quicksilver"),
            serde_json::json!({}),
            Some("follow_up"),
            "Zebulon Quicksilver has essential hypertension.",
            None,
            "Assessment: Essential hypertension controlled on lisinopril.",
        );

        let mut opts = default_opts(out_dir.path().to_path_buf());
        opts.redaction_strictness = RedactionStrictness::Aggressive;
        let result = export(&conn, opts).unwrap();
        assert_eq!(result.pairs_written, 1);

        let entries = AuditRepo::list_recent(&conn, 10).unwrap();
        let export_entry = entries
            .iter()
            .find(|e| e.action == actions::EXPORT_RUN)
            .expect("EXPORT_RUN audit entry must be recorded");
        assert_eq!(export_entry.actor, "user");
        assert_eq!(export_entry.resource, "training_corpus/export");

        let details = export_entry
            .details
            .as_deref()
            .expect("export audit details present");
        assert!(
            details.contains("format=training_corpus_jsonl"),
            "{details}"
        );
        assert!(details.contains("pairs=1"), "{details}");
        assert!(details.contains("warnings=0"), "{details}");
        assert!(details.contains("strictness=aggressive"), "{details}");
        assert!(details.contains("recording_count=1"), "{details}");
        assert!(details.contains(&rec_id.to_string()), "{details}");

        // Audit log must NEVER contain PHI or filesystem paths.
        for forbidden in [
            "Zebulon",
            "Quicksilver",
            "hypertension",
            "lisinopril",
            "training-corpus-",
            out_dir.path().to_string_lossy().as_ref(),
        ] {
            assert!(
                !details.contains(forbidden),
                "audit details must not contain {forbidden:?}: {details}"
            );
        }
    }

    #[test]
    fn exported_jsonl_system_message_uses_real_clinical_system_prompt_not_literal_soap() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        // Even when prompt_template_name is legacy literal "soap" or "telehealth",
        // the exported system message must be the full clinical system prompt.
        seed_promoted_recording(
            &conn,
            None,
            serde_json::json!({}),
            Some("soap"),
            "Patient reports mild seasonal allergies.",
            None,
            "Assessment: Allergic rhinitis. Plan: cetirizine daily.",
        );
        seed_promoted_recording(
            &conn,
            None,
            serde_json::json!({}),
            Some("telehealth"),
            "Video visit for acne follow-up.",
            None,
            "Assessment: Acne vulgaris improving on topical retinoid.",
        );

        let result = export(&conn, default_opts(out_dir.path().to_path_buf())).unwrap();
        assert_eq!(result.pairs_written, 2);

        let jsonl = std::fs::read_to_string(result.corpus_dir.join("train.jsonl")).unwrap();
        let records: Vec<serde_json::Value> = jsonl
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(records.len(), 2);

        let mut saw_telehealth_guidance = false;
        for rec in &records {
            let system = rec["messages"][0]["content"]
                .as_str()
                .expect("system content");
            assert_ne!(system, "soap", "system prompt must not be literal 'soap'");
            assert_ne!(
                system, "telehealth",
                "system prompt must not be bare template name"
            );
            assert!(
                system.lines().count() > 20,
                "expected full multi-line clinical system prompt, got {} lines",
                system.lines().count()
            );
            assert!(
                system.contains("SOAP note") && system.contains("SAFETY RULES"),
                "expected assembled SOAP system prompt with safety block"
            );
            // Placeholders must all be resolved.
            assert!(!system.contains("{template_guidance}"));
            assert!(!system.contains("{icd_label}"));
            assert!(!system.contains("{icd_instruction}"));
            assert!(!system.contains("{icd_candidates}"));

            if system.contains("limitations of remote examination") {
                saw_telehealth_guidance = true;
            }
        }
        assert!(
            saw_telehealth_guidance,
            "telehealth template row should resolve telehealth-specific guidance"
        );
    }

    #[test]
    fn custom_system_prompt_is_redacted_before_export() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        let mut cfg = AppConfig::default();
        cfg.custom_soap_prompt = Some(
            "You are a scribe at 123 Main Street. Call 604-555-0199 or email clinic@example.test. Write a SOAP note."
                .to_string(),
        );
        SettingsRepo::save_config(&conn, &cfg).unwrap();

        seed_promoted_recording(
            &conn,
            Some("Zebulon Quicksilver"),
            serde_json::json!({}),
            Some("follow_up"),
            "Zebulon Quicksilver presents with dry cough.",
            None,
            "Assessment: Post-viral cough.",
        );

        let result = export(&conn, default_opts(out_dir.path().to_path_buf())).unwrap();
        assert_eq!(result.pairs_written, 1);

        let jsonl = std::fs::read_to_string(result.corpus_dir.join("train.jsonl")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        let system = parsed["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("Write a SOAP note."));
        assert!(system.contains("[ADDRESS]"));
        assert!(system.contains("[PHONE]"));
        assert!(system.contains("[EMAIL]"));
        assert!(!system.contains("123 Main Street"));
        assert!(!system.contains("604-555-0199"));
        assert!(!system.contains("clinic@example.test"));
    }

    #[test]
    fn specialty_pack_system_prompt_is_used_when_configured() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        let mut cfg = AppConfig::default();
        cfg.specialty = Some("psychiatry".to_string());
        SettingsRepo::save_config(&conn, &cfg).unwrap();

        seed_promoted_recording(
            &conn,
            None,
            serde_json::json!({}),
            Some("follow_up"),
            "Patient reports improved sleep on sertraline.",
            None,
            "Assessment: Major depressive disorder improving.",
        );

        let result = export(&conn, default_opts(out_dir.path().to_path_buf())).unwrap();
        assert_eq!(result.pairs_written, 1);

        let jsonl = std::fs::read_to_string(result.corpus_dir.join("train.jsonl")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        let system = parsed["messages"][0]["content"].as_str().unwrap();
        assert!(
            system.starts_with("You are a psychiatrist"),
            "expected psychiatry specialty pack prompt"
        );
        assert!(system.contains("SAFETY RULES"));
    }

    #[cfg(unix)]
    #[test]
    fn exported_files_have_0600_permissions_dir_has_0700_and_no_temp_leftovers() {
        use std::os::unix::fs::PermissionsExt;

        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        // Record original parent directory permissions — export must NOT chmod
        // an existing user-chosen parent directory.
        let parent_mode_before = std::fs::metadata(out_dir.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;

        seed_promoted_recording(
            &conn,
            None,
            serde_json::json!({}),
            Some("follow_up"),
            "Patient reports seasonal rhinorrhea.",
            None,
            "Assessment: Allergic rhinitis.",
        );

        let result = export(&conn, default_opts(out_dir.path().to_path_buf())).unwrap();
        assert_eq!(result.pairs_written, 1);

        let parent_mode_after = std::fs::metadata(out_dir.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            parent_mode_before, parent_mode_after,
            "existing user parent dir permissions must not be modified"
        );

        let corpus_dir_mode = std::fs::metadata(&result.corpus_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            corpus_dir_mode, 0o700,
            "newly created corpus directory must be 0700, got {:o}",
            corpus_dir_mode
        );

        for name in ["train.jsonl", "manifest.json", "README.md"] {
            let path = result.corpus_dir.join(name);
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "{name} must have owner-only 0600 permissions, got {:o}",
                mode
            );
        }

        // Verify no leftover .tmp files exist in the corpus directory.
        let leftovers: Vec<_> = std::fs::read_dir(&result.corpus_dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover temp files found: {leftovers:?}"
        );
    }

    #[test]
    fn write_file_atomic_cleans_up_temp_file_on_write_error() {
        let dir = safe_temp_dir();
        let dest = dir.path().join("train.jsonl");

        let err = write_file_atomic(&dest, |file| -> std::io::Result<()> {
            file.write_all(b"partial line")?;
            Err(std::io::Error::other("simulated disk failure"))
        });
        assert!(err.is_err());
        assert!(
            !dest.exists(),
            "destination file must not exist after failed atomic write"
        );

        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            entries.is_empty(),
            "temp file must be cleaned up on error, found: {entries:?}"
        );
    }

    #[test]
    fn standard_and_aggressive_both_redact_bc_phn_and_canadian_sin() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        seed_promoted_recording(
            &conn,
            Some("Zebulon Quicksilver"),
            serde_json::json!({}),
            Some("follow_up"),
            "Zebulon Quicksilver (PHN: 9698 658 215, bare 9123456780, SIN: 721-543-890, bare 130-692-544) presents for diabetes follow-up. BP 128/78.",
            Some(r#"{"context":"CareCard 9698-658-215; Social Insurance Number: 130 692 544"}"#),
            "Assessment: Type 2 diabetes mellitus. Continue Metformin 500 mg PO BID. PHN 9698 658 215 and SIN 721-543-890 verified.",
        );

        for strictness in [
            RedactionStrictness::Standard,
            RedactionStrictness::Aggressive,
        ] {
            let out_dir = safe_temp_dir();
            let mut opts = default_opts(out_dir.path().to_path_buf());
            opts.redaction_strictness = strictness;
            let result = export(&conn, opts).unwrap();

            assert_eq!(result.pairs_written, 1, "strictness={strictness:?}");
            assert!(
                result.warnings.is_empty(),
                "unexpected warnings in {strictness:?}: {:?}",
                result
                    .warnings
                    .iter()
                    .map(|w| &w.reason)
                    .collect::<Vec<_>>()
            );

            let jsonl = std::fs::read_to_string(result.corpus_dir.join("train.jsonl")).unwrap();
            let manifest_str =
                std::fs::read_to_string(result.corpus_dir.join("manifest.json")).unwrap();
            let readme_str = std::fs::read_to_string(result.corpus_dir.join("README.md")).unwrap();
            let combined = format!("{jsonl}\n{manifest_str}\n{readme_str}");

            for forbidden in [
                "9698 658 215",
                "9698-658-215",
                "9123456780",
                "721-543-890",
                "130-692-544",
                "130 692 544",
                "Zebulon",
                "Quicksilver",
            ] {
                assert!(
                    !combined.contains(forbidden),
                    "strictness={strictness:?} leaked {forbidden:?}"
                );
            }

            assert!(jsonl.contains("[PHN]"), "expected [PHN] in {strictness:?}");
            assert!(jsonl.contains("[SIN]"), "expected [SIN] in {strictness:?}");
            assert!(jsonl.contains("Metformin 500 mg PO BID"));
            assert!(jsonl.contains("BP 128/78"));

            let manifest_json: serde_json::Value = serde_json::from_str(&manifest_str).unwrap();
            let rules = manifest_json["redaction_rules_applied"]
                .as_array()
                .expect("rules array");
            assert!(rules.iter().any(|r| r == "PHN"));
            assert!(rules.iter().any(|r| r == "SIN"));
        }
    }

    #[test]
    fn aggressive_redacts_providers_facilities_locations_and_ambiguous_surnames_strictly_more_than_standard()
     {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        // User-supplied custom SOAP prompt with clinician, facility, and bare postal code.
        let mut cfg = AppConfig::default();
        cfg.custom_soap_prompt = Some(
            "You are a scribe for Dr. Sarah Chen at Vancouver General Hospital (V6Z 1Y6). Write a concise SOAP note."
                .to_string(),
        );
        SettingsRepo::save_config(&conn, &cfg).unwrap();

        // Row 1: non-ambiguous patient name + providers, facilities, locations, postal code.
        seed_promoted_recording(
            &conn,
            Some("Zebulon Quicksilver"),
            serde_json::json!({}),
            Some("follow_up"),
            "Zebulon Quicksilver referred by Dr. Sarah Chen to Priya Nair, M.D. at Vancouver General Hospital. Suite 300, 750 West Broadway, V6Z 1Y6. Lives in Burnaby. BP 124/76.",
            None,
            "Assessment: Essential hypertension. Pick up Lisinopril 10 mg daily at Shoppers Drug Mart Pharmacy. Attending Physician: Dr. James Park, FRCPC.",
        );

        // Row 2: patient "Alice Brown" with bare ambiguous surname ("Brown") in transcript & note.
        seed_promoted_recording(
            &conn,
            Some("Alice Brown"),
            serde_json::json!({}),
            Some("follow_up"),
            "Alice Brown seen by Dr. Sarah Chen at Fraser Health. Brown reports stable asthma; Brown's inhaler refills sent to Shoppers Drug Mart Pharmacy.",
            None,
            "Assessment: Well-controlled asthma for Brown. Follow up with Priya Nair, M.D. at Vancouver General Hospital (V6Z 1Y6).",
        );

        // --- Standard mode ---
        let std_dir = safe_temp_dir();
        let std_res = export(&conn, default_opts(std_dir.path().to_path_buf())).unwrap();
        assert_eq!(
            std_res.pairs_written, 1,
            "Standard mode exports Row 1 and excludes Row 2 (ambiguous surname)"
        );
        assert_eq!(std_res.warnings.len(), 1);
        assert!(
            std_res.warnings[0]
                .reason
                .contains("ambiguous patient surname"),
            "expected ambiguous surname warning in Standard mode, got: {}",
            std_res.warnings[0].reason
        );

        let std_jsonl = std::fs::read_to_string(std_res.corpus_dir.join("train.jsonl")).unwrap();
        assert!(!std_jsonl.contains("Zebulon"));
        assert!(!std_jsonl.contains("Quicksilver"));
        assert!(!std_jsonl.contains("Alice"));
        // Standard keeps provider names, facilities, and bare postal codes/locations.
        assert!(std_jsonl.contains("Dr. Sarah Chen"));
        assert!(std_jsonl.contains("Priya Nair, M.D."));
        assert!(std_jsonl.contains("Vancouver General Hospital"));
        assert!(std_jsonl.contains("V6Z 1Y6"));

        let std_manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(std_res.corpus_dir.join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(std_manifest["redaction_strictness"], "standard");
        let std_rules = std_manifest["redaction_rules_applied"].as_array().unwrap();
        assert!(!std_rules.iter().any(|r| r == "PROVIDER"));
        assert!(!std_rules.iter().any(|r| r == "FACILITY"));
        assert!(!std_rules.iter().any(|r| r == "LOCATION"));

        // --- Aggressive mode ---
        let agg_dir = safe_temp_dir();
        let mut agg_opts = default_opts(agg_dir.path().to_path_buf());
        agg_opts.redaction_strictness = RedactionStrictness::Aggressive;
        let agg_res = export(&conn, agg_opts).unwrap();

        assert_eq!(
            agg_res.pairs_written, 2,
            "Aggressive mode must export BOTH rows with zero ambiguous_surname_residual"
        );
        assert!(
            agg_res.warnings.is_empty(),
            "Aggressive mode must emit zero warnings for Alice Brown, got: {:?}",
            agg_res
                .warnings
                .iter()
                .map(|w| &w.reason)
                .collect::<Vec<_>>()
        );

        let agg_jsonl = std::fs::read_to_string(agg_res.corpus_dir.join("train.jsonl")).unwrap();
        let agg_manifest_str =
            std::fs::read_to_string(agg_res.corpus_dir.join("manifest.json")).unwrap();
        let agg_readme = std::fs::read_to_string(agg_res.corpus_dir.join("README.md")).unwrap();

        for forbidden in [
            "Zebulon",
            "Quicksilver",
            "Alice",
            "Brown",
            "Sarah Chen",
            "Priya Nair",
            "James Park",
            "Vancouver General Hospital",
            "Shoppers Drug Mart",
            "Fraser Health",
            "750 West Broadway",
            "V6Z 1Y6",
            "Burnaby",
        ] {
            assert!(
                !agg_jsonl.contains(forbidden),
                "Aggressive train.jsonl leaked {forbidden:?}"
            );
            assert!(
                !agg_manifest_str.contains(forbidden),
                "Aggressive manifest.json leaked {forbidden:?}"
            );
        }

        // Verify placeholders across system prompt, user input, and assistant note.
        let rows: Vec<serde_json::Value> = agg_jsonl
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        for rec in &rows {
            let sys = rec["messages"][0]["content"].as_str().unwrap();
            assert!(
                sys.contains("[PROVIDER]"),
                "system prompt missing [PROVIDER]: {sys}"
            );
            assert!(
                sys.contains("[FACILITY]"),
                "system prompt missing [FACILITY]: {sys}"
            );
            assert!(
                sys.contains("[LOCATION]"),
                "system prompt missing [LOCATION]: {sys}"
            );
            assert!(sys.contains("Write a concise SOAP note."));
        }
        assert!(agg_jsonl.contains("[PT_NAME]"));
        assert!(agg_jsonl.contains("[PROVIDER]"));
        assert!(agg_jsonl.contains("[FACILITY]"));
        assert!(agg_jsonl.contains("[LOCATION]"));
        // Clinical content preserved intact.
        assert!(agg_jsonl.contains("Essential hypertension"));
        assert!(agg_jsonl.contains("Lisinopril 10 mg daily"));
        assert!(agg_jsonl.contains("BP 124/76"));
        assert!(agg_jsonl.contains("Well-controlled asthma"));

        // Verify manifest rules and README strictness docs.
        let agg_manifest: serde_json::Value = serde_json::from_str(&agg_manifest_str).unwrap();
        assert_eq!(agg_manifest["redaction_strictness"], "aggressive");
        let agg_rules = agg_manifest["redaction_rules_applied"].as_array().unwrap();
        for expected_rule in ["PHN", "SIN", "FACILITY", "LOCATION", "PROVIDER"] {
            assert!(
                agg_rules.iter().any(|r| r == expected_rule),
                "missing {expected_rule} in aggressive manifest"
            );
        }
        assert!(agg_readme.contains("aggressive"));
        assert!(agg_readme.contains("BC"));
        assert!(agg_readme.contains("PHN"));
        assert!(agg_readme.contains("SIN"));
    }

    // ─── Section 5 audit regression tests (#140.4, #140.5, #140.6, #140.8, #140.9) ─

    #[test]
    fn audit_140_4_middle_initials_and_single_letter_surnames_export_cleanly() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();

        seed_promoted_recording(
            &conn,
            Some("Alice A. Smith"),
            serde_json::json!({}),
            Some("follow_up"),
            "Alice A. Smith presents with a dry cough.",
            None,
            "Assessment: Post-viral cough; a short course of honey recommended.",
        );
        seed_promoted_recording(
            &conn,
            Some("John I. Doe"),
            serde_json::json!({}),
            Some("follow_up"),
            "John I. Doe states I feel better today.",
            None,
            "Assessment: Improving URI.",
        );
        seed_promoted_recording(
            &conn,
            Some("Alice A"),
            serde_json::json!({}),
            Some("follow_up"),
            "Alice presents with a mild rash.",
            None,
            "Assessment: Contact dermatitis; a topical steroid prescribed.",
        );

        for strictness in [
            RedactionStrictness::Standard,
            RedactionStrictness::Aggressive,
        ] {
            let out_dir = safe_temp_dir();
            let mut opts = default_opts(out_dir.path().to_path_buf());
            opts.redaction_strictness = strictness;
            let res = export(&conn, opts).unwrap();
            assert_eq!(
                res.pairs_written, 3,
                "middle initials / single-letter surnames must not exclude rows ({strictness:?})"
            );
            assert!(
                res.warnings.is_empty(),
                "unexpected warnings ({strictness:?}): {:?}",
                res.warnings.iter().map(|w| &w.reason).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn audit_140_5_user_specialty_pack_and_custom_prompt_scrubbed_before_safety_block() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let data_dir = safe_temp_dir();

        // Install a user specialty pack on disk containing clinic/provider PHI.
        let pack_dir = data_dir.path().join("specialties").join("user-cardio");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(
            pack_dir.join("manifest.json"),
            serde_json::json!({
                "schema_version": 1,
                "id": "user-cardio",
                "name": "User Cardiology",
                "version": "1.0.0",
                "description": "Custom cardiology pack",
                "prompts": { "soap": "soap_prompt.md" }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            pack_dir.join("soap_prompt.md"),
            "You are a cardiology scribe for Dr. Sarah Chen at Vancouver General Hospital (call 604-555-0199). {template_guidance} Use {icd_label}.",
        )
        .unwrap();

        let mut cfg = AppConfig::default();
        cfg.specialty = Some("user-cardio".to_string());
        SettingsRepo::save_config(&conn, &cfg).unwrap();

        // Patients whose surnames appear in compiled-in SAFETY_BLOCK ("may", "dose", "short"),
        // NOT in the transcript or final note.
        for name in ["Alice May", "David Dose", "Clara Short"] {
            seed_promoted_recording(
                &conn,
                Some(name),
                serde_json::json!({}),
                Some("follow_up"),
                &format!("{name} presents for routine hypertension check."),
                None,
                "Assessment: Essential hypertension controlled.",
            );
        }

        for strictness in [
            RedactionStrictness::Standard,
            RedactionStrictness::Aggressive,
        ] {
            let out_dir = safe_temp_dir();
            let mut opts = default_opts(out_dir.path().to_path_buf());
            opts.data_dir = Some(data_dir.path().to_path_buf());
            opts.redaction_strictness = strictness;
            let res = export(&conn, opts).unwrap();

            assert_eq!(
                res.pairs_written, 3,
                "SAFETY_BLOCK words must not exclude patients ({strictness:?})"
            );
            assert!(
                res.warnings.is_empty(),
                "unexpected warnings ({strictness:?}): {:?}",
                res.warnings.iter().map(|w| &w.reason).collect::<Vec<_>>()
            );

            let jsonl = std::fs::read_to_string(res.corpus_dir.join("train.jsonl")).unwrap();
            for line in jsonl.lines() {
                let rec: serde_json::Value = serde_json::from_str(line).unwrap();
                let sys = rec["messages"][0]["content"].as_str().unwrap();
                // User pack body PHI was scrubbed BEFORE assembly.
                assert!(!sys.contains("604-555-0199"), "phone leaked in user pack");
                assert!(sys.contains("[PHONE]"));
                if strictness == RedactionStrictness::Aggressive {
                    assert!(!sys.contains("Sarah Chen"), "provider leaked in user pack");
                    assert!(
                        !sys.contains("Vancouver General Hospital"),
                        "facility leaked in user pack"
                    );
                }
                // Placeholders resolved and SAFETY_BLOCK intact (never corrupted by [PT_NAME]).
                assert!(!sys.contains("{template_guidance}"));
                assert!(!sys.contains("{icd_label}"));
                assert!(sys.contains(medical_processing::specialty::SAFETY_BLOCK));
                assert!(
                    !sys.contains("[PT_NAME]"),
                    "SAFETY_BLOCK must never be corrupted by per-recording [PT_NAME]: {sys}"
                );
            }
        }

        // Also verify custom_soap_prompt with {template_guidance}/{icd_label} placeholders
        // is scrubbed BEFORE placeholder expansion and never triggers bare-surname exclusion.
        let mut custom_cfg = AppConfig::default();
        custom_cfg.custom_soap_prompt = Some(
            "Custom note for Dr. Sarah Chen (email scribe@clinic.test). {template_guidance} Use {icd_label}."
                .to_string(),
        );
        SettingsRepo::save_config(&conn, &custom_cfg).unwrap();

        for strictness in [
            RedactionStrictness::Standard,
            RedactionStrictness::Aggressive,
        ] {
            let out_dir = safe_temp_dir();
            let mut opts = default_opts(out_dir.path().to_path_buf());
            opts.redaction_strictness = strictness;
            let res = export(&conn, opts).unwrap();
            assert_eq!(
                res.pairs_written, 3,
                "custom prompt strictness={strictness:?}"
            );
            assert!(res.warnings.is_empty());

            let jsonl = std::fs::read_to_string(res.corpus_dir.join("train.jsonl")).unwrap();
            for line in jsonl.lines() {
                let rec: serde_json::Value = serde_json::from_str(line).unwrap();
                let sys = rec["messages"][0]["content"].as_str().unwrap();
                assert!(!sys.contains("scribe@clinic.test"));
                assert!(sys.contains("[EMAIL]"));
                assert!(!sys.contains("{template_guidance}"));
                assert!(!sys.contains("{icd_label}"));
                assert!(!sys.contains("[PT_NAME]"));
                if strictness == RedactionStrictness::Aggressive {
                    assert!(!sys.contains("Sarah Chen"));
                    assert!(sys.contains("[PROVIDER]"));
                }
            }
        }
    }

    #[test]
    fn audit_140_6_multi_name_recording_redacts_shorter_ambiguous_full_name_in_standard_mode() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        seed_promoted_recording(
            &conn,
            Some("Jane Brown"),
            serde_json::json!({
                "patient_context": {
                    "patient_name": "Jane Marie Pemberton"
                }
            }),
            Some("follow_up"),
            "Jane Brown presents with migraine.",
            None,
            "Assessment: Migraine stable on sumatriptan.",
        );

        let res = export(&conn, default_opts(out_dir.path().to_path_buf())).unwrap();
        assert_eq!(
            res.pairs_written, 1,
            "Jane Brown must be redacted whole and exported in Standard mode"
        );
        assert!(res.warnings.is_empty());

        let jsonl = std::fs::read_to_string(res.corpus_dir.join("train.jsonl")).unwrap();
        assert!(!jsonl.contains("Jane"));
        assert!(!jsonl.contains("Brown"));
        assert!(jsonl.contains("[PT_NAME] presents with migraine."));
    }

    #[test]
    fn audit_140_8_export_preserves_placeholders_for_patient_named_sin_or_date() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        seed_promoted_recording(
            &conn,
            Some("David Sin"),
            serde_json::json!({}),
            Some("follow_up"),
            "David Sin (SIN: 130-692-544) presents for blood pressure check.",
            None,
            "Assessment: Hypertension controlled.",
        );
        seed_promoted_recording(
            &conn,
            Some("Kenji Date"),
            serde_json::json!({}),
            Some("follow_up"),
            "Kenji Date seen on 2026-05-11 for asthma review.",
            None,
            "Assessment: Asthma stable.",
        );

        let res = export(&conn, default_opts(out_dir.path().to_path_buf())).unwrap();
        assert_eq!(res.pairs_written, 2);
        assert!(res.warnings.is_empty());

        let jsonl = std::fs::read_to_string(res.corpus_dir.join("train.jsonl")).unwrap();
        assert!(jsonl.contains("[SIN]"));
        assert!(jsonl.contains("[DATE]"));
        assert!(!jsonl.contains("[[PT_NAME]]"));
        assert!(!jsonl.contains("David"));
        assert!(!jsonl.contains("Kenji"));
    }

    #[cfg(unix)]
    #[test]
    fn audit_140_9_write_file_atomic_and_write_manifest_reject_symlinks() {
        let dir = safe_temp_dir();
        let real_target = dir.path().join("protected.txt");
        std::fs::write(&real_target, b"original-sentinel").unwrap();

        let live_link = dir.path().join("manifest_link.json");
        std::os::unix::fs::symlink(&real_target, &live_link).unwrap();

        let dangling_link = dir.path().join("dangling_link.json");
        std::os::unix::fs::symlink(dir.path().join("nonexistent.txt"), &dangling_link).unwrap();

        let m = manifest::Manifest {
            schema_version: 1,
            exported_at: "2026-05-11T22:30:00Z".to_string(),
            ferri_scribe_version: "0.78.0".to_string(),
            corpus_size: manifest::CorpusSize {
                pairs: 0,
                input_tokens_est: 0,
                output_tokens_est: 0,
            },
            base_model_filter: vec![],
            prompt_template_filter: vec![],
            redaction_strictness: "standard".to_string(),
            redaction_rules_applied: vec![],
            warnings: vec![],
        };

        let err_live = manifest::write_manifest(&m, &live_link).unwrap_err();
        assert_eq!(err_live.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(
            std::fs::read(&real_target).unwrap(),
            b"original-sentinel",
            "symlink target must never be overwritten"
        );

        let err_dangling = manifest::write_manifest(&m, &dangling_link).unwrap_err();
        assert_eq!(err_dangling.kind(), std::io::ErrorKind::InvalidInput);
    }
}

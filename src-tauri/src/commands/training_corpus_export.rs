//! Tauri command for the corpus-export pipeline (Phase 3).

use medical_core::error::{AppError, AppResult};
use serde::{Deserialize, Serialize};

use crate::corpus_export::{self, ExportOptions, RedactionStrictness};
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct ExportRequest {
    pub output_dir: String,
    pub base_model_filter: Vec<String>,
    pub redaction_strictness: String, // 'standard' | 'aggressive'
}

#[derive(Debug, Serialize)]
pub struct ExportResponse {
    pub corpus_dir: String,
    pub pairs_written: u32,
    pub warning_count: u32,
}

fn parse_redaction_strictness(raw: &str) -> RedactionStrictness {
    match raw {
        "aggressive" => RedactionStrictness::Aggressive,
        _ => RedactionStrictness::Standard,
    }
}

fn build_export_options(
    req: ExportRequest,
    data_dir: Option<std::path::PathBuf>,
) -> AppResult<ExportOptions> {
    let output_dir = crate::commands::validate_user_path(&req.output_dir)?;
    Ok(ExportOptions {
        output_dir,
        data_dir,
        base_model_filter: req.base_model_filter,
        redaction_strictness: parse_redaction_strictness(&req.redaction_strictness),
        ferri_scribe_version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

fn export_response_from_result(result: corpus_export::ExportResult) -> ExportResponse {
    ExportResponse {
        corpus_dir: result.corpus_dir.to_string_lossy().to_string(),
        pairs_written: result.pairs_written,
        warning_count: result.warnings.len() as u32,
    }
}

#[tauri::command]
pub async fn training_corpus_export(
    state: tauri::State<'_, AppState>,
    req: ExportRequest,
) -> AppResult<ExportResponse> {
    training_corpus_export_inner(&state, req).await
}

async fn training_corpus_export_inner(
    state: &AppState,
    req: ExportRequest,
) -> AppResult<ExportResponse> {
    let opts = build_export_options(req, Some(state.data_dir.clone()))?;

    // Hold the file-export shutdown guard across the write window so
    // coordinated quit/close refuses while corpus artifacts are writing.
    let _export_guard = crate::commands::quit::track_file_export();

    // The pipeline is sync (file I/O + regex); spawn_blocking
    // keeps the runtime responsive.
    let db = std::sync::Arc::clone(&state.db);
    let result = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let conn = db.conn().map_err(|e| e.to_string())?;
        corpus_export::export(&conn, opts)
    })
    .await
    .map_err(|e| AppError::Other(format!("export task join: {e}")))?
    .map_err(|e| AppError::Other(format!("export failed: {e}")))?;

    Ok(export_response_from_result(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::Database;
    use medical_db::generations::{GenerationInsert, GenerationsRepo};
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

    fn seed_generation(
        conn: &medical_db::Connection,
        patient_name: Option<&str>,
        model: &str,
        transcript: &str,
        final_text: Option<&str>,
        status: &str,
    ) {
        let mut rec = Recording::new("synthetic.wav", std::path::PathBuf::from("synthetic.wav"));
        rec.patient_name = patient_name.map(str::to_string);
        RecordingsRepo::insert(conn, &rec).unwrap();

        let generation = GenerationsRepo::record_generation(
            conn,
            GenerationInsert {
                recording_id: rec.id,
                output_type: "soap",
                ai_provider: "ollama",
                ai_model: model,
                prompt_template_name: Some("soap"),
                input_transcript: transcript,
                input_context_json: None,
                draft_text: "Initial draft text.",
            },
        )
        .unwrap();

        if let Some(finalized) = final_text {
            GenerationsRepo::update_final_text(conn, rec.id, "soap", finalized).unwrap();
        }
        if status != "candidate" {
            GenerationsRepo::set_corpus_status(conn, generation.id, status).unwrap();
        }
    }

    #[test]
    fn parse_redaction_strictness_maps_aggressive_and_defaults_to_standard() {
        assert!(matches!(
            parse_redaction_strictness("aggressive"),
            RedactionStrictness::Aggressive
        ));
        assert!(matches!(
            parse_redaction_strictness("standard"),
            RedactionStrictness::Standard
        ));
        assert!(matches!(
            parse_redaction_strictness("AGGRESSIVE"),
            RedactionStrictness::Standard
        ));
        assert!(matches!(
            parse_redaction_strictness(""),
            RedactionStrictness::Standard
        ));
    }

    #[cfg(unix)]
    #[test]
    fn build_export_options_rejects_unsafe_paths_and_symlinks() {
        let dir = safe_temp_dir();

        // Relative path refused.
        assert!(
            build_export_options(
                ExportRequest {
                    output_dir: "relative/corpus".into(),
                    base_model_filter: vec![],
                    redaction_strictness: "standard".into(),
                },
                None,
            )
            .is_err()
        );

        // System directory refused.
        assert!(
            build_export_options(
                ExportRequest {
                    output_dir: "/etc/ferriscribe-corpus".into(),
                    base_model_filter: vec![],
                    redaction_strictness: "standard".into(),
                },
                None,
            )
            .is_err()
        );

        // Sensitive dotfile directory refused.
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        assert!(
            build_export_options(
                ExportRequest {
                    output_dir: ssh.to_string_lossy().to_string(),
                    base_model_filter: vec![],
                    redaction_strictness: "standard".into(),
                },
                None,
            )
            .is_err()
        );

        // Symlink target refused (prevents symlink escape on export).
        let target = dir.path().join("real_out");
        std::fs::create_dir_all(&target).unwrap();
        let link = dir.path().join("link_out");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(
            build_export_options(
                ExportRequest {
                    output_dir: link.to_string_lossy().to_string(),
                    base_model_filter: vec![],
                    redaction_strictness: "aggressive".into(),
                },
                None,
            )
            .is_err()
        );

        // Clean absolute directory under /tmp succeeds.
        let opts = build_export_options(
            ExportRequest {
                output_dir: target.to_string_lossy().to_string(),
                base_model_filter: vec!["qwen3:8b".into()],
                redaction_strictness: "aggressive".into(),
            },
            None,
        )
        .unwrap();
        assert!(matches!(
            opts.redaction_strictness,
            RedactionStrictness::Aggressive
        ));
        assert_eq!(opts.base_model_filter, vec!["qwen3:8b"]);
        assert_eq!(opts.ferri_scribe_version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn export_boundary_redacts_phi_excludes_ambiguous_surnames_and_respects_filters() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.conn().unwrap();
        let out_dir = safe_temp_dir();

        // 1. Promoted row with synthetic PHI (distinctive patient name + SSN + phone + email).
        seed_generation(
            &conn,
            Some("Zebulon Quicksilver"),
            "qwen3:8b",
            "Patient Zebulon Quicksilver, SSN 123-45-6789, phone 604-555-0199, email z.quicksilver@example.test presents with hypertension.",
            Some(
                "Assessment: Essential hypertension for Zebulon Quicksilver. Contact 604-555-0199 for lab follow-up.",
            ),
            "promoted",
        );

        // 2. Promoted row whose patient has an ambiguous common-word surname ("Pain")
        //    appearing bare in the text — MUST be excluded with a warning rather than leaked.
        seed_generation(
            &conn,
            Some("Jordan Pain"),
            "qwen3:8b",
            "Patient presents for knee Pain evaluation.",
            Some("Assessment: Ongoing knee Pain; physical therapy ordered."),
            "promoted",
        );

        // 3. Unpromoted candidate row — MUST NOT be exported.
        seed_generation(
            &conn,
            Some("Candidate Sentinel"),
            "qwen3:8b",
            "Candidate Sentinel unpromoted transcript.",
            Some("Candidate Sentinel unpromoted final."),
            "candidate",
        );

        // 4. Promoted row from a different model — MUST be excluded by base_model_filter.
        seed_generation(
            &conn,
            Some("Other Model"),
            "llama3:8b",
            "Other Model transcript.",
            Some("Other Model final."),
            "promoted",
        );

        // 5. Promoted row with NULL final_text — MUST NOT be exported.
        seed_generation(
            &conn,
            Some("Unfinalized Patient"),
            "qwen3:8b",
            "Unfinalized Patient transcript.",
            None,
            "promoted",
        );

        let opts = build_export_options(
            ExportRequest {
                output_dir: out_dir.path().to_string_lossy().to_string(),
                base_model_filter: vec!["qwen3:8b".into()],
                redaction_strictness: "standard".into(),
            },
            None,
        )
        .unwrap();

        let result = corpus_export::export(&conn, opts).unwrap();
        let response = export_response_from_result(result);

        assert_eq!(response.pairs_written, 1);
        assert_eq!(response.warning_count, 1);

        let corpus_path = std::path::PathBuf::from(&response.corpus_dir);
        let jsonl = std::fs::read_to_string(corpus_path.join("train.jsonl")).unwrap();
        let manifest = std::fs::read_to_string(corpus_path.join("manifest.json")).unwrap();
        let readme = std::fs::read_to_string(corpus_path.join("README.md")).unwrap();

        // Exported JSONL must carry the real clinical system prompt, not literal "soap".
        let row_json: serde_json::Value = serde_json::from_str(jsonl.trim()).unwrap();
        let system_prompt = row_json["messages"][0]["content"].as_str().unwrap();
        assert_ne!(system_prompt, "soap");
        assert!(system_prompt.contains("SOAP note"));
        assert!(system_prompt.contains("SAFETY RULES"));

        // HIPAA audit entry recorded on export with zero PHI.
        let audit_entries = medical_db::audit::AuditRepo::list_recent(&conn, 10).unwrap();
        let export_audit = audit_entries
            .iter()
            .find(|e| e.action == medical_db::audit::actions::EXPORT_RUN)
            .expect("EXPORT_RUN audit entry must be recorded");
        assert_eq!(export_audit.resource, "training_corpus/export");
        let audit_details = export_audit.details.as_deref().unwrap_or("");
        assert!(audit_details.contains("format=training_corpus_jsonl"));
        assert!(audit_details.contains("pairs=1"));
        assert!(!audit_details.contains("Zebulon"));
        assert!(!audit_details.contains("Quicksilver"));

        // Zero raw PHI may survive in ANY exported artifact.
        let combined = format!("{jsonl}\n{manifest}\n{readme}");
        for forbidden in [
            "Zebulon",
            "Quicksilver",
            "123-45-6789",
            "604-555-0199",
            "z.quicksilver@example.test",
            "Jordan",
            "Candidate Sentinel",
            "Other Model",
            "Unfinalized Patient",
        ] {
            assert!(
                !combined.contains(forbidden),
                "exported corpus leaked forbidden token {forbidden:?}"
            );
        }

        // Clinical content from the one clean promoted row IS preserved.
        assert!(jsonl.contains("hypertension"));
        assert!(manifest.contains("ambiguous patient surname"));

        // Response serialization carries only counts and path (never PHI).
        let resp_json = serde_json::to_value(&response).unwrap();
        assert_eq!(resp_json["pairs_written"], 1);
        assert_eq!(resp_json["warning_count"], 1);
        assert!(
            resp_json["corpus_dir"]
                .as_str()
                .unwrap()
                .contains("training-corpus-")
        );
    }

    fn run_serialized_export_test<F, Fut>(f: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _serial = medical_security::keychain::serial_test_lock();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread tokio runtime");
        rt.block_on(f());
    }

    #[test]
    fn training_corpus_export_inner_runs_with_state_and_releases_file_export_guard() {
        run_serialized_export_test(|| async {
            use crate::commands::generation::test_helpers::build_test_state_with_recording;

            let (state, _rec_id) = build_test_state_with_recording(
                medical_core::types::settings::AppConfig::default(),
                "transcript",
            )
            .await;
            let out_dir = safe_temp_dir();

            {
                let conn = state.db.conn().unwrap();
                let mut rec =
                    Recording::new("ctx_only.wav", std::path::PathBuf::from("ctx_only.wav"));
                rec.patient_name = None;
                rec.metadata = serde_json::json!({
                    "patient_context": { "patient_name": "Cassandra Nightingale" }
                });
                RecordingsRepo::insert(&conn, &rec).unwrap();
                let g = GenerationsRepo::record_generation(
                    &conn,
                    GenerationInsert {
                        recording_id: rec.id,
                        output_type: "soap",
                        ai_provider: "ollama",
                        ai_model: "qwen3:8b",
                        prompt_template_name: Some("soap"),
                        input_transcript: "Cassandra Nightingale presents with seasonal cough.",
                        input_context_json: None,
                        draft_text: "Draft.",
                    },
                )
                .unwrap();
                GenerationsRepo::update_final_text(
                    &conn,
                    rec.id,
                    "soap",
                    "Assessment: Viral URI for Cassandra Nightingale.",
                )
                .unwrap();
                GenerationsRepo::set_corpus_status(&conn, g.id, "promoted").unwrap();
            }

            let before = crate::commands::quit::file_export_in_flight();
            let response = training_corpus_export_inner(
                &state,
                ExportRequest {
                    output_dir: out_dir.path().to_string_lossy().to_string(),
                    base_model_filter: vec!["qwen3:8b".into()],
                    redaction_strictness: "standard".into(),
                },
            )
            .await
            .expect("export inner succeeds");
            let after = crate::commands::quit::file_export_in_flight();
            assert_eq!(before, after, "file export guard must release cleanly");
            assert_eq!(response.pairs_written, 1);

            let corpus_path = std::path::PathBuf::from(&response.corpus_dir);
            let jsonl = std::fs::read_to_string(corpus_path.join("train.jsonl")).unwrap();
            assert!(!jsonl.contains("Cassandra"));
            assert!(!jsonl.contains("Nightingale"));
            assert!(jsonl.contains("[PT_NAME]"));
        });
    }

    #[test]
    fn training_corpus_export_inner_aggressive_redacts_canadian_ids_providers_facilities_locations_and_ambiguous_surnames()
     {
        run_serialized_export_test(|| async {
            use crate::commands::generation::test_helpers::build_test_state_with_recording;

            let (state, _rec_id) = build_test_state_with_recording(
                medical_core::types::settings::AppConfig::default(),
                "transcript",
            )
            .await;
            let out_dir = safe_temp_dir();

            {
                let conn = state.db.conn().unwrap();
                seed_generation(
                    &conn,
                    Some("Alice Brown"),
                    "qwen3:8b",
                    "Alice Brown (PHN: 9698 658 215, SIN: 721-543-890) evaluated by Dr. Sarah Chen at Vancouver General Hospital, Suite 300, 750 West Broadway, V6Z 1Y6. Brown reports stable migraine.",
                    Some(
                        "Assessment: Migraine stable for Brown. Follow up with Priya Nair, M.D. Refills at Shoppers Drug Mart Pharmacy.",
                    ),
                    "promoted",
                );
            }

            let before = crate::commands::quit::file_export_in_flight();
            let response = training_corpus_export_inner(
                &state,
                ExportRequest {
                    output_dir: out_dir.path().to_string_lossy().to_string(),
                    base_model_filter: vec!["qwen3:8b".into()],
                    redaction_strictness: "aggressive".into(),
                },
            )
            .await
            .expect("aggressive export inner succeeds");
            let after = crate::commands::quit::file_export_in_flight();
            assert_eq!(before, after, "file export guard must release cleanly");

            assert_eq!(response.pairs_written, 1);
            assert_eq!(response.warning_count, 0);

            let corpus_path = std::path::PathBuf::from(&response.corpus_dir);
            let jsonl = std::fs::read_to_string(corpus_path.join("train.jsonl")).unwrap();
            let manifest = std::fs::read_to_string(corpus_path.join("manifest.json")).unwrap();
            let combined = format!("{jsonl}\n{manifest}");

            for forbidden in [
                "Alice",
                "Brown",
                "9698 658 215",
                "721-543-890",
                "Sarah Chen",
                "Priya Nair",
                "Vancouver General Hospital",
                "Shoppers Drug Mart",
                "750 West Broadway",
                "V6Z 1Y6",
            ] {
                assert!(
                    !combined.contains(forbidden),
                    "aggressive command export leaked {forbidden:?}"
                );
            }
            assert!(jsonl.contains("[PT_NAME]"));
            assert!(jsonl.contains("[PHN]"));
            assert!(jsonl.contains("[SIN]"));
            assert!(jsonl.contains("[PROVIDER]"));
            assert!(jsonl.contains("[FACILITY]"));
            assert!(jsonl.contains("[LOCATION]"));
            assert!(jsonl.contains("Migraine stable"));
            assert!(manifest.contains("\"redaction_strictness\": \"aggressive\""));
        });
    }
}

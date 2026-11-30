//! Library/output-boundary qualification, not native Tauri startup. The two
//! formatter shapes match src-tauri/src/lib.rs; only capture writers and console
//! ANSI normalization differ. Existing legacy context must remain visible.
use medical_db::diagnostics::{DiagnosticCategory, DiagnosticRecord};
use std::io::Write;
use std::sync::{Arc, Mutex};
use tracing_subscriber::prelude::*;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Capture {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

const SENTINELS: [&str; 8] = [
    "SYNTHETIC_E18_R2_RECORDING_ID_73",
    "SYNTHETIC_E18_R2_NOTE_TEXT_81",
    "/SYNTHETIC_E18_R2_PRIVATE_PATH_29",
    "SYNTHETIC_E18_R2_SQL_SELECT_47",
    "SYNTHETIC_E18_R2_KEY_53",
    "SYNTHETIC_E18_R2_ERROR_CHAIN_67",
    "SYNTHETIC_E18_R2_PROVIDER_89",
    "SYNTHETIC_E18_R2_MODEL_97",
];
const RAW_FIELDS: [&str; 8] = [
    "recording_id",
    "note_text",
    "private_path",
    "sql",
    "key",
    "error_chain",
    "provider",
    "model",
];
const CATEGORIES: [DiagnosticCategory; 7] = [
    DiagnosticCategory::IncompleteBackup,
    DiagnosticCategory::UnreadableHistory,
    DiagnosticCategory::CheckpointRefused,
    DiagnosticCategory::PendingCleanup,
    DiagnosticCategory::EditBarrierRefused,
    DiagnosticCategory::ProducerConflict,
    DiagnosticCategory::PreservationFailed,
];

fn emit_records() {
    tracing::warn!(legacy_control = "SYNTHETIC_E18_R2_LEGACY_BEFORE");
    for (index, category) in CATEGORIES.into_iter().enumerate() {
        DiagnosticRecord::new(category, index as u64 + 1).report();
    }
    tracing::warn!(legacy_control = "SYNTHETIC_E18_R2_LEGACY_AFTER");
}

// Match the production SOAP #[instrument] field shape with an entered nested
// span. Synchronous entry keeps this test isolated to its thread-local dispatch.
#[tracing::instrument(skip_all, fields(recording_id = %SENTINELS[0], note_text = %SENTINELS[1], private_path = %SENTINELS[2], sql = %SENTINELS[3]))]
fn generate_soap_inner() {
    let inner = tracing::warn_span!(
        "diagnostic_inner",
        key = SENTINELS[4],
        error_chain = SENTINELS[5],
        provider = SENTINELS[6],
        model = SENTINELS[7]
    );
    let _entered = inner.enter();
    emit_records();
}

fn qualify_output(nested: bool) {
    let console = Capture::default();
    let file = Capture::default();
    let console_writer = console.clone();
    let file_writer = file.clone();
    let subscriber = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .compact()
                .with_ansi(false)
                .with_writer(move || console_writer.clone()),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(move || file_writer.clone())
                .with_ansi(false)
                .with_target(true)
                .with_thread_ids(true)
                .with_file(true)
                .with_line_number(true),
        );
    tracing::subscriber::with_default(subscriber, || {
        if nested {
            generate_soap_inner();
        } else {
            emit_records();
        }
    });

    let mut leaks = Vec::new();
    for (sink, output) in [("console", console.text()), ("file", file.text())] {
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 9, "E18_OUTPUT_MUST_NOT_DROP_EVENTS {sink}");
        let legacy: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("legacy_control="))
            .collect();
        assert_eq!(legacy.len(), 2, "E18_LEGACY_OUTPUT_REQUIRED {sink}");
        assert!(legacy[0].contains("SYNTHETIC_E18_R2_LEGACY_BEFORE"));
        assert!(legacy[1].contains("SYNTHETIC_E18_R2_LEGACY_AFTER"));
        if nested {
            for line in legacy {
                for value in SENTINELS.into_iter().chain(RAW_FIELDS) {
                    assert!(line.contains(value), "E18_LEGACY_CONTEXT_REQUIRED {sink}");
                }
                assert!(line.contains("generate_soap_inner"));
                assert!(line.contains("diagnostic_inner"));
            }
        }
        let diagnostic: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("category="))
            .collect();
        assert_eq!(diagnostic.len(), 7, "E18_ALL_CATEGORIES_REQUIRED {sink}");
        for (index, (line, category)) in diagnostic.iter().zip(CATEGORIES).enumerate() {
            assert!(line.contains(&format!("category=\"{}\"", category.code())));
            for forbidden in SENTINELS
                .into_iter()
                .chain(RAW_FIELDS)
                .chain(["legacy_control"])
            {
                if line.contains(forbidden) {
                    leaks.push((sink, category.code(), forbidden));
                }
            }
            assert!(
                line.split_ascii_whitespace()
                    .any(|field| field == format!("count={}", index + 1))
            );
        }
    }
    assert!(
        leaks.is_empty(),
        "E18_NEW_DIAGNOSTIC_OUTPUT_MUST_NOT_CONTAIN_ID_OR_RAW_FIELDS {leaks:?}"
    );
}

#[test]
fn e18_output_no_span_all_categories_both_production_formatters() {
    qualify_output(false);
}

#[test]
fn e18_output_nested_instrument_all_categories_keeps_legacy_context() {
    qualify_output(true);
}

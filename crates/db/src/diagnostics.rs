//! Bounded machine payloads only. Legacy errors/statuses are NOT safe payloads.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCategory {
    IncompleteBackup,
    UnreadableHistory,
    CheckpointRefused,
    PendingCleanup,
    EditBarrierRefused,
    ProducerConflict,
    PreservationFailed,
}

impl DiagnosticCategory {
    pub const fn code(self) -> &'static str {
        match self {
            Self::IncompleteBackup => "incomplete_backup",
            Self::UnreadableHistory => "unreadable_history",
            Self::CheckpointRefused => "checkpoint_refused",
            Self::PendingCleanup => "pending_cleanup",
            Self::EditBarrierRefused => "edit_barrier_refused",
            Self::ProducerConflict => "producer_conflict",
            Self::PreservationFailed => "preservation_failed",
        }
    }
}

/// Deliberately has no free-text/identifier/error/path field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticRecord {
    pub category: DiagnosticCategory,
    pub count: u64,
}

impl DiagnosticRecord {
    /// Use the existing tracing subscriber only; no new sink/exporter. The
    /// event fields are exactly the same closed category and numeric count.
    pub fn report(self) {
        // An explicit root prevents formatters from appending surrounding span
        // identifiers or text. It does not alter context for other legacy logs.
        tracing::warn!(parent: None, category = self.category.code(), count = self.count);
    }

    pub const fn new(category: DiagnosticCategory, count: u64) -> Self {
        Self { category, count }
    }
}

/// Saturate explicitly, never wrap. Ordering is enum declaration order, not arrival order.
pub fn aggregate(records: impl IntoIterator<Item = DiagnosticRecord>) -> Vec<DiagnosticRecord> {
    let mut counts = std::collections::BTreeMap::<DiagnosticCategory, u64>::new();
    for record in records {
        let total = counts.entry(record.category).or_default();
        *total = total.saturating_add(record.count);
    }
    counts
        .into_iter()
        .map(|(category, count)| DiagnosticRecord::new(category, count))
        .collect()
}

/// An existing error with a safe projection. Do not serialize/debug the wrapper;
/// only `diagnostic` is the machine payload. Conversion preserves the legacy error.
#[derive(Debug)]
pub struct DiagnosticFailure {
    pub diagnostic: DiagnosticRecord,
    source: crate::DbError,
}
impl DiagnosticFailure {
    pub(crate) fn new(category: DiagnosticCategory, source: crate::DbError) -> Self {
        Self {
            diagnostic: DiagnosticRecord::new(category, 1),
            source,
        }
    }
    pub fn into_source(self) -> crate::DbError {
        self.source
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn e18_existing_tracing_projection_has_only_category_count() {
        use std::sync::{Arc, Mutex};
        type Rows = Vec<std::collections::BTreeMap<String, String>>;
        #[derive(Clone)]
        struct Capture(Arc<Mutex<Rows>>);
        struct Fields(std::collections::BTreeMap<String, String>);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0.insert(field.name().into(), value.into());
            }
        }
        impl tracing::Subscriber for Capture {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let mut fields = Fields(Default::default());
                event.record(&mut fields);
                self.0.lock().unwrap().push(fields.0);
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        let captured = Arc::new(Mutex::new(Vec::new()));
        let categories = [
            DiagnosticCategory::IncompleteBackup,
            DiagnosticCategory::UnreadableHistory,
            DiagnosticCategory::CheckpointRefused,
            DiagnosticCategory::PendingCleanup,
            DiagnosticCategory::EditBarrierRefused,
            DiagnosticCategory::ProducerConflict,
            DiagnosticCategory::PreservationFailed,
        ];
        tracing::subscriber::with_default(Capture(Arc::clone(&captured)), || {
            for category in categories {
                DiagnosticRecord::new(category, 1).report();
            }
        });
        let rows = captured.lock().unwrap();
        assert_eq!(rows.len(), 7);
        for (row, category) in rows.iter().zip(categories) {
            assert_eq!(row.len(), 2, "E18_LOG_NO_RAW_FIELDS");
            assert_eq!(row.get("category").unwrap(), category.code());
            assert_eq!(row.get("count").unwrap(), "1");
            assert_eq!(serde_json::to_value(category).unwrap(), category.code());
        }
    }

    #[test]
    fn e18_safe_payload_rejects_free_text_and_overflow_never_wraps() {
        let record = DiagnosticRecord::new(DiagnosticCategory::PendingCleanup, 1);
        assert_eq!(
            serde_json::to_string(&record).unwrap(),
            "{\"category\":\"pending_cleanup\",\"count\":1}"
        );
        for bad in [
            r#"{"category":"pending_cleanup","count":1,"error":"SYNTHETIC_E18_ERROR"}"#,
            r#"{"category":"SYNTHETIC_E18_NOTE","count":1}"#,
            r#"{"category":"pending_cleanup","count":"SYNTHETIC_E18_SQL"}"#,
            r#"{"category":"pending_cleanup","count":-1}"#,
            r#"{"category":"pending_cleanup","count":18446744073709551616}"#,
        ] {
            assert!(serde_json::from_str::<DiagnosticRecord>(bad).is_err());
        }
        let input = [
            record,
            DiagnosticRecord::new(record.category, u64::MAX),
            DiagnosticRecord::new(DiagnosticCategory::IncompleteBackup, 2),
        ];
        let expected = vec![
            DiagnosticRecord::new(DiagnosticCategory::IncompleteBackup, 2),
            DiagnosticRecord::new(record.category, u64::MAX),
        ];
        assert_eq!(aggregate(input), expected);
        assert_eq!(aggregate(input.into_iter().rev()), expected);
    }
}

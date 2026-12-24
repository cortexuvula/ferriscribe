//! Conversation-scoped document index for chat "chart review" mode.
//!
//! When the user drops more document text than fits in the model's context
//! (e.g. a 300–600 page chart review), stuffing whole documents is
//! impossible. Instead the conversation's documents are indexed ONCE
//! (chunk → FTS5 → batched embed → embedding-only update) into a
//! per-conversation in-memory SQLite database, and every question retrieves
//! the most relevant excerpts via the rag crate's hybrid search (vector +
//! BM25 + RRF) which are injected as sanitized, untrusted-data-delimited
//! cited excerpts.
//!
//! Lifecycle matches the once-off semantics agreed for chat documents:
//! nothing is persisted, nothing is synced — the index lives in
//! [`AppState::chat_doc_index`] until the conversation is cleared
//! (`chat_clear_documents` / `clear_doc_index`), the document set changes
//! (hash-keyed rebuild), or the app exits. All PHI stays in memory, and a
//! monotonic epoch tombstone ensures an in-flight build can never resurrect
//! cleared PHI.

mod embeddings;
mod index;
mod query;

use medical_core::error::AppResult;

use super::chat::ChatDocumentInput;

pub(crate) use embeddings::embeddings_for_dispatch;
pub(crate) use index::{
    ChatDocIndex, IndexingProgressCallback, clear_doc_index,
    retrieve_excerpts_cancellable_with_progress,
};
pub(crate) use query::{build_excerpt_section_with_mode, compose_retrieval_query};

/// Total document chars at or below which the full-documents (stuffing)
/// mode is used; above it, retrieval. 96k chars = the frontend's
/// CHAT_DOC_BUDGET_TOKENS (24_000) × its 4-chars/token estimate — keep the
/// two in lockstep or the UI promises chart-review mode while the backend
/// still stuffs (or vice versa).
pub(crate) const STUFFING_CHAR_LIMIT: usize = 96_000;

/// Hard ceiling for retrieval mode. Still finite so a runaway client can't
/// OOM the indexer; ~600 dense pages of OCR text is well under it.
pub(crate) const MAX_RETRIEVAL_CHAR_LIMIT: usize = 5_000_000;

const _: () = assert!(STUFFING_CHAR_LIMIT < MAX_RETRIEVAL_CHAR_LIMIT);

/// Testable core of `chat_clear_documents`: cancels any active chat stream
/// (3-tuple `(slot_id, stream_id, token)`) and drops the conversation document
/// index with a monotonic epoch bump.
pub(crate) async fn chat_clear_documents_inner(state: &crate::state::AppState) {
    {
        let slot = state.chat_stream_cancel.lock().unwrap_or_else(|e| {
            tracing::warn!(
                poisoned = true,
                "chat_clear_documents: chat_stream_cancel poisoned"
            );
            e.into_inner()
        });
        if let Some((_, id, token)) = slot.as_ref() {
            tracing::info!(stream_id = %id, "chat_clear_documents: cancelling active stream");
            token.cancel();
        }
    }
    clear_doc_index(&state.chat_doc_index).await;
}

/// Drop the conversation document index (chart-review mode teardown) and
/// cancel any active chat stream so in-flight indexing/streaming stops
/// immediately and cannot re-install cleared PHI.
///
/// Called when the chat is cleared; nothing else persists, so this is the
/// entire lifecycle.
#[tauri::command]
pub async fn chat_clear_documents(
    state: tauri::State<'_, crate::state::AppState>,
) -> AppResult<()> {
    chat_clear_documents_inner(&state).await;
    Ok(())
}

/// Total document chars (name + content), the mode-decision input.
pub(crate) fn documents_total_chars(documents: &[ChatDocumentInput]) -> usize {
    documents
        .iter()
        .map(|d| d.name.len() + d.content.len())
        .sum()
}

//! Release-profile batch probe for the user-PDF parser.
//!
//! Why this exists: the workspace `[profile.release]` sets `panic = "abort"`,
//! so the per-file `catch_unwind` inside `ocr::extract_text` is INERT for
//! parser panics in shipping builds — a panic kills the whole process and
//! every following file in the batch. `cargo test` cannot cover that: cargo
//! forces `panic = "unwind"` for test targets, so a caught panic passes even
//! under `--release`. This example is built by the env-gated test
//! `release_profile_parser_batch_does_not_abort` with the workspace's REAL
//! release profile and run as a SUBPROCESS — a parser panic aborts before
//! the `BATCH-COMPLETE` sentinel and the test observes a signal exit.
//!
//! Usage: `ocr_release_batch [--show-text] <file1> [<file2> ...]`
//!
//! Prints `probe-start panic_abort=<bool> files=<n>`, one `file=...` line per
//! result, and a final `BATCH-COMPLETE files=<n>` sentinel. Pass only
//! synthetic or public-corpus fixtures: `--show-text` prints a 60-character
//! text prefix, which would print document content for anything else.

use futures_core::Stream;
use medical_core::error::{AppError, AppResult};
use medical_core::traits::ai_provider::AiProvider;
use medical_core::types::ToolDef;
use medical_core::types::ai::{
    CompletionRequest, CompletionResponse, ModelInfo, StreamChunk, ToolCompletionResponse,
};
use medical_processing::ocr::extract_text;
use std::sync::Arc;

/// A no-op provider: this probe only feeds files that produce a text layer or
/// a clean parse error, so the vision-model path (and pdfium rasterization)
/// is never reached.
struct NullProvider;

#[async_trait::async_trait]
impl AiProvider for NullProvider {
    fn name(&self) -> &str {
        "null"
    }

    async fn available_models(&self) -> AppResult<Vec<ModelInfo>> {
        Ok(vec![])
    }

    async fn complete(&self, _req: CompletionRequest) -> AppResult<CompletionResponse> {
        Err(AppError::Other("null provider".into()))
    }

    async fn complete_stream(
        &self,
        _req: CompletionRequest,
    ) -> AppResult<Box<dyn Stream<Item = AppResult<StreamChunk>> + Send + Unpin>> {
        Err(AppError::Other("null provider".into()))
    }

    async fn complete_with_tools(
        &self,
        _req: CompletionRequest,
        _tools: Vec<ToolDef>,
    ) -> AppResult<ToolCompletionResponse> {
        Err(AppError::Other("null provider".into()))
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let show_text = args.iter().any(|a| a == "--show-text");
    let files: Vec<String> = args.into_iter().filter(|a| a != "--show-text").collect();
    assert!(
        !files.is_empty(),
        "usage: ocr_release_batch [--show-text] <file> [<file> ...]"
    );
    println!(
        "probe-start panic_abort={} files={}",
        cfg!(panic = "abort"),
        files.len()
    );
    use std::io::Write as _;
    std::io::stdout().flush().expect("flush probe-start");

    let provider: Arc<dyn AiProvider> = Arc::new(NullProvider);
    let results = extract_text(&files, "unused", provider)
        .await
        .expect("the batch wrapper must return results, not abort");

    for result in &results {
        let prefix = if show_text {
            let head: String = result.text.chars().take(60).collect();
            format!(" text_prefix={head:?}")
        } else {
            String::new()
        };
        println!(
            "file={} page_count={} bytes={}{}",
            result.filename,
            result.page_count,
            result.text.len(),
            prefix
        );
    }
    println!("BATCH-COMPLETE files={}", results.len());
    std::io::stdout().flush().expect("flush sentinel");
}

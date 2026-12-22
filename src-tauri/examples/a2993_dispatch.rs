//! Test-only synthetic native dispatch driver; never calls the product run().
#![allow(dead_code, unused_imports)]
#[path = "../src/cleanup_drain.rs"]
mod cleanup_drain;
#[path = "../src/commands/mod.rs"]
mod commands;
#[path = "../src/conditions_remote.rs"]
mod conditions_remote;
#[path = "../src/content_remote.rs"]
mod content_remote;
#[path = "../src/corpus_export/mod.rs"]
mod corpus_export;
#[path = "../src/edit_coordinator.rs"]
mod edit_coordinator;
#[path = "../src/job_stages.rs"]
mod job_stages;
#[path = "../src/live_diarization.rs"]
mod live_diarization;
#[path = "../src/office_api_client.rs"]
mod office_api_client;
#[path = "../src/phi_safe_log.rs"]
mod phi_safe_log;
#[path = "../src/screen_capture.rs"]
mod screen_capture;
#[path = "../src/sharing_vocab_api/mod.rs"]
mod sharing_vocab_api;
#[path = "../src/state.rs"]
mod state;
#[path = "../src/sweeps.rs"]
mod sweeps;
#[path = "../src/sync_sparse_fields.rs"]
mod sync_sparse_fields;
#[path = "../src/templates_remote.rs"]
mod templates_remote;
#[path = "../src/testutil.rs"]
mod testutil;
#[cfg(desktop)]
#[path = "../src/tray.rs"]
mod tray;
#[path = "../src/user_dict_remote.rs"]
mod user_dict_remote;
#[path = "../src/vocab_remote.rs"]
mod vocab_remote;
static LOG_GUARD: std::sync::Mutex<Option<tracing_appender::non_blocking::WorkerGuard>> =
    std::sync::Mutex::new(None);
fn log_dir() -> std::path::PathBuf {
    let path = std::env::temp_dir().join("a2993-synthetic-logs");
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[cfg(test)]
#[path = "a2993_dispatch_cases.rs.inc"]
mod dispatch;

fn main() {
    #[cfg(test)]
    {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().app.windows.clear();
        let app = tauri::Builder::<tauri::Wry>::default()
            .build(context)
            .expect("synthetic no-window Wry app");
        println!("A2993 synthetic no-window Wry handle created; no product run()/installed app");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(dispatch::run(app.handle().clone()));
    }
    #[cfg(not(test))]
    panic!("test driver: compile with cargo rustc --example a2993_dispatch -- --cfg test");
}

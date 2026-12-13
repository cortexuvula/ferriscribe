// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(feature = "synthetic-native")]
    if rust_medical_assistant_lib::synthetic_native::launch::prepare().is_err() {
        // Static refusal only; no untrusted path/error or secret reaches output.
        eprintln!("STAGE19_ADMISSION_REFUSED");
        std::process::exit(4);
    }
    // Ordered shutdown/relaunch trampoline for exiting one-shot Maintenance
    // Restore Mode when `--restore-mode` was originally passed on argv:
    // waits for the exiting parent PID to release single-instance ownership
    // before spawning the platform launcher with `--restore-mode` stripped.
    // Runs BEFORE `run()` (zero leases, zero AppState, zero single-instance).
    if let Some(code) = rust_medical_assistant_lib::run_relaunch_trampoline_if_requested() {
        std::process::exit(code);
    }
    // Hidden pill diagnostic (smoke-matrix row 11): open the OCR progress
    // pill through the production path, log its real webview URL, exit.
    if std::env::args().any(|a| a == "--pill-selftest") {
        rust_medical_assistant_lib::pill_selftest();
    }
    // Headless screenshot-OCR trigger (Omarchy-style compositor/global
    // binding): delegate to the ALREADY-RUNNING instance via the
    // single-instance plugin instead of booting a second app shell.
    // Parses BEFORE `run()` — keychain/SQLCipher/webview must never be
    // double-initialized, and the cold-start rule (no running instance →
    // notify + nonzero exit) must not launch a full GUI either.
    if std::env::args().any(|a| a == "--capture-ocr") {
        #[cfg(feature = "synthetic-native")]
        if rust_medical_assistant_lib::synthetic_native::ownership::record_ocr_entry().is_err() {
            eprintln!("STAGE19_OCR_ENTRY_REFUSED");
            std::process::exit(4);
        }
        rust_medical_assistant_lib::delegate_capture_ocr();
    }
    rust_medical_assistant_lib::run();
}

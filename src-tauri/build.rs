fn main() {
    // Root cause of the Windows lib-test loader failure (0xC0000139
    // STATUS_ENTRYPOINT_NOT_FOUND before the harness starts, zero geometry):
    // tauri's DEFAULT `common-controls-v6` feature turns on muda 0.20's
    // comctl32 imports, including `TaskDialogIndirect`; tauri-build embeds the
    // Common-Controls v6 side-by-side dependency into the app BIN only
    // (embed-resource emits `cargo:rustc-link-arg-bins`), so cargo's test
    // executables carry no manifest at all. Without the v6 dependency the
    // Windows loader binds comctl32 5.82, which does not export
    // `TaskDialogIndirect`, and the process dies at import resolution.
    //
    // Fix: give TEST compilations the same manifest through linker flags.
    // Cargo activates dev-dependencies only when compiling tests/benches, and
    // the self dev-dependency in Cargo.toml turns `win-test-manifest` on
    // exactly then. The feature-gated PLAIN `cargo:rustc-link-arg` is the only
    // directive that covers the lib unit-test binary: `rustc-link-arg-tests`
    // reaches only `[[test]]` targets, and link args from dependency build
    // scripts never reach the parent (both verified against cargo 1.100 with
    // verbose link-arg tracing). The plain directive also reaches the app bin
    // in full `cargo test` runs, where the res-embedded manifest would then be
    // duplicated (CVTRES CVT1100: duplicate resource type:MANIFEST name:1) —
    // so in test compilations tauri-build's app manifest is skipped and the
    // linker flags below are the single manifest source. Release and
    // `cargo build` are untouched: the feature is off there, so
    // tauri_build::build() embeds the res manifest exactly as before.
    let manifest_for_tests = std::env::var_os("CARGO_FEATURE_WIN_TEST_MANIFEST").is_some();
    if manifest_for_tests {
        tauri_build::try_build(
            tauri_build::Attributes::new()
                .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest()),
        )
        .expect("failed to run tauri-build (test manifest configuration)");
    } else {
        tauri_build::build();
    }
    let target_os = std::env::var("CARGO_CFG_TARGET_OS");
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV");
    if manifest_for_tests
        && target_os.as_deref() == Ok("windows")
        && target_env.as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!(concat!(
            "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' ",
            "publicKeyToken='6595b64144ccf1df' language='*'", // foreman:allow — the 16-hex publicKeyToken is the well-known Microsoft Common-Controls identity, not a credential
        ));
    }
}

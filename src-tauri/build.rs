fn main() {
    tauri_build::build();

    // Cargo's test binaries never receive tauri-build's application manifest:
    // embed-resource emits `cargo:rustc-link-arg-bins`, which reaches only the
    // package's bin targets. The tray menu backend pulled in by tauri's
    // DEFAULT `common-controls-v6` feature (muda 0.20) statically imports
    // `TaskDialogIndirect` from comctl32.dll. Without the Common-Controls v6
    // side-by-side dependency in the process manifest, the Windows loader
    // binds comctl32 5.82, which does not export `TaskDialogIndirect`, so the
    // test process dies with STATUS_ENTRYPOINT_NOT_FOUND (0xC0000139) before
    // main — geometry never runs. The bundled app binary is unaffected because
    // tauri-build embeds this exact dependency into its manifest
    // (tauri-build/src/windows-app-manifest.xml). Declare the same dependency
    // for this package's test targets so the loader resolves comctl32 v6 for
    // them too. MSVC-only: the gnu toolchain has no link.exe manifest options.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS");
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV");
    if target_os.as_deref() == Ok("windows") && target_env.as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-tests=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-tests=/MANIFESTDEPENDENCY:type='win32' \
             name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
             processorArchitecture='*' publicKeyToken='6595b64144ccf1df' \
             language='*'"
        );
    }
}

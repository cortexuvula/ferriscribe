//! `ferriscribe-backup-verifier` — the dedicated one-shot verifier
//! binary (Stage06 B2b1). Finite work, then exit: no service listener,
//! no scheduler, no shell execution, no credential fallback.
//!
//! Invocation:
//!
//! ```text
//! ferriscribe-backup-verifier --config /absolute/protected/config.json \
//!                             [--snapshot-id <UUID>]
//! ```
//!
//! Contract highlights (enforced, not documented-only):
//! - `--config` must name an ABSOLUTE, EXISTING, protected file (owner
//!   uid, no group/other permissions, no symlink; secure-open + fstat).
//!   Invalid/missing config refusal precedes secret/work/network IO.
//! - No secret ever appears in argv, env, logs, Debug output or JSON
//!   summaries. The verifier token is read only from the config file.
//! - Production build accepts only checked HTTPS (`https://` origin in
//!   the config). There is NO runtime allow-insecure switch.
//! - The enabled entrypoint never touches the clinical OS keychain.
//! - Exit 0 for a completed run (including benign no-work); nonzero
//!   for any refused/failed work; 3 for a busy verifier state dir.
//!
//! ## `synthetic-verifier` feature (compile-time, test/synthetic only)
//!
//! The optional `synthetic-verifier` feature adds EXPLICIT fixture
//! adapters for synthetic builds: a loopback plaintext endpoint
//! override (`--synthetic-endpoint http://127.0.0.1:PORT`, loopback
//! hosts only) and an optional fixture-CA trust root
//! (`--synthetic-trust-root-ca <pem>`, full certificate AND hostname
//! validation stay on). These adapters change ONLY the IO trust
//! boundary; the discovery/pull/envelope/drill/journal/qualify logic
//! is the real production core, never compiled out and never
//! substituting successful outcomes. Default builds (no feature) have
//! no non-HTTPS path at all.

use std::path::PathBuf;

use medical_backup::verifier::{LoadedVerifier, RunStatus, VerifierConfig, VerifierTransport};

fn usage_refusal(msg: &str) -> ! {
    eprintln!(
        "ferriscribe-backup-verifier: {msg}\n\
         usage: ferriscribe-backup-verifier --config <absolute-existing-file> \
         [--snapshot-id <UUID>]"
    );
    std::process::exit(2);
}

struct Args {
    config: PathBuf,
    snapshot_id: Option<String>,
    #[cfg(feature = "synthetic-verifier")]
    synthetic_endpoint: Option<String>,
    #[cfg(feature = "synthetic-verifier")]
    synthetic_trust_root: Option<PathBuf>,
}

/// Strict argv parsing: unknown flags, duplicate flags, relative
/// config paths and non-UUID snapshot ids all refuse BEFORE any file
/// or network IO. No secret may be passed on the command line.
fn parse_args() -> Args {
    let mut config: Option<PathBuf> = None;
    let mut snapshot_id: Option<String> = None;
    #[cfg(feature = "synthetic-verifier")]
    let mut synthetic_endpoint: Option<String> = None;
    #[cfg(feature = "synthetic-verifier")]
    let mut synthetic_trust_root: Option<PathBuf> = None;

    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" => {
                if config.is_some() {
                    usage_refusal("--config given twice");
                }
                let Some(v) = it.next() else {
                    usage_refusal("--config requires a value");
                };
                let p = PathBuf::from(&v);
                if !p.is_absolute() {
                    usage_refusal("--config must be an absolute path");
                }
                config = Some(p);
            }
            "--snapshot-id" => {
                if snapshot_id.is_some() {
                    usage_refusal("--snapshot-id given twice");
                }
                let Some(v) = it.next() else {
                    usage_refusal("--snapshot-id requires a value");
                };
                if uuid::Uuid::parse_str(&v).is_err() {
                    usage_refusal("--snapshot-id must be a UUID");
                }
                snapshot_id = Some(v);
            }
            #[cfg(feature = "synthetic-verifier")]
            "--synthetic-endpoint" => {
                if synthetic_endpoint.is_some() {
                    usage_refusal("--synthetic-endpoint given twice");
                }
                let Some(v) = it.next() else {
                    usage_refusal("--synthetic-endpoint requires a value");
                };
                // Loopback-only adapter: refuse anything else at argv
                // parse time, before any IO.
                let parsed = reqwest::Url::parse(&v)
                    .unwrap_or_else(|_| usage_refusal("--synthetic-endpoint is not a URL"));
                let host_ok = matches!(
                    parsed.host_str(),
                    Some("127.0.0.1") | Some("::1") | Some("localhost")
                );
                if parsed.scheme() != "http" || !host_ok {
                    usage_refusal(
                        "--synthetic-endpoint accepts plaintext loopback hosts only \
                         (synthetic fixture adapter)",
                    );
                }
                synthetic_endpoint = Some(v);
            }
            #[cfg(feature = "synthetic-verifier")]
            "--synthetic-trust-root-ca" => {
                if synthetic_trust_root.is_some() {
                    usage_refusal("--synthetic-trust-root-ca given twice");
                }
                let Some(v) = it.next() else {
                    usage_refusal("--synthetic-trust-root-ca requires a value");
                };
                let p = PathBuf::from(&v);
                if !p.is_absolute() {
                    usage_refusal("--synthetic-trust-root-ca must be an absolute path");
                }
                synthetic_trust_root = Some(p);
            }
            #[cfg(not(feature = "synthetic-verifier"))]
            "--synthetic-endpoint" | "--synthetic-trust-root-ca" => {
                usage_refusal(&format!(
                    "{arg} is a synthetic-verifier feature flag — this production build has \
                     no non-HTTPS path"
                ));
            }
            other => {
                usage_refusal(&format!("unknown argument {other:?}"));
            }
        }
    }
    let Some(config) = config else {
        usage_refusal("--config is required (no default path exists)");
    };
    Args {
        config,
        snapshot_id,
        #[cfg(feature = "synthetic-verifier")]
        synthetic_endpoint,
        #[cfg(feature = "synthetic-verifier")]
        synthetic_trust_root,
    }
}

fn main() {
    let args = parse_args();

    // Synthetic self-sandbox (macOS only, `synthetic-verifier` builds
    // only): when the launcher binds a policy through
    // FERRISCRIBE_VERIFIER_SANDBOX_POLICY, validate the binding
    // (fail-closed on ANY hash mismatch) and apply the generated
    // narrow profile IN-PROCESS — before any secret/work/network IO.
    // macOS 26 cannot use `sandbox-exec` for a narrow-read profile
    // (dyld shared-cache mapping aborts; see launcher.rs docs), so the
    // profile is applied via sandbox_init after this process's own
    // dyld boot. Production (non-synthetic) builds have no such path
    // and ignore the variable entirely.
    #[cfg(all(feature = "synthetic-verifier", target_os = "macos"))]
    {
        use medical_backup::launcher::LauncherPolicy;
        if let Ok(policy_path) = std::env::var(LauncherPolicy::SANDBOX_POLICY_ENV) {
            let refuse_sandbox = |msg: String| -> ! {
                eprintln!("ferriscribe-backup-verifier: sandbox refused: {msg}");
                std::process::exit(2);
            };
            let raw = std::fs::read_to_string(&policy_path)
                .unwrap_or_else(|e| refuse_sandbox(format!("policy read failed: {e}")));
            let policy = LauncherPolicy::from_strict_json(&raw)
                .unwrap_or_else(|e| refuse_sandbox(format!("policy refused: {e}")));
            policy
                .validate_binding(std::path::Path::new(&policy_path))
                .unwrap_or_else(|e| refuse_sandbox(format!("binding refused: {e}")));
            policy
                .apply_self_sandbox()
                .unwrap_or_else(|e| refuse_sandbox(format!("self-sandbox refused: {e}")));
        }
    }

    // Protected config + key load. Refusal precedes work/network IO.
    let loaded = match LoadedVerifier::load_checked(&args.config) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("ferriscribe-backup-verifier: config load refused: {e}");
            std::process::exit(2);
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ferriscribe-backup-verifier: runtime: {e}");
            std::process::exit(1);
        }
    };

    let summary = runtime.block_on(async {
        // Transport: production HTTPS from the protected config, or the
        // compile-time synthetic adapters (loopback/fixture-CA) — the
        // IO trust boundary ONLY; the run core is identical.
        #[allow(unused_mut)]
        let mut cfg_view: VerifierConfig = loaded.cfg.clone();
        #[cfg(feature = "synthetic-verifier")]
        if let Some(endpoint) = &args.synthetic_endpoint {
            // Identity fields stay from the protected config; only the
            // endpoint origin is the explicit synthetic adapter.
            cfg_view.target_url = endpoint.clone();
        }
        let transport = {
            #[cfg(feature = "synthetic-verifier")]
            {
                match (&args.synthetic_endpoint, &args.synthetic_trust_root) {
                    (Some(_), Some(ca)) => {
                        VerifierTransport::from_config_with_trust_root(&cfg_view, ca)
                    }
                    (Some(_), None) => VerifierTransport::loopback_test(
                        &cfg_view.target_url,
                        &cfg_view.verifier_token,
                    ),
                    (None, Some(ca)) => {
                        VerifierTransport::from_config_with_trust_root(&cfg_view, ca)
                    }
                    (None, None) => VerifierTransport::from_config(&cfg_view),
                }
            }
            #[cfg(not(feature = "synthetic-verifier"))]
            {
                VerifierTransport::from_config(&cfg_view)
            }
        };
        let transport = match transport {
            Ok(t) => t,
            Err(e) => {
                eprintln!("ferriscribe-backup-verifier: transport refused: {e}");
                std::process::exit(2);
            }
        };
        medical_backup::verifier::run_verifier_once(
            &loaded,
            &transport,
            args.snapshot_id.as_deref(),
        )
        .await
    });

    // PHI-free public summary on stdout; secrets never appear here.
    let text = serde_json::to_string_pretty(&summary)
        .unwrap_or_else(|_| "{\"status\":\"failed\"}".to_string());
    println!("{text}");
    let code = summary.exit_code();
    if code != 0 {
        eprintln!(
            "ferriscribe-backup-verifier: run did not complete cleanly (status {:?}, exit {code})",
            summary.status
        );
    }
    let _ = RunStatus::Completed; // vocabulary import anchor
    std::process::exit(code);
}

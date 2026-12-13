//! `ferriscribe-backup-verifier` — the dedicated one-shot verifier
//! binary (Stage06 B2b1). Finite work, then exit: no service listener,
//! no scheduler, no shell execution, no credential fallback.
//!
//! Invocation:
//!
//! ```text
//! ferriscribe-backup-verifier --config /absolute/protected/config.json \
//!                             [--snapshot-id <SNAPSHOT_ID>]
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
         [--snapshot-id <SNAPSHOT_ID>]"
    );
    std::process::exit(2);
}

#[derive(Debug, PartialEq, Eq)]
struct Args {
    config: PathBuf,
    snapshot_id: Option<String>,
    #[cfg(feature = "synthetic-verifier")]
    synthetic_endpoint: Option<String>,
    #[cfg(feature = "synthetic-verifier")]
    synthetic_trust_root: Option<PathBuf>,
}

/// Validate a snapshot ID locally without depending on external module edits.
/// Accepts real `snap-YYYYMMDDTHHMMSSZ-<6hex>` IDs as well as UUIDs, while
/// rejecting empty strings, >64 chars, path traversal/separators, and the
/// reserved `blobs` directory name (case-insensitively).
fn is_valid_snapshot_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && !id.eq_ignore_ascii_case("blobs")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Strict argv parsing: unknown flags, duplicate flags, relative
/// config paths and invalid snapshot ids all refuse BEFORE any file
/// or network IO. No secret may be passed on the command line.
fn parse_args() -> Args {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    parse_args_from(&raw).unwrap_or_else(|msg| usage_refusal(&msg))
}

fn parse_args_from(args: &[String]) -> Result<Args, String> {
    let mut config: Option<PathBuf> = None;
    let mut snapshot_id: Option<String> = None;
    #[cfg(feature = "synthetic-verifier")]
    let mut synthetic_endpoint: Option<String> = None;
    #[cfg(feature = "synthetic-verifier")]
    let mut synthetic_trust_root: Option<PathBuf> = None;

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" => {
                if config.is_some() {
                    return Err("--config given twice".into());
                }
                let Some(v) = it.next() else {
                    return Err("--config requires a value".into());
                };
                let p = PathBuf::from(v);
                if !p.is_absolute() {
                    return Err("--config must be an absolute path".into());
                }
                config = Some(p);
            }
            "--snapshot-id" => {
                if snapshot_id.is_some() {
                    return Err("--snapshot-id given twice".into());
                }
                let Some(v) = it.next() else {
                    return Err("--snapshot-id requires a value".into());
                };
                if !is_valid_snapshot_id(v) {
                    return Err(
                        "--snapshot-id must be 1..=64 ASCII letters, digits, '-' or '_' (not 'blobs')"
                            .into(),
                    );
                }
                snapshot_id = Some(v.clone());
            }
            #[cfg(feature = "synthetic-verifier")]
            "--synthetic-endpoint" => {
                if synthetic_endpoint.is_some() {
                    return Err("--synthetic-endpoint given twice".into());
                }
                let Some(v) = it.next() else {
                    return Err("--synthetic-endpoint requires a value".into());
                };
                // Loopback-only adapter: refuse anything else at argv
                // parse time, before any IO.
                let parsed = reqwest::Url::parse(v)
                    .map_err(|_| "--synthetic-endpoint is not a URL".to_string())?;
                let host_ok = matches!(
                    parsed.host_str(),
                    Some("127.0.0.1") | Some("::1") | Some("localhost")
                );
                if parsed.scheme() != "http" || !host_ok {
                    return Err(
                        "--synthetic-endpoint accepts plaintext loopback hosts only \
                         (synthetic fixture adapter)"
                            .into(),
                    );
                }
                synthetic_endpoint = Some(v.clone());
            }
            #[cfg(feature = "synthetic-verifier")]
            "--synthetic-trust-root-ca" => {
                if synthetic_trust_root.is_some() {
                    return Err("--synthetic-trust-root-ca given twice".into());
                }
                let Some(v) = it.next() else {
                    return Err("--synthetic-trust-root-ca requires a value".into());
                };
                let p = PathBuf::from(v);
                if !p.is_absolute() {
                    return Err("--synthetic-trust-root-ca must be an absolute path".into());
                }
                synthetic_trust_root = Some(p);
            }
            #[cfg(not(feature = "synthetic-verifier"))]
            "--synthetic-endpoint" | "--synthetic-trust-root-ca" => {
                return Err(format!(
                    "{arg} is a synthetic-verifier feature flag — this production build has \
                     no non-HTTPS path"
                ));
            }
            other => {
                return Err(format!("unknown argument {other:?}"));
            }
        }
    }
    let Some(config) = config else {
        return Err("--config is required (no default path exists)".into());
    };
    Ok(Args {
        config,
        snapshot_id,
        #[cfg(feature = "synthetic-verifier")]
        synthetic_endpoint,
        #[cfg(feature = "synthetic-verifier")]
        synthetic_trust_root,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn snapshot_id_validator_accepts_real_snapshot_ids_and_uuids() {
        assert!(is_valid_snapshot_id("snap-20260909T123456Z-a1b2c3"));
        assert!(is_valid_snapshot_id("snap_20260909T123456Z_00ff99"));
        assert!(is_valid_snapshot_id("0f0e0d0c-0b0a-4901-8201-030405060708"));
        assert!(is_valid_snapshot_id(&"a".repeat(64)));
    }

    #[test]
    fn snapshot_id_validator_rejects_empty_overlong_blobs_and_traversal() {
        for bad in [
            "",
            &"a".repeat(65),
            "blobs",
            "BLOBS",
            "Blobs",
            "..",
            ".",
            "../snap-1",
            "snap/1",
            "snap\\1",
            "./snap-1",
            "snap 1",
            "snap\0id",
            "snap.json",
        ] {
            assert!(
                !is_valid_snapshot_id(bad),
                "expected snapshot id {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn parse_args_accepts_real_snapshot_id() {
        let abs = if cfg!(windows) {
            r"C:\ferriscribe\verifier.json"
        } else {
            "/etc/ferriscribe/verifier.json"
        };
        let parsed = parse_args_from(&s(&[
            "--config",
            abs,
            "--snapshot-id",
            "snap-20260909T123456Z-a1b2c3",
        ]))
        .expect("real snapshot ID must be accepted");
        assert_eq!(parsed.config, PathBuf::from(abs));
        assert_eq!(
            parsed.snapshot_id.as_deref(),
            Some("snap-20260909T123456Z-a1b2c3")
        );
    }

    #[test]
    fn parse_args_rejects_traversal_blobs_overlong_and_bad_flags() {
        let abs = if cfg!(windows) {
            r"C:\ferriscribe\verifier.json"
        } else {
            "/etc/ferriscribe/verifier.json"
        };
        for bad_id in ["../evil", "blobs", "BLOBS", "", &"x".repeat(65)] {
            let err = parse_args_from(&s(&["--config", abs, "--snapshot-id", bad_id]))
                .expect_err("invalid snapshot ID must be rejected");
            assert!(err.contains("--snapshot-id"), "unexpected err: {err}");
        }
        assert!(
            parse_args_from(&s(&["--config", "relative/config.json"]))
                .unwrap_err()
                .contains("absolute")
        );
        assert!(
            parse_args_from(&s(&[
                "--config",
                abs,
                "--snapshot-id",
                "snap-1",
                "--snapshot-id",
                "snap-2"
            ]))
            .unwrap_err()
            .contains("given twice")
        );
        assert!(
            parse_args_from(&s(&["--config", abs, "--unknown"]))
                .unwrap_err()
                .contains("unknown argument")
        );
        assert!(
            parse_args_from(&s(&[]))
                .unwrap_err()
                .contains("--config is required")
        );
    }
}

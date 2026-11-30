//! `ferriscribe-verifier-launcher` — fail-closed launcher binary for
//! the native verifier (Stage06 B2b1).
//!
//! Usage (synthetic qualification path):
//!
//! ```text
//! ferriscribe-verifier-launcher --policy /absolute/launcher-policy.json
//! ```
//!
//! Behavior: parse the strict policy; validate EVERY pinned hash
//! (verifier binary, verifier config, policy self-hash) fail-closed;
//! verify the generated narrow sandbox profile compiles; execute the
//! pinned verifier binary with the pinned args, binding the policy to
//! the synthetic build via FERRISCRIBE_VERIFIER_SANDBOX_POLICY (the
//! `synthetic-verifier` build validates the binding itself and applies
//! the profile in-process via sandbox_init — `sandbox-exec` cannot
//! start a binary under a narrow-read profile on macOS 26; see
//! medical_backup::launcher docs); propagate the verifier's exit code.
//! On ANY validation failure: refuse (exit 2) and start nothing.
//!
//! The WRITER authors and builds this launcher but does NOT execute
//! the native verifier through it: native execution happens only after
//! independent exact-byte qualification of launcher/policy/build/
//! entrypoint in the SAME-card review.

use std::path::PathBuf;

fn refuse(msg: &str) -> ! {
    eprintln!("ferriscribe-verifier-launcher: {msg}");
    std::process::exit(2);
}

fn main() {
    let mut policy_path: Option<PathBuf> = None;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--policy" => {
                if policy_path.is_some() {
                    refuse("--policy given twice");
                }
                let Some(v) = it.next() else {
                    refuse("--policy requires a value");
                };
                let p = PathBuf::from(&v);
                if !p.is_absolute() {
                    refuse("--policy must be an absolute path");
                }
                policy_path = Some(p);
            }
            other => refuse(&format!("unknown argument {other:?}")),
        }
    }
    let Some(policy_path) = policy_path else {
        refuse("--policy is required");
    };
    let raw = match std::fs::read_to_string(&policy_path) {
        Ok(r) => r,
        Err(e) => refuse(&format!("policy read failed: {e}")),
    };
    let policy = match medical_backup::launcher::LauncherPolicy::from_strict_json(&raw) {
        Ok(p) => p,
        Err(e) => refuse(&format!("policy refused: {e}")),
    };
    // Fail-closed binding validation (hash mismatches start nothing).
    if let Err(e) = policy.validate_binding(&policy_path) {
        refuse(&format!("binding refused: {e}"));
    }
    let cmd = match policy.build_command(&policy_path) {
        Ok(c) => c,
        Err(e) => refuse(&format!("command build refused: {e}")),
    };
    // Execute the pinned binary with the policy bound through the
    // documented env variable (self-sandbox in the synthetic build).
    // This is the ONLY native execution path, gated on the validated
    // binding above.
    let (prog, args) = cmd.split_first().expect("non-empty command");
    let status = match std::process::Command::new(prog)
        .args(args)
        .env(
            medical_backup::launcher::LauncherPolicy::SANDBOX_POLICY_ENV,
            &policy_path,
        )
        .status()
    {
        Ok(s) => s,
        Err(e) => refuse(&format!("pinned verifier failed to start: {e}")),
    };
    std::process::exit(status.code().unwrap_or(1));
}

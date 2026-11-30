//! Fail-closed synthetic launcher + policy for the native verifier
//! (Stage06 B2b1). Authored and BUILT here; the native launcher path
//! is executed only after independent exact-byte qualification of the
//! launcher/policy/build/entrypoint (SAME-card Codie review), never by
//! the writer.
//!
//! # What the launcher is
//!
//! A launcher policy JSON pins, by exact SHA-256:
//! - the verifier BINARY it may start,
//! - the verifier CONFIG file,
//! - the launcher policy file itself (self-hash over the canonical
//!   form with the digest field zeroed),
//!
//! and declares:
//! - one owned SYNTHETIC ROOT (read+write allowed below it only),
//! - a fixed LOOPBACK endpoint allowlist (synthetic runs),
//! - explicit allowlisted system runtime paths (harmless required
//!   dylibs/runtime), never broad user data,
//! - everything else DENIED: filesystem writes outside the synthetic
//!   root, unintended outbound network, listen sockets, IPC and
//!   credential paths.
//!
//! On validation failure of ANY pinned hash/path/endpoint the launcher
//! refuses (fail closed) and starts nothing. On success it applies a
//! narrow deny-default sandbox policy IN-PROCESS via
//! `sandbox_init` (libsystem_sandbox, flags=0) AFTER dyld boot, then
//! executes the pinned binary. (`sandbox-exec` is deliberately NOT
//! used: on macOS 26.x any narrow-read `sandbox-exec` profile aborts
//! in dyld's shared-cache path check — empirically established, crash
//! report archived in stage06 evidence — and `(with no-sandbox)`
//! removes confinement entirely. In-process `sandbox_init` after dyld
//! boot is the narrow mechanism that works; the profile text is
//! generated from the policy, not hand-maintained.)
//!
//! # Honesty boundaries (explicit)
//!
//! - Same-UID mode-0600 directories are NOT production
//!   separate-principal isolation. The launcher demonstrates an
//!   isolated synthetic principal-ROLE on the same UID; native
//!   different-UID/different-host deployment is the provisioning
//!   runbook's production contract, not something this code proves.
//! - HOME/TMPDIR labels alone are insufficient and are never treated
//!   as isolation here.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use std::path::{Path, PathBuf};

/// Launcher policy schema version.
pub const LAUNCHER_POLICY_VERSION: u32 = 1;

/// Typed launcher refusals (fail-closed).
#[derive(Debug, thiserror::Error)]
pub enum LauncherError {
    #[error("launcher refused: {0}")]
    Refused(String),
    #[error("launcher I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// One pinned artifact: absolute path + exact SHA-256.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinnedPath {
    pub path: String,
    pub sha256: String,
}

/// The synthetic launcher policy v1 (strict JSON).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LauncherPolicy {
    pub version: u32,
    pub kind: String,
    /// The verifier binary (pinned by hash).
    pub verifier_binary: PinnedPath,
    /// The verifier config (pinned by hash).
    pub verifier_config: PinnedPath,
    /// The policy file's own pinned hash (self-binding).
    pub policy_sha256: String,
    /// The single owned synthetic root: the ONLY tree with read+write.
    pub synthetic_root: String,
    /// Fixed loopback endpoint allowlist (host:port, loopback only).
    pub allowed_endpoints: Vec<String>,
    /// Harmless required system runtime paths (read-only allowlist).
    pub allowed_system_paths: Vec<String>,
    /// The verifier args passed through (only --config/--snapshot-id
    /// vocabulary is permitted).
    pub verifier_args: Vec<String>,
}

fn sha256_file(path: &Path) -> Result<String, LauncherError> {
    let bytes = std::fs::read(path)?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

fn is_loopback_endpoint(ep: &str) -> bool {
    // host:port with a loopback host.
    let Some((host, port)) = ep.rsplit_once(':') else {
        return false;
    };
    if port.parse::<u16>().is_err() {
        return false;
    }
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

impl LauncherPolicy {
    /// Parse strict JSON (duplicate keys rejected).
    pub fn from_strict_json(raw: &str) -> Result<Self, LauncherError> {
        crate::remote_retention::reject_duplicate_keys(raw)
            .map_err(|e| LauncherError::Refused(format!("launcher policy duplicates: {e}")))?;
        let p: LauncherPolicy = serde_json::from_str(raw).map_err(|e| {
            LauncherError::Refused(format!("launcher policy json (strict v1): {e}"))
        })?;
        p.validate_shape()?;
        Ok(p)
    }

    fn validate_shape(&self) -> Result<(), LauncherError> {
        let refuse = |m: &str| LauncherError::Refused(m.to_string());
        if self.version != LAUNCHER_POLICY_VERSION {
            return Err(refuse("unsupported launcher policy version"));
        }
        if self.kind != "synthetic-verifier-launcher" {
            return Err(refuse("launcher policy kind mismatch"));
        }
        for (name, pin) in [
            ("verifier_binary", &self.verifier_binary),
            ("verifier_config", &self.verifier_config),
        ] {
            if !Path::new(&pin.path).is_absolute() {
                return Err(refuse(&format!("{name} path must be absolute")));
            }
            if pin.sha256.len() != 64
                || !pin
                    .sha256
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
            {
                return Err(refuse(&format!("{name} sha256 must be 64 lower hex")));
            }
        }
        if self.policy_sha256.len() != 64
            || !self
                .policy_sha256
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        {
            return Err(refuse("policy_sha256 must be 64 lower hex"));
        }
        if !Path::new(&self.synthetic_root).is_absolute() {
            return Err(refuse("synthetic_root must be absolute"));
        }
        for bad in ["/tmp", "/private/tmp", "/var/tmp"] {
            if self.synthetic_root == bad || self.synthetic_root.starts_with(&format!("{bad}/")) {
                return Err(refuse(
                    "synthetic_root must be an explicitly owned fixture root — not an \
                     ambient temp tree (TMPDIR labels are insufficient isolation)",
                ));
            }
        }
        if let Ok(home) = std::env::var("HOME")
            && self.synthetic_root == home
        {
            return Err(refuse(
                "synthetic_root must be a dedicated fixture root — the ambient home \
                 directory itself is never a synthetic root",
            ));
        }
        if self.allowed_endpoints.is_empty()
            || !self
                .allowed_endpoints
                .iter()
                .all(|e| is_loopback_endpoint(e))
        {
            return Err(refuse(
                "allowed_endpoints must be non-empty loopback host:port entries",
            ));
        }
        // Verifier-args vocabulary: only the pinned-binary production
        // flags. A flag's POSITIONAL VALUE (the path after --config, the
        // point after --snapshot-id) is not vocabulary — but --config's
        // value must be EXACTLY the pinned config path: the launcher can
        // never point the verifier at a different config.
        let mut expect_value_of: Option<&str> = None;
        for arg in &self.verifier_args {
            if let Some(flag) = expect_value_of {
                if flag == "--config" && arg != &self.verifier_config.path {
                    return Err(refuse(
                        "--config value must be exactly the pinned verifier config path",
                    ));
                }
                if arg.starts_with("--") {
                    return Err(refuse(&format!(
                        "verifier_args carries a non-production vocabulary token: {arg:?}"
                    )));
                }
                expect_value_of = None;
                continue;
            }
            if arg == "--config" || arg == "--snapshot-id" {
                expect_value_of = Some(arg.as_str());
            } else if let Some(v) = arg.strip_prefix("--config=") {
                if v != self.verifier_config.path {
                    return Err(refuse(
                        "--config= value must be exactly the pinned verifier config path",
                    ));
                }
            } else {
                return Err(refuse(&format!(
                    "verifier_args carries a non-production vocabulary token: {arg:?}"
                )));
            }
        }
        if expect_value_of.is_some() {
            return Err(refuse("verifier_args ends with a flag missing its value"));
        }
        Ok(())
    }

    /// Validate the policy against the ACTUAL files: every pinned hash
    /// must match byte-exactly (binary and config), and the policy's
    /// self-hash must match the canonical serialization of the policy
    /// with the `policy_sha256` field zeroed (a JSON document cannot
    /// contain its own hash; the zeroed-digest canonical form is the
    /// fixed reference bytes). Any mismatch refuses (fail closed) —
    /// the launcher starts nothing.
    pub fn validate_binding(&self, policy_path: &Path) -> Result<(), LauncherError> {
        let refuse = |m: String| Err(LauncherError::Refused(m));
        for (name, pin) in [
            ("verifier binary", &self.verifier_binary),
            ("verifier config", &self.verifier_config),
        ] {
            let p = Path::new(&pin.path);
            if !p.is_file() {
                return refuse(format!(
                    "{name} is not an existing file: pinned path missing"
                ));
            }
            let actual = sha256_file(p)?;
            if actual != pin.sha256 {
                return refuse(format!(
                    "{name} hash mismatch — pinned {pin:?} vs actual — refusing to start \
                     anything (fail closed)"
                ));
            }
        }
        // Self-integrity: recompute the zeroed-digest canonical form of
        // THIS parsed policy; it must equal the stored self-hash AND the
        // file on disk must parse to this exact policy (the caller
        // constructed `self` from those bytes). Tampering with any other
        // field changes the canonical form and refuses.
        let mut zeroed = self.clone();
        zeroed.policy_sha256 = "0".repeat(64);
        let canonical = serde_json::to_vec_pretty(&zeroed).map_err(|e| {
            LauncherError::Refused(format!("launcher policy canonical encode: {e}"))
        })?;
        let expected_self = hex::encode(Sha256::digest(&canonical));
        if expected_self != self.policy_sha256 {
            return refuse(
                "launcher policy self-hash mismatch — the policy bytes do not match their \
                 recorded digest (zeroed-digest canonical form)"
                    .into(),
            );
        }
        // Bind `self` to the actual file: the policy on disk must parse
        // to exactly this policy (same pins/root/endpoints/args), so a
        // swapped policy file cannot validate against stale in-memory
        // state.
        let disk: LauncherPolicy = serde_json::from_slice(&std::fs::read(policy_path)?)
            .map_err(|e| LauncherError::Refused(format!("launcher policy file unreadable: {e}")))?;
        if disk.verifier_binary.path != self.verifier_binary.path
            || disk.verifier_binary.sha256 != self.verifier_binary.sha256
            || disk.verifier_config.path != self.verifier_config.path
            || disk.verifier_config.sha256 != self.verifier_config.sha256
            || disk.policy_sha256 != self.policy_sha256
            || disk.synthetic_root != self.synthetic_root
            || disk.allowed_endpoints != self.allowed_endpoints
            || disk.allowed_system_paths != self.allowed_system_paths
            || disk.verifier_args != self.verifier_args
        {
            return refuse("launcher policy file does not match the policy being validated".into());
        }
        Ok(())
    }

    /// Generate the narrow macOS Seatbelt profile implementing the
    /// policy: deny by default; EVERYTHING under the synthetic root
    /// readable+writable; the pinned binary/config readable; explicit
    /// harmless system runtime paths readable; METADATA on exactly the
    /// synthetic root's own canonical component chain (the verifier's
    /// protected-config check canonicalizes `state_dir` and stats every
    /// canonical ancestor — without these allowances the verifier fails
    /// closed at config load under its own launcher policy, J8 round-1
    /// blocker); network confined to the loopback allowlist (outbound
    /// only); file-write outside the root, listen sockets, process
    /// execution, mach/IPC and credential paths all denied.
    ///
    /// # How this profile is applied on macOS 26 (IMPORTANT)
    ///
    /// `sandbox-exec -f <profile> <binary>` CANNOT start any binary
    /// under a narrow-read profile on macOS 26.6.2: the exec'd
    /// process's dyld performs a PATHLESS `file-read*` check while
    /// mapping the shared dyld cache (`dyld4::CacheFinder`), which
    /// only an UNFILTERED `(allow file-read*)` rule satisfies; a
    /// filtered allow cannot match it and dyld ABORTS
    /// (`ignition_halt`, SIGABRT — crash evidence archived under
    /// stage06/evidence). The only unfiltered-read escape hatch,
    /// `(with no-sandbox)`, removes confinement from the child
    /// entirely and is rejected. Therefore the profile is applied
    /// IN-PROCESS via `sandbox_init`
    /// (see [`LauncherPolicy::apply_self_sandbox`]) AFTER dyld boot,
    /// and no further process execution happens under it
    /// (`process-exec` stays denied). On non-macOS there is no
    /// equivalent — the caller refuses (honest platform limit).
    pub fn sandbox_profile(&self) -> Result<String, LauncherError> {
        if !cfg!(target_os = "macos") {
            return Err(LauncherError::Refused(
                "no supported native sandbox mechanism on this platform — refusing to \\
                 pretend (honest platform limit)"
                    .into(),
            ));
        }
        let mut allow_read = String::new();
        // The pinned binary and config are policy-bound readable inputs.
        allow_read.push_str(&format!(
            "(allow file-read* (literal \"{}\"))\n",
            self.verifier_binary.path
        ));
        allow_read.push_str(&format!(
            "(allow file-read* (literal \"{}\"))\n",
            self.verifier_config.path
        ));
        for p in &self.allowed_system_paths {
            allow_read.push_str(&format!("(allow file-read* (subpath \"{p}\"))\n"));
        }
        // Ancestor METADATA allowances (J8 round-1 blocker repair): the
        // verifier's `check_protected_state_dir` canonicalizes state_dir
        // and lstats EVERY canonical ancestor from `/` down; under
        // deny-default those ancestor stats fail EPERM and the verifier
        // refuses at CONFIG LOAD inside its own launcher policy. Allow
        // `file-read-metadata` on EXACTLY the synthetic root's component
        // chain — LITERAL paths, metadata sub-operation only: no
        // directory listing, no file reads, no broad user-data access
        // (a subpath rule here would re-open the tree the profile
        // exists to confine).
        let mut ancestor_meta = String::new();
        let mut cur = PathBuf::from("/");
        for comp in Path::new(&self.synthetic_root).components() {
            if let std::path::Component::Normal(name) = comp {
                ancestor_meta.push_str(&format!(
                    "(allow file-read-metadata (literal \"{}\"))\n",
                    cur.display()
                ));
                cur.push(name);
            }
        }
        let mut net = String::new();
        for ep in &self.allowed_endpoints {
            let (host, port) = ep.rsplit_once(':').expect("validated shape");
            // SBPL `remote ip` accepts only `*` or `localhost` as the
            // host literal; validated loopback endpoints map to
            // "localhost" (both 127.0.0.1 and ::1 are loopback).
            let _ = host;
            net.push_str(&format!(
                "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
            ));
        }
        Ok(format!(
            "(version 1)\n\
             (deny default)\n\
             ;; generated from the pinned launcher policy — deny by default\n\
             (allow file-read* (subpath \"{}\"))\n\
             (allow file-write* (subpath \"{}\"))\n\
             {allow_read}\
             {ancestor_meta}\
             {net}\
             ;; credential + IPC surfaces are never allowlisted\n\
             (deny file-read* (subpath \"/Library/Keychains\"))\n\
             (deny mach-lookup)\n\
             ",
            self.synthetic_root, self.synthetic_root
        ))
    }

    /// Apply this policy's generated profile to the CURRENT process via
    /// `sandbox_init` (macOS). Called by the `synthetic-verifier` build
    /// of the verifier binary at startup (after argv parse, before any
    /// secret/work/network IO) and by the J7 library probe — the dyld
    /// bootstrap has already happened, so the narrow read policy is
    /// enforceable. Fail-closed: any profile compile error refuses.
    #[cfg(target_os = "macos")]
    pub fn apply_self_sandbox(&self) -> Result<(), LauncherError> {
        #[allow(non_camel_case_types)]
        type CChar = std::os::raw::c_char;
        // Edition 2024: extern blocks must be `unsafe extern`, and the
        // imported C function itself is unsafe (raw pointers).
        unsafe extern "C" {
            unsafe fn sandbox_init(
                profile: *const CChar,
                flags: u64,
                errorbuf: *mut *mut CChar,
            ) -> std::os::raw::c_int;
        }
        const SANDBOX_NO_FLAGS: u64 = 0;
        let profile = self.sandbox_profile()?;
        let cprofile = std::ffi::CString::new(profile)
            .map_err(|e| LauncherError::Refused(format!("profile string: {e}")))?;
        let mut errbuf: *mut CChar = std::ptr::null_mut();
        // SAFETY: cprofile is a valid NUL-terminated C string for the
        // duration of the call; errbuf is an out-pointer libsandbox
        // writes a diagnostic into.
        let rc = unsafe { sandbox_init(cprofile.as_ptr(), SANDBOX_NO_FLAGS, &mut errbuf) };
        if rc != 0 {
            let msg = if errbuf.is_null() {
                "unknown profile error".to_string()
            } else {
                // SAFETY: errbuf is a NUL-terminated C string owned by
                // libsandbox; read-only conversion before return.
                unsafe {
                    std::ffi::CStr::from_ptr(errbuf)
                        .to_string_lossy()
                        .into_owned()
                }
            };
            return Err(LauncherError::Refused(format!(
                "self-sandbox profile refused by the OS: {msg}"
            )));
        }
        Ok(())
    }

    /// Env variable through which the launcher binds the policy to the
    /// synthetic verifier build (self-sandbox activation). Production
    /// (non-synthetic) builds ignore it entirely.
    pub const SANDBOX_POLICY_ENV: &'static str = "FERRISCRIBE_VERIFIER_SANDBOX_POLICY";

    /// Build the launcher command for the pinned verifier binary.
    /// Returned, not executed: the writer compiles this launcher; native
    /// execution happens only after independent qualification.
    ///
    /// On macOS 26 the command is the pinned binary + pinned args; the
    /// launcher additionally sets [`LauncherPolicy::SANDBOX_POLICY_ENV`]
    /// to the policy path so the `synthetic-verifier` build validates
    /// the binding and applies the generated profile in-process (see
    /// [`LauncherPolicy::sandbox_profile`] for why `sandbox-exec`
    /// cannot be used on this OS).
    pub fn build_command(&self, policy_path: &Path) -> Result<Vec<String>, LauncherError> {
        self.validate_binding(policy_path)?;
        // Fail closed if the generated profile would not compile.
        self.sandbox_profile()?;
        let mut cmd = vec![self.verifier_binary.path.clone()];
        cmd.extend(self.verifier_args.iter().cloned());
        Ok(cmd)
    }
}

/// Helper for tests/runbook: write a synthetic launcher policy with
/// correct self-hash for the given files (admin-side provisioning
/// step, exposed for synthetic fixtures only).
pub fn mint_synthetic_policy(
    verifier_binary: &Path,
    verifier_config: &Path,
    synthetic_root: &Path,
    allowed_endpoints: &[String],
    allowed_system_paths: &[String],
    verifier_args: &[String],
    out_path: &Path,
) -> Result<(), LauncherError> {
    let bin_hash = sha256_file(verifier_binary)?;
    let cfg_hash = sha256_file(verifier_config)?;
    // Canonicalize the synthetic root at MINT time when it exists: the
    // profile's ancestor metadata allowances must cover the CANONICAL
    // component chain the verifier walks (`canonicalize` resolves
    // symlinks), so a symlinked fixture root would otherwise mint
    // allowances for the wrong chain and the verifier would still fail
    // closed at config load. A not-yet-existing root is stored as given
    // (shape validation still applies; the allowance chain follows the
    // literal path the policy pins).
    let synthetic_root =
        std::fs::canonicalize(synthetic_root).unwrap_or_else(|_| synthetic_root.to_path_buf());
    let mut policy = LauncherPolicy {
        version: LAUNCHER_POLICY_VERSION,
        kind: "synthetic-verifier-launcher".to_string(),
        verifier_binary: PinnedPath {
            path: verifier_binary.to_string_lossy().into_owned(),
            sha256: bin_hash,
        },
        verifier_config: PinnedPath {
            path: verifier_config.to_string_lossy().into_owned(),
            sha256: cfg_hash,
        },
        policy_sha256: "0".repeat(64),
        synthetic_root: synthetic_root.to_string_lossy().into_owned(),
        allowed_endpoints: allowed_endpoints.to_vec(),
        allowed_system_paths: allowed_system_paths.to_vec(),
        verifier_args: verifier_args.to_vec(),
    };
    policy.validate_shape()?;
    let raw = serde_json::to_vec_pretty(&policy)
        .map_err(|e| LauncherError::Refused(format!("launcher policy encode: {e}")))?;
    let self_hash = hex::encode(Sha256::digest(&raw));
    policy.policy_sha256 = self_hash;
    let final_raw = serde_json::to_vec_pretty(&policy)
        .map_err(|e| LauncherError::Refused(format!("launcher policy encode: {e}")))?;
    std::fs::write(out_path, final_raw)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tmp")
    }

    #[test]
    fn policy_shape_and_duplicate_refusal() {
        let raw = r#"{
            "version": 1, "kind": "synthetic-verifier-launcher",
            "verifier_binary": {"path": "/opt/fv/verifier", "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"},
            "verifier_config": {"path": "/opt/fv/config.json", "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"},
            "policy_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "synthetic_root": "/opt/fv-synthetic",
            "allowed_endpoints": ["127.0.0.1:8443"],
            "allowed_system_paths": ["/usr/lib"],
            "verifier_args": ["--config", "/opt/fv/config.json"]
        }"#;
        assert!(LauncherPolicy::from_strict_json(raw).is_ok());
        let with_dup = format!("{{\"version\": 1, \"version\": 1, {}}}", &raw[1..]);
        assert!(LauncherPolicy::from_strict_json(&with_dup).is_err());
        // Ambient temp roots refuse, as does the ambient home itself.
        let home = std::env::var("HOME").unwrap_or_else(|_| "/nonexistent".to_string());
        for bad in [
            "/tmp/syn".to_string(),
            "/private/tmp/syn".to_string(),
            "/var/tmp/syn".to_string(),
            home,
        ] {
            let bad_raw = raw.replace("/opt/fv-synthetic", bad.as_str());
            assert!(
                LauncherPolicy::from_strict_json(&bad_raw).is_err(),
                "ambient root {bad} must refuse"
            );
        }
        // Non-loopback endpoints refuse.
        let bad_ep = raw.replace("127.0.0.1:8443", "10.0.0.5:8443");
        assert!(LauncherPolicy::from_strict_json(&bad_ep).is_err());
        // Unknown vocabulary in args refuses.
        let bad_arg = raw.replace("\"--config\",", "\"--endpoint\",");
        assert!(LauncherPolicy::from_strict_json(&bad_arg).is_err());
    }

    #[test]
    fn binding_refuses_on_any_hash_mismatch() {
        let dir = tmp();
        let bin = dir.path().join("verifier");
        let cfgf = dir.path().join("config.json");
        let pol = dir.path().join("policy.json");
        std::fs::write(&bin, b"fake binary bytes").unwrap();
        std::fs::write(&cfgf, b"{}").unwrap();
        mint_synthetic_policy(
            &bin,
            &cfgf,
            Path::new("/opt/fv-synthetic"),
            &["127.0.0.1:8443".to_string()],
            &["/usr/lib".to_string()],
            &["--config".to_string(), cfgf.to_string_lossy().into_owned()],
            &pol,
        )
        .unwrap();
        let raw = std::fs::read_to_string(&pol).unwrap();
        let policy = LauncherPolicy::from_strict_json(&raw).unwrap();
        assert!(policy.validate_binding(&pol).is_ok());
        // Tamper the binary: binding must refuse.
        std::fs::write(&bin, b"tampered").unwrap();
        let err = policy.validate_binding(&pol).unwrap_err();
        assert!(err.to_string().contains("hash mismatch"));
        // Tamper the policy self-hash: refuse.
        std::fs::write(&bin, b"fake binary bytes").unwrap();
        std::fs::write(&pol, raw.replace("1", "2")).unwrap();
        assert!(policy.validate_binding(&pol).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sandbox_profile_denies_by_default_and_pins_paths() {
        let dir = tmp();
        let bin = dir.path().join("verifier");
        let cfgf = dir.path().join("config.json");
        let pol = dir.path().join("policy.json");
        std::fs::write(&bin, b"x").unwrap();
        std::fs::write(&cfgf, b"{}").unwrap();
        mint_synthetic_policy(
            &bin,
            &cfgf,
            Path::new("/opt/fv-synthetic"),
            &["127.0.0.1:8443".to_string()],
            &["/usr/lib".to_string()],
            &[],
            &pol,
        )
        .unwrap();
        let policy =
            LauncherPolicy::from_strict_json(&std::fs::read_to_string(&pol).unwrap()).unwrap();
        let profile = policy.sandbox_profile().unwrap();
        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("/opt/fv-synthetic"));
        // SBPL host literal: loopback endpoints map to "localhost"
        // (127.0.0.1 is accepted at the policy layer, emitted as the
        // localhost literal the profile language requires).
        assert!(profile.contains("localhost:8443"));
        assert!(profile.contains("Keychains"));
        assert!(profile.contains("(deny mach-lookup)"));
        // Ancestor METADATA allowances (J8 round-1 blocker repair): the
        // exact component chain of the synthetic root, each a LITERAL
        // `file-read-metadata` rule — stat-able but not listable/readable
        // — and NOTHING broader (no ancestor appears under a non-metadata
        // file-read* rule, so no user data outside the root is exposed).
        assert!(
            profile.contains("(allow file-read-metadata (literal \"/\"))"),
            "the chain starts at / (canonicalize stats it): {profile}"
        );
        assert!(
            profile.contains("(allow file-read-metadata (literal \"/opt\"))"),
            "first component ancestor present: {profile}"
        );
        // The root itself is NOT re-listed as a metadata literal (its
        // subpath file-read* already covers it); the chain ends at the
        // root's parent.
        assert!(!profile.contains("(allow file-read-metadata (literal \"/opt/fv-synthetic\"))"));
        // Narrowness: the only non-metadata literal reads are the two
        // pinned artifacts.
        let literal_reads: Vec<&str> = profile
            .lines()
            .filter(|l| l.contains("(allow file-read* (literal"))
            .collect();
        assert_eq!(
            literal_reads.len(),
            2,
            "only the pinned binary+config are literal file-read* allows: {profile}"
        );
        assert!(
            !profile.contains("(allow file-read* (subpath \"/opt\"))")
                && !profile.contains("(allow file-read* (subpath \"/Users\"))"),
            "no broadened ancestor subpath reads"
        );
    }
}

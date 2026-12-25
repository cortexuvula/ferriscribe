//! Parser for `tailscale status --json` output.
//!
//! Extracted into a pure function so we can fixture-test it without running
//! the Tailscale binary. Used by `src-tauri` to populate the Tailscale DNS
//! name in the QR payload, and by the orchestrator to advertise it in
//! `InfoSnapshot` and the mDNS TXT record so LAN-paired clients learn it.

use std::time::Duration;

use serde_json::Value;

/// Upper bound on each `tailscale status --json` subprocess invocation.
/// Prevents a wedged `tailscaled` daemon from stalling sharing startup,
/// shutdown, pairing QR generation, or discovery.
const TAILSCALE_CMD_TIMEOUT: Duration = Duration::from_secs(3);

/// Parse the machine's Tailscale DNS name from `tailscale status --json` output.
///
/// Returns `Self.DNSName` with the trailing dot stripped (Tailscale always
/// appends one). Returns `None` for malformed JSON, missing `Self`, or
/// missing/empty `DNSName` fields.
///
/// # Example
///
/// ```
/// use medical_sharing::tailscale::parse_self_dns_name;
///
/// let json = br#"{"Self":{"DNSName":"clinic.tail-abc.ts.net."}}"#;
/// assert_eq!(parse_self_dns_name(json), Some("clinic.tail-abc.ts.net".into()));
/// ```
pub fn parse_self_dns_name(json: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(json).ok()?;
    let dns = v.get("Self")?.get("DNSName")?.as_str()?;
    Some(dns.trim_end_matches('.').to_string())
}

/// Discover this machine's own Tailscale DNS name by shelling out to the
/// `tailscale` CLI.
///
/// Wraps the pure [`parse_self_dns_name`] parser with the subprocess
/// invocation. Returns `None` when the Tailscale binary is absent, not
/// authenticated, or the machine has no Tailscale DNS name. The call is
/// best-effort: callers (the orchestrator's `rebuild_info_snapshot`, the
/// QR pairing path) treat `None` as "no Tailscale address available" and
/// degrade gracefully.
///
/// macOS note: GUI apps launched from Finder/Dock inherit a minimal PATH
/// (`/usr/bin:/bin:/usr/sbin:/sbin`) that does NOT include Homebrew's
/// `/opt/homebrew/bin` or `/usr/local/bin`. So in addition to relying on
/// PATH, we probe known installation locations as a fallback.
pub async fn self_dns_name() -> Option<String> {
    let output = run_tailscale_status_json().await?;
    parse_self_dns_name(&output).filter(|s| !s.is_empty())
}

/// Run `tailscale status --json`, searching PATH first, then common known
/// installation locations (Homebrew Apple Silicon + Intel, Linux/WSL).
/// Returns the raw stdout bytes on success.
///
/// Each subprocess is bounded by [`TAILSCALE_CMD_TIMEOUT`] and configured with
/// `kill_on_drop(true)` so a hung `tailscaled` or cancelled caller never leaks
/// child processes or stalls the runtime.
///
/// `pub` so the Tauri command layer (e.g. `tailscale_peers` in discovery.rs)
/// can reuse the same location-fallback logic instead of duplicating it.
pub async fn run_tailscale_status_json() -> Option<Vec<u8>> {
    // Candidate binaries in order: bare name (PATH), then known absolute
    // paths for macOS GUI apps and Linux.
    const CANDIDATES: &[&str] = &[
        "tailscale",                   // PATH lookup (works for CLI/terminal-launched apps)
        "/opt/homebrew/bin/tailscale", // macOS Homebrew (Apple Silicon)
        "/usr/local/bin/tailscale",    // macOS Homebrew (Intel) + Mac App Store CLI
        "/usr/bin/tailscale",          // Linux package manager
    ];
    run_tailscale_status_json_with(CANDIDATES, TAILSCALE_CMD_TIMEOUT).await
}

async fn run_tailscale_status_json_with(candidates: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    for &candidate in candidates {
        let mut cmd = tokio::process::Command::new(candidate);
        cmd.args(["status", "--json"]).kill_on_drop(true);
        match tokio::time::timeout(timeout, cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                tracing::debug!(binary = candidate, "tailscale status succeeded");
                return Some(out.stdout);
            }
            Ok(Ok(out)) => {
                tracing::debug!(
                    binary = candidate,
                    exit_code = out.status.code(),
                    "tailscale: non-zero exit, trying next candidate"
                );
            }
            Ok(Err(e)) => {
                tracing::debug!(
                    binary = candidate,
                    kind = ?e.kind(),
                    "tailscale: spawn failed, trying next candidate"
                );
            }
            Err(_) => {
                tracing::warn!(
                    binary = candidate,
                    timeout_ms = timeout.as_millis() as u64,
                    "tailscale: status timed out — aborting probe"
                );
                return None;
            }
        }
    }
    tracing::info!("tailscale: no candidate binary found (Tailscale not installed or not running)");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_json_with_dnsname() {
        let json = br#"{"Self":{"DNSName":"clinic-laptop.tail-scale.ts.net."}}"#;
        assert_eq!(
            parse_self_dns_name(json),
            Some("clinic-laptop.tail-scale.ts.net".to_string()),
            "trailing dot should be stripped"
        );
    }

    #[test]
    fn parses_valid_json_without_trailing_dot() {
        let json = br#"{"Self":{"DNSName":"host.example"}}"#;
        assert_eq!(parse_self_dns_name(json), Some("host.example".to_string()));
    }

    #[test]
    fn returns_none_for_empty_input() {
        assert_eq!(parse_self_dns_name(b""), None);
    }

    #[test]
    fn returns_none_when_self_field_is_missing() {
        let json = br#"{"Other":{"DNSName":"x"}}"#;
        assert_eq!(parse_self_dns_name(json), None);
    }

    #[test]
    fn returns_none_when_dnsname_field_is_missing() {
        let json = br#"{"Self":{"OtherField":"x"}}"#;
        assert_eq!(parse_self_dns_name(json), None);
    }

    #[test]
    fn returns_none_for_malformed_json() {
        assert_eq!(parse_self_dns_name(b"not json at all"), None);
        assert_eq!(parse_self_dns_name(b"{\"Self\":"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_tailscale_status_json_times_out_and_kills_hung_child() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("child.pid");
        let script = dir.path().join("hung-tailscale");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .expect("write script");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");

        let script_str = script.to_str().expect("utf8 path");
        let started = std::time::Instant::now();
        let out = run_tailscale_status_json_with(&[script_str], Duration::from_millis(200)).await;
        let elapsed = started.elapsed();

        assert!(out.is_none(), "hung subprocess must return None on timeout");
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout must bound hung tailscale subprocess (elapsed {elapsed:?})"
        );

        // Give the kernel a brief moment to reap the killed child, then confirm it's dead.
        if let Ok(pid_text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = pid_text.trim().parse::<u32>()
        {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let alive = tokio::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await
                    .is_ok_and(|s| s.success());
                if !alive {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "hung tailscale subprocess (pid {pid}) was not killed on drop"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
}

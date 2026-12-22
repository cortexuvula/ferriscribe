//! Office-server discovery: mDNS browse plus a Tailscale-aware peer probe.
//!
//! mDNS doesn't traverse Tailscale (link-layer multicast vs. overlay routing),
//! so cross-network paired clients can't see the office server's broadcasts.
//! The Tailscale path enumerates tailnet peers via `tailscale status --json`
//! and probes each at `:11436/info`.

use medical_core::error::{AppError, AppResult};
use medical_sharing::mdns::DiscoveredServer;
use serde::Deserialize;

#[tauri::command]
pub async fn discover_servers(timeout_ms: u64) -> AppResult<Vec<DiscoveredServer>> {
    let mut rx = medical_sharing::mdns::browse(std::time::Duration::from_millis(timeout_ms))
        .map_err(|e| AppError::Other(e.to_string()))?;
    let mut out = Vec::new();
    while let Some(d) = rx.recv().await {
        out.push(d);
    }
    Ok(out)
}

/// Build the HTTP client used to probe Tailscale peers on `:11436/info`.
///
/// Redirects are explicitly disabled (`Policy::none()`) so a spoofed peer
/// returning 307/308 cannot redirect discovery probes off-network.
fn build_discovery_client(
    probe_timeout: std::time::Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_millis(800))
        .timeout(probe_timeout)
        .build()
}

async fn probe_tailscale_peer(
    client: &reqwest::Client,
    url: &str,
    peer: &TailscalePeer,
) -> Option<DiscoveredServer> {
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let info: InfoSnapshotWire = resp.json().await.ok()?;
    // Prefer the server-reported MagicDNS name (stable, resolvable)
    // over the peer-dial address (may be a raw 100.x IP). Fall back
    // to peer.dial when the server is an older version that doesn't
    // report its own Tailscale name.
    let ts_addr = info.tailscale.clone().unwrap_or_else(|| peer.dial.clone());
    Some(DiscoveredServer {
        instance_name: format!("{}._ferriscribe._tcp.local.", info.host),
        host: peer.host.clone(),
        // Tailscale-discovered peers are reached via the tailnet
        // overlay, not LAN multicast. Keep `addresses` empty and
        // populate `tailscale_addresses` so the frontend can route
        // this into the RemoteEndpoint.tailscale slot.
        addresses: Vec::new(),
        tailscale_addresses: vec![ts_addr],
        ports: medical_sharing::mdns::ServerPorts {
            ollama: info.ports.ollama,
            whisper: info.ports.whisper,
            lmstudio: info.ports.lmstudio,
            omlx: info.ports.omlx,
            pairing: info.ports.pairing,
            vocab: info.ports.vocab,
        },
        version: info.version,
    })
}

/// Discover FerriScribe office servers among the local Tailscale tailnet's
/// peers. Peers that respond with a parseable InfoSnapshot are returned shaped
/// like an mDNS DiscoveredServer so the frontend can merge both lists into
/// the same UI.
#[tauri::command]
pub async fn discover_via_tailscale(timeout_ms: u64) -> AppResult<Vec<DiscoveredServer>> {
    let peers = tailscale_peers().await.unwrap_or_default();
    if peers.is_empty() {
        return Ok(Vec::new());
    }
    let probe_timeout = std::time::Duration::from_millis(timeout_ms.max(1000));
    let client = match build_discovery_client(probe_timeout) {
        Ok(c) => c,
        Err(_) => return Ok(Vec::new()),
    };

    let probes = peers.into_iter().map(|peer| {
        let client = client.clone();
        async move {
            // http_url brackets IPv6 literals — a raw format! makes reqwest
            // fail URL parsing with an opaque "Builder error" (the same trap
            // the pair handshake documents).
            let url = format!("{}/info", medical_core::types::http_url(&peer.dial, 11436));
            probe_tailscale_peer(&client, &url, &peer).await
        }
    });
    let results: Vec<Option<DiscoveredServer>> = futures_util::future::join_all(probes).await;
    Ok(results.into_iter().flatten().collect())
}

#[derive(Debug, Clone)]
struct TailscalePeer {
    /// MagicDNS hostname or first Tailscale IP — whichever is more useful for
    /// dialing. Stored as `lan-style` host without scheme/port.
    dial: String,
    /// Best-effort display name (the peer's hostname).
    host: String,
}

async fn tailscale_peers() -> Option<Vec<TailscalePeer>> {
    // Reuse the library helper so the macOS GUI-App PATH fallback
    // (/opt/homebrew/bin etc.) applies here too.
    let stdout = medical_sharing::tailscale::run_tailscale_status_json().await?;
    let v: serde_json::Value = serde_json::from_slice(&stdout).ok()?;
    let peer_obj = v.get("Peer")?.as_object()?;
    let mut peers = Vec::new();
    for (_, p) in peer_obj {
        // Skip peers we can't reach (offline, awaiting auth, etc.).
        if p.get("Online").and_then(|x| x.as_bool()) != Some(true) {
            continue;
        }
        let host = p
            .get("HostName")
            .and_then(|x| x.as_str())
            .unwrap_or("(unknown)")
            .to_string();
        let dns = p.get("DNSName").and_then(|x| x.as_str()).map(|s| {
            // tailscale's DNSName is like "host.tailnet.ts.net." — strip trailing dot.
            s.trim_end_matches('.').to_string()
        });
        let first_ip = p
            .get("TailscaleIPs")
            .and_then(|x| x.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.as_str())
            .map(|s| s.to_string());
        // Prefer DNS name (works through Tailscale's name resolver and survives
        // IP changes), fall back to first IP.
        let dial = dns.clone().or(first_ip)?;
        peers.push(TailscalePeer { dial, host });
    }
    Some(peers)
}

#[derive(Debug, Deserialize)]
struct InfoSnapshotWire {
    host: String,
    version: String,
    ports: WirePorts,
    /// Server-reported Tailscale DNS name. Absent on older servers; we fall
    /// back to the peer-dial address in that case.
    #[serde(default)]
    tailscale: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WirePorts {
    #[serde(default)]
    ollama: Option<u16>,
    #[serde(default)]
    whisper: Option<u16>,
    #[serde(default)]
    lmstudio: Option<u16>,
    #[serde(default)]
    omlx: Option<u16>,
    #[serde(default)]
    pairing: Option<u16>,
    #[serde(default)]
    vocab: Option<u16>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{any, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn discovery_probe_refuses_307_and_308_redirects() {
        let client = build_discovery_client(std::time::Duration::from_secs(2))
            .expect("build discovery client");
        let peer = TailscalePeer {
            dial: "100.64.0.10".into(),
            host: "office-box".into(),
        };

        for status in [307u16, 308u16] {
            let redirect_target = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "host": "spoofed",
                    "version": "1.0.0",
                    "ports": { "ollama": 11435, "whisper": 8081, "pairing": 11436 }
                })))
                .expect(0)
                .mount(&redirect_target)
                .await;

            let origin = MockServer::start().await;
            let location = format!("{}/info", redirect_target.uri());
            Mock::given(method("GET"))
                .and(path("/info"))
                .respond_with(ResponseTemplate::new(status).insert_header("location", location))
                .expect(1)
                .mount(&origin)
                .await;

            let result =
                probe_tailscale_peer(&client, &format!("{}/info", origin.uri()), &peer).await;
            assert!(
                result.is_none(),
                "discovery probe must ignore peers responding with {status} redirect"
            );
            origin.verify().await;
            redirect_target.verify().await;
        }
    }

    #[tokio::test]
    async fn discovery_probe_parses_valid_info_snapshot() {
        let client = build_discovery_client(std::time::Duration::from_secs(2))
            .expect("build discovery client");
        let peer = TailscalePeer {
            dial: "100.64.0.10".into(),
            host: "office-box".into(),
        };

        let origin = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "host": "office-box",
                "version": "0.95.1",
                "tailscale": "office-box.tail-abc.ts.net",
                "ports": { "ollama": 11435, "whisper": 8081, "pairing": 11436, "vocab": 11437 }
            })))
            .expect(1)
            .mount(&origin)
            .await;

        let discovered = probe_tailscale_peer(&client, &format!("{}/info", origin.uri()), &peer)
            .await
            .expect("valid /info snapshot should parse");
        assert_eq!(discovered.host, "office-box");
        assert_eq!(
            discovered.tailscale_addresses,
            vec!["office-box.tail-abc.ts.net"]
        );
        assert!(discovered.addresses.is_empty());
        assert_eq!(discovered.ports.vocab, Some(11437));
        origin.verify().await;
    }
}

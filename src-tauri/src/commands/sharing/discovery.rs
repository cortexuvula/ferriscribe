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

async fn probe_tailscale_peer_https(
    url: &str,
    peer: &TailscalePeer,
    timeout: std::time::Duration,
) -> Result<Option<DiscoveredServer>, ()> {
    let (captured_fp, resp) = medical_core::tls_pin::probe_tls_leaf_fingerprint_and_get(
        url,
        std::time::Duration::from_millis(800),
        timeout,
    )
    .await
    .map_err(|_| ())?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let Ok(info) = resp.json::<InfoSnapshotWire>().await else {
        return Ok(None);
    };
    // Fail closed if the server did not advertise a matching TLS fingerprint in /info.
    let Some(advertised_fp) = info
        .tls_fingerprint
        .as_deref()
        .and_then(|raw| medical_core::tls_pin::normalize_fingerprint(raw).ok())
    else {
        return Ok(None);
    };
    if advertised_fp != captured_fp {
        tracing::warn!(
            "discovery: Tailscale HTTPS peer /info tls_fingerprint did not match handshake certificate; ignoring peer"
        );
        return Ok(None);
    }
    Ok(Some(discovered_server_from_info(
        peer.clone(),
        info,
        Some(captured_fp),
    )))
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
    // HTTP compatibility is only for servers that advertise no TLS identity.
    // Never erase a present (even malformed) pin after an HTTPS probe failed.
    if info.tls_fingerprint.is_some() {
        return None;
    }
    Some(discovered_server_from_info(peer.clone(), info, None))
}

/// Probe one Tailscale peer on `port`, trying HTTPS (with leaf-certificate
/// fingerprint verification against `/info.tls_fingerprint`) first and falling
/// back to plaintext HTTP only for legacy servers.
async fn probe_tailscale_peer_https_or_http(
    http_client: &reqwest::Client,
    peer: &TailscalePeer,
    port: u16,
    timeout: std::time::Duration,
) -> Option<DiscoveredServer> {
    let https_url = format!("{}/info", medical_core::types::https_url(&peer.dial, port));
    // Once TLS answered, an invalid /info is a rejection, not permission to
    // retry enrollment discovery in plaintext with a discarded identity.
    if let Ok(found) = probe_tailscale_peer_https(&https_url, peer, timeout).await {
        return found;
    }
    let http_url = format!("{}/info", medical_core::types::http_url(&peer.dial, port));
    probe_tailscale_peer(http_client, &http_url, peer).await
}

/// Discover FerriScribe office servers among the local Tailscale tailnet's
/// peers. Peers that respond with a parseable InfoSnapshot are returned shaped
/// like an mDNS DiscoveredServer so the frontend can merge both lists into
/// the same UI.
#[tauri::command]
pub async fn discover_via_tailscale(timeout_ms: u64) -> AppResult<Vec<DiscoveredServer>> {
    let total_budget = std::time::Duration::from_millis(timeout_ms.max(1000));
    let deadline = tokio::time::Instant::now() + total_budget;
    let peers = tokio::time::timeout_at(deadline, tailscale_peers())
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    if peers.is_empty() {
        return Ok(Vec::new());
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Ok(Vec::new());
    }
    let client = match build_discovery_client(remaining) {
        Ok(c) => c,
        Err(_) => return Ok(Vec::new()),
    };

    let probes = peers.into_iter().map(|peer| {
        let client = client.clone();
        async move { probe_tailscale_peer_https_or_http(&client, &peer, 11436, remaining).await }
    });
    let results: Vec<Option<DiscoveredServer>> = futures_util::future::join_all(probes).await;
    Ok(results.into_iter().flatten().collect())
}

fn discovered_server_from_info(
    peer: TailscalePeer,
    info: InfoSnapshotWire,
    verified_tls_fingerprint: Option<String>,
) -> DiscoveredServer {
    // Prefer the server-reported MagicDNS name (stable, resolvable)
    // over the peer-dial address (may be a raw 100.x IP). Fall back
    // to peer.dial when the server is an older version that doesn't
    // report its own Tailscale name.
    let ts_addr = info.tailscale.unwrap_or(peer.dial);
    DiscoveredServer {
        instance_name: format!("{}._ferriscribe._tcp.local.", info.host),
        host: peer.host,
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
        tls_fingerprint: verified_tls_fingerprint,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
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
    parse_tailscale_status_peers(&stdout)
}

fn parse_tailscale_status_peers(stdout: &[u8]) -> Option<Vec<TailscalePeer>> {
    let v: serde_json::Value = serde_json::from_slice(stdout).ok()?;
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
        let dns = p
            .get("DNSName")
            .and_then(|x| x.as_str())
            .map(|s| {
                // tailscale's DNSName is like "host.tailnet.ts.net." — strip trailing dot.
                s.trim_end_matches('.').to_string()
            })
            .filter(|s| !s.is_empty());
        let first_ip = p
            .get("TailscaleIPs")
            .and_then(|x| x.as_array())
            .and_then(|a| a.first())
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        // Prefer DNS name (works through Tailscale's name resolver and survives
        // IP changes), fall back to first IP. Skip peers that have neither
        // rather than aborting the entire peer scan.
        let Some(dial) = dns.or(first_ip) else {
            continue;
        };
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
    /// Server-reported TLS leaf-certificate fingerprint (`"sha256:..."`).
    #[serde(default)]
    tls_fingerprint: Option<String>,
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

    #[tokio::test]
    async fn discovery_http_fallback_rejects_advertised_tls_fingerprint() {
        let client = build_discovery_client(std::time::Duration::from_secs(2)).unwrap();
        let peer = TailscalePeer {
            dial: "100.64.0.10".into(),
            host: "office".into(),
        };
        for fingerprint in [
            format!("sha256:{}", "ab".repeat(32)),
            "malformed".into(),
            String::new(),
        ] {
            let origin = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/info"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "host": "office", "version": "1", "ports": { "pairing": 11436 },
                    "tls_fingerprint": fingerprint
                })))
                .mount(&origin)
                .await;
            assert!(
                probe_tailscale_peer(&client, &format!("{}/info", origin.uri()), &peer)
                    .await
                    .is_none(),
                "a peer advertising TLS must not become a legacy plaintext pairing"
            );
        }
    }

    #[tokio::test]
    async fn discovery_tls_mismatch_does_not_retry_plaintext() {
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let identity = medical_sharing::tls::TlsIdentity::generate_ephemeral().unwrap();
        let acceptor = medical_sharing::tls::build_tls_acceptor(&identity).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let plaintext_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::clone(&plaintext_calls);
        let server = tokio::spawn(async move {
            loop {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut first = [0u8; 1];
                tcp.peek(&mut first).await.unwrap();
                let tls = first[0] == 22;
                // Keep the response write and request read on one stream.
                async fn respond<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
                    mut stream: S,
                    tls: bool,
                ) {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf).await.unwrap();
                    let mut body = serde_json::json!({"host":"office","version":"1","ports":{"pairing":11436}});
                    if tls {
                        body["tls_fingerprint"] =
                            serde_json::json!(format!("sha256:{}", "00".repeat(32)));
                    }
                    let body = body.to_string();
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(reply.as_bytes()).await.unwrap();
                    stream.shutdown().await.unwrap();
                }
                if tls {
                    respond(acceptor.accept(tcp).await.unwrap(), true).await;
                } else {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    respond(tcp, false).await;
                }
            }
        });
        let peer = TailscalePeer {
            dial: "127.0.0.1".into(),
            host: "office".into(),
        };
        let client = build_discovery_client(std::time::Duration::from_secs(2)).unwrap();
        let result = probe_tailscale_peer_https_or_http(
            &client,
            &peer,
            port,
            std::time::Duration::from_secs(2),
        )
        .await;
        server.abort();
        let _ = server.await;
        assert!(
            result.is_none(),
            "a verified TLS connection with a mismatched advertised identity must be rejected"
        );
        assert_eq!(plaintext_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn parse_tailscale_status_filters_offline_and_prefers_stripped_dns() {
        let json = serde_json::json!({
            "Peer": {
                "node-online-dns": {
                    "Online": true,
                    "HostName": "office-mac",
                    "DNSName": "office-mac.tail1234.ts.net.",
                    "TailscaleIPs": ["100.64.0.10", "fd7a:115c:a1e0::1"]
                },
                "node-online-ip-only": {
                    "Online": true,
                    "TailscaleIPs": ["fd7a:115c:a1e0::2"]
                },
                "node-offline": {
                    "Online": false,
                    "HostName": "offline-box",
                    "DNSName": "offline-box.tail1234.ts.net.",
                    "TailscaleIPs": ["100.64.0.99"]
                },
                "node-missing-online": {
                    "HostName": "unauth-box",
                    "DNSName": "unauth-box.tail1234.ts.net."
                }
            }
        });

        let mut peers = parse_tailscale_status_peers(json.to_string().as_bytes()).unwrap();
        peers.sort_by(|a, b| a.host.cmp(&b.host));

        assert_eq!(
            peers,
            vec![
                TailscalePeer {
                    dial: "fd7a:115c:a1e0::2".into(),
                    host: "(unknown)".into(),
                },
                TailscalePeer {
                    dial: "office-mac.tail1234.ts.net".into(),
                    host: "office-mac".into(),
                },
            ]
        );

        // Probe URL formatting must bracket IPv6 literals cleanly.
        assert_eq!(
            format!(
                "{}/info",
                medical_core::types::http_url(&peers[0].dial, 11436)
            ),
            "http://[fd7a:115c:a1e0::2]:11436/info"
        );
        assert_eq!(
            format!(
                "{}/info",
                medical_core::types::http_url(&peers[1].dial, 11436)
            ),
            "http://office-mac.tail1234.ts.net:11436/info"
        );
    }

    #[test]
    fn parse_tailscale_status_handles_invalid_or_empty_payloads() {
        assert!(parse_tailscale_status_peers(b"not json").is_none());
        assert!(parse_tailscale_status_peers(br#"{"Self":{}}"#).is_none());
        assert!(parse_tailscale_status_peers(br#"{"Peer":[]}"#).is_none());
        assert_eq!(
            parse_tailscale_status_peers(br#"{"Peer":{}}"#).unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn info_snapshot_deserialization_and_discovered_server_mapping() {
        let full: InfoSnapshotWire = serde_json::from_str(
            r#"{
                "host": "clinic-hub",
                "version": "0.95.1",
                "tailscale": "clinic-hub.tail1234.ts.net",
                "ports": {
                    "ollama": 11435,
                    "whisper": 8081,
                    "lmstudio": 1235,
                    "omlx": 8001,
                    "pairing": 11436,
                    "vocab": 11437
                }
            }"#,
        )
        .unwrap();

        let peer = TailscalePeer {
            dial: "100.64.0.10".into(),
            host: "clinic-hub".into(),
        };
        let discovered = discovered_server_from_info(peer.clone(), full, None);
        assert_eq!(
            discovered.instance_name,
            "clinic-hub._ferriscribe._tcp.local."
        );
        assert_eq!(discovered.host, "clinic-hub");
        assert!(
            discovered.addresses.is_empty(),
            "Tailscale-discovered peers must never populate LAN addresses"
        );
        assert_eq!(
            discovered.tailscale_addresses,
            vec!["clinic-hub.tail1234.ts.net".to_string()]
        );
        assert_eq!(discovered.ports.ollama, Some(11435));
        assert_eq!(discovered.ports.whisper, Some(8081));
        assert_eq!(discovered.ports.lmstudio, Some(1235));
        assert_eq!(discovered.ports.omlx, Some(8001));
        assert_eq!(discovered.ports.pairing, Some(11436));
        assert_eq!(discovered.ports.vocab, Some(11437));
        assert_eq!(discovered.version, "0.95.1");

        // Older server omitting `tailscale` and optional ports falls back to peer.dial.
        let legacy: InfoSnapshotWire = serde_json::from_str(
            r#"{
                "host": "legacy-hub",
                "version": "0.80.0",
                "ports": { "ollama": 11435, "pairing": 11436 }
            }"#,
        )
        .unwrap();
        let fallback = discovered_server_from_info(peer, legacy, None);
        assert!(fallback.addresses.is_empty());
        assert_eq!(
            fallback.tailscale_addresses,
            vec!["100.64.0.10".to_string()]
        );
        assert_eq!(fallback.ports.vocab, None);
        assert_eq!(fallback.ports.lmstudio, None);

        // Missing required fields must fail deserialization.
        assert!(serde_json::from_str::<InfoSnapshotWire>(r#"{"ports":{}}"#).is_err());
    }

    /// Regression test (#35): empty/dot-only `DNSName` (e.g. MagicDNS disabled)
    /// must fall back to `TailscaleIPs[0]`, and an online peer with neither DNS
    /// nor IP must be skipped rather than aborting the entire peer scan.
    #[test]
    fn parse_tailscale_status_handles_empty_dnsname_and_skips_addressless_peers() {
        let json = serde_json::json!({
            "Peer": {
                "peer-empty-dns": {
                    "Online": true,
                    "HostName": "no-magicdns",
                    "DNSName": "",
                    "TailscaleIPs": ["100.64.0.21"]
                },
                "peer-dot-dns": {
                    "Online": true,
                    "HostName": "dot-only-dns",
                    "DNSName": ".",
                    "TailscaleIPs": ["100.64.0.22"]
                },
                "peer-addressless": {
                    "Online": true,
                    "HostName": "mullvad-exit",
                    "DNSName": "",
                    "TailscaleIPs": []
                },
                "peer-missing-both": {
                    "Online": true,
                    "HostName": "half-enrolled"
                },
                "peer-normal": {
                    "Online": true,
                    "HostName": "clinic-office",
                    "DNSName": "clinic-office.tailnet.ts.net.",
                    "TailscaleIPs": ["100.64.0.10"]
                }
            }
        });

        let mut peers = parse_tailscale_status_peers(json.to_string().as_bytes())
            .expect("address-less peers must not abort peer scan");
        peers.sort_by(|a, b| a.host.cmp(&b.host));

        assert_eq!(
            peers,
            vec![
                TailscalePeer {
                    dial: "clinic-office.tailnet.ts.net".into(),
                    host: "clinic-office".into(),
                },
                TailscalePeer {
                    dial: "100.64.0.22".into(),
                    host: "dot-only-dns".into(),
                },
                TailscalePeer {
                    dial: "100.64.0.21".into(),
                    host: "no-magicdns".into(),
                },
            ]
        );
    }
}

//! mDNS advertiser and browser for `_ferriscribe._tcp.local.`.
//!
//! ## Server side
//!
//! [`MdnsAdvertiser::start`] registers a service record with TXT properties
//! for each proxy port (ollama, whisper, lmstudio, pairing, vocab) and the
//! crate version. The advertiser uses `enable_addr_auto()` so the daemon
//! picks the best interface address automatically.
//!
//! ## Client side
//!
//! [`browse`] spawns a background task that listens for `ServiceResolved`
//! events and sends [`DiscoveredServer`] values through a channel until the
//! timeout elapses.

use std::collections::HashMap;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// mDNS service type used for FerriScribe server discovery.
pub const SERVICE_TYPE: &str = "_ferriscribe._tcp.local.";

/// A FerriScribe server discovered via mDNS or Tailscale probing.
///
/// Sent through the channel returned by [`browse`]. The frontend uses this
/// to populate the "available servers" list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredServer {
    /// Full mDNS instance name (e.g. `"Clinic Server._ferriscribe._tcp.local."`).
    pub instance_name: String,
    /// Hostname (trailing dot stripped).
    pub host: String,
    /// Addresses learned via mDNS broadcast (LAN multicast).
    pub addresses: Vec<String>,
    /// Addresses learned via Tailscale peer enumeration. Kept separate from
    /// `addresses` so the frontend can route them into the `tailscale` slot
    /// of `RemoteEndpoint` instead of misclassifying them as LAN hosts.
    #[serde(default)]
    pub tailscale_addresses: Vec<String>,
    /// Service ports advertised in TXT records.
    pub ports: ServerPorts,
    /// Crate version string from the mDNS TXT record.
    pub version: String,
    /// Optional pinned TLS leaf-certificate SHA-256 DER fingerprint
    /// (`"sha256:<64-lowercase-hex>"`) advertised in mDNS TXT (`tf`) or `/info`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint: Option<String>,
}

/// Service ports advertised by a FerriScribe server.
///
/// All fields are `Option` because a server may not have every subsystem
/// enabled (e.g. no LM Studio detected). Used both in mDNS TXT records and
/// in the `/info` HTTP endpoint.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServerPorts {
    /// Ollama auth proxy port.
    pub ollama: Option<u16>,
    /// Whisper auth proxy port.
    pub whisper: Option<u16>,
    /// LM Studio auth proxy port (absent when LM Studio wasn't detected).
    pub lmstudio: Option<u16>,
    /// oMLX auth proxy port (absent when oMLX wasn't detected).
    #[serde(default)]
    pub omlx: Option<u16>,
    /// Pairing HTTP service port.
    pub pairing: Option<u16>,
    /// Vocabulary CRUD HTTP API port.
    pub vocab: Option<u16>,
}

/// mDNS service advertiser.
///
/// Registers a `_ferriscribe._tcp.local.` service record with TXT properties
/// encoding the server's proxy ports and version. Drop or call [`MdnsAdvertiser::stop`](Self::stop) to
/// unregister.
pub struct MdnsAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
    instance_name: String,
    version: String,
    /// Cached Tailscale DNS name so `update_ports` can preserve it across
    /// re-registrations without the caller having to pass it each time.
    tailscale: Option<String>,
    /// Cached Office Server TLS leaf-certificate fingerprint (`tf` TXT record)
    /// preserved across `update_ports` re-registrations.
    tls_fingerprint: Option<String>,
    /// Tracks whether `shutdown_inner` has already run so explicit `stop()`
    /// followed by `Drop` does not double-unregister or double-shutdown.
    stopped: bool,
}

fn build_service_info(
    instance_name: &str,
    ports: &ServerPorts,
    version: &str,
    tailscale: Option<&str>,
    tls_fingerprint: Option<&str>,
) -> crate::Result<ServiceInfo> {
    let host = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "localhost".to_string());
    let host_with_dot = if host.ends_with(".local.") {
        host
    } else {
        format!("{host}.local.")
    };
    let mut props: HashMap<String, String> = HashMap::new();
    if let Some(p) = ports.ollama {
        props.insert("ollama".into(), p.to_string());
    }
    if let Some(p) = ports.whisper {
        props.insert("whisper".into(), p.to_string());
    }
    if let Some(p) = ports.lmstudio {
        props.insert("lmstudio".into(), p.to_string());
    }
    if let Some(p) = ports.omlx {
        props.insert("omlx".into(), p.to_string());
    }
    if let Some(p) = ports.pairing {
        props.insert("pairing".into(), p.to_string());
    }
    if let Some(p) = ports.vocab {
        props.insert("vocab".into(), p.to_string());
    }
    if let Some(ts) = tailscale {
        props.insert("tailscale".into(), ts.to_string());
    }
    if let Some(tf) = tls_fingerprint.and_then(|raw| crate::tls::normalize_fingerprint(raw).ok()) {
        props.insert("tf".into(), tf);
    }
    props.insert("version".into(), version.to_string());
    let advertise_port = ports.pairing.unwrap_or(11436);
    ServiceInfo::new(
        SERVICE_TYPE,
        instance_name,
        &host_with_dot,
        "",
        advertise_port,
        Some(props),
    )
    .map(|info| info.enable_addr_auto())
    .map_err(|e| crate::SharingError::Mdns(e.to_string()))
}

impl MdnsAdvertiser {
    /// Start advertising a FerriScribe server on the local network.
    ///
    /// The `instance_name` appears in clients' discovery lists. Service ports
    /// and version are published as TXT records. The advertised listener
    /// port is `ports.pairing` (falling back to 11436) since that's the
    /// endpoint clients need to contact first. `tailscale`, when present,
    /// is published as a `tailscale` TXT property so LAN-discovered clients
    /// learn the Tailscale DNS name they need for content sync.
    pub fn start(
        instance_name: &str,
        ports: &ServerPorts,
        version: &str,
        tailscale: Option<&str>,
    ) -> crate::Result<Self> {
        Self::start_with_tls(instance_name, ports, version, tailscale, None)
    }

    /// Start advertising a FerriScribe server on the local network with an
    /// optional pinned TLS leaf-certificate fingerprint (`tf` TXT property).
    pub fn start_with_tls(
        instance_name: &str,
        ports: &ServerPorts,
        version: &str,
        tailscale: Option<&str>,
        tls_fingerprint: Option<&str>,
    ) -> crate::Result<Self> {
        let normalized_tf =
            tls_fingerprint.and_then(|raw| crate::tls::normalize_fingerprint(raw).ok());
        // Build ServiceInfo before starting the daemon thread so validation
        // errors never spawn and leak an mdns-sd background thread.
        let info = build_service_info(
            instance_name,
            ports,
            version,
            tailscale,
            normalized_tf.as_deref(),
        )?;
        let daemon = ServiceDaemon::new().map_err(|e| crate::SharingError::Mdns(e.to_string()))?;
        if let Err(e) = daemon.register(info) {
            let _ = daemon.shutdown();
            return Err(crate::SharingError::Mdns(e.to_string()));
        }
        Ok(Self {
            daemon,
            fullname: format!("{instance_name}.{SERVICE_TYPE}"),
            instance_name: instance_name.to_string(),
            version: version.to_string(),
            tailscale: tailscale.map(|s| s.to_string()),
            tls_fingerprint: normalized_tf,
            stopped: false,
        })
    }

    /// Re-register with a new TXT record. Consumes and returns `self` so the
    /// caller keeps the same advertiser identity without needing to rebind.
    ///
    /// Builds the replacement [`ServiceInfo`] BEFORE calling `unregister` on
    /// the old service so a build error preserves the existing advertisement.
    /// Used by the ReadinessWatcher when the ready set of upstreams changes.
    /// The cached Tailscale DNS name is preserved across re-registrations;
    /// pass `tailscale_override` to update it (e.g. if it was discovered
    /// after the initial `start`).
    pub fn update_ports(mut self, ports: &ServerPorts, tailscale_override: Option<&str>) -> Self {
        let effective_tailscale = tailscale_override.or(self.tailscale.as_deref());
        let info = match build_service_info(
            &self.instance_name,
            ports,
            &self.version,
            effective_tailscale,
            self.tls_fingerprint.as_deref(),
        ) {
            Ok(i) => i,
            Err(e) => {
                tracing::warn!(error = %e, "mdns update_ports: ServiceInfo build failed; keeping old registration");
                return self;
            }
        };
        if let Some(ts) = tailscale_override {
            self.tailscale = Some(ts.to_string());
        }
        let _ = self.daemon.unregister(&self.fullname);
        if let Err(e) = self.daemon.register(info) {
            tracing::warn!(error = %e, "mdns update_ports: register failed; old registration was unregistered");
        }
        self
    }

    /// Unregister the service and shut down the mDNS daemon.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn discovered_tls_fingerprint(raw: Option<&str>) -> Result<Option<String>, crate::tls::TlsError> {
    raw.map(crate::tls::normalize_fingerprint).transpose()
}

/// Browse for FerriScribe servers on the local network.
///
/// Spawns a background task that listens for mDNS `ServiceResolved` events
/// and sends [`DiscoveredServer`] values through the returned channel. The
/// background task exits after `timeout` elapses, at which point the
/// channel closes and `recv()` returns `None`.
///
/// # Example
///
/// ```rust,ignore
/// use std::time::Duration;
/// use medical_sharing::mdns;
///
/// let mut rx = mdns::browse(Duration::from_secs(5))?;
/// while let Some(server) = rx.recv().await {
///     println!("found: {}", server.instance_name);
/// }
/// # Ok::<(), medical_sharing::SharingError>(())
/// ```
pub fn browse(timeout: Duration) -> crate::Result<mpsc::Receiver<DiscoveredServer>> {
    let daemon = ServiceDaemon::new().map_err(|e| crate::SharingError::Mdns(e.to_string()))?;
    let receiver = daemon
        .browse(SERVICE_TYPE)
        .map_err(|e| crate::SharingError::Mdns(e.to_string()))?;
    let (tx, rx) = mpsc::channel::<DiscoveredServer>(32);
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let next = tokio::select! {
                _ = tx.closed() => break,
                res = tokio::time::timeout_at(deadline, receiver.recv_async()) => res,
            };
            match next {
                Ok(Ok(ServiceEvent::ServiceResolved(info))) => {
                    let props = info.get_properties();
                    let prop = |k: &str| props.get_property_val_str(k).map(|s| s.to_string());
                    let parse_port = |k: &str| prop(k).and_then(|s| s.parse::<u16>().ok());
                    // Read the server-advertised Tailscale DNS name from the
                    // TXT record so LAN-discovered clients can populate their
                    // `tailscale` slot without a separate Tailscale probe.
                    let tailscale_addresses =
                        prop("tailscale").map(|ts| vec![ts]).unwrap_or_default();
                    let tls_fingerprint =
                        match discovered_tls_fingerprint(props.get_property_val_str("tf")) {
                            Ok(fingerprint) => fingerprint,
                            Err(_) => continue, // A present invalid pin is never legacy HTTP.
                        };
                    let server = DiscoveredServer {
                        instance_name: info.get_fullname().to_string(),
                        host: info.get_hostname().trim_end_matches('.').to_string(),
                        addresses: info.get_addresses().iter().map(|a| a.to_string()).collect(),
                        tailscale_addresses,
                        ports: ServerPorts {
                            ollama: parse_port("ollama"),
                            whisper: parse_port("whisper"),
                            lmstudio: parse_port("lmstudio"),
                            omlx: parse_port("omlx"),
                            pairing: parse_port("pairing"),
                            vocab: parse_port("vocab"),
                        },
                        version: prop("version").unwrap_or_default(),
                        tls_fingerprint,
                    };
                    match tokio::time::timeout_at(deadline, tx.send(server)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) | Err(_) => break,
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        let _ = daemon.shutdown();
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn advertise_then_browse_finds_self() {
        if std::env::var("FERRISCRIBE_MDNS_TEST").ok().as_deref() != Some("1") {
            eprintln!("skipping: set FERRISCRIBE_MDNS_TEST=1 to run mDNS smoke test");
            return;
        }
        let ports = ServerPorts {
            ollama: Some(11435),
            whisper: Some(8081),
            lmstudio: None,
            omlx: None,
            pairing: Some(11436),
            vocab: Some(11437),
        };
        let adv = MdnsAdvertiser::start("test-instance", &ports, "0.0.0.0", None).unwrap();
        // Give the daemon a moment to publish.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut rx = browse(Duration::from_secs(3)).unwrap();
        let mut found = None;
        while let Some(d) = rx.recv().await {
            if d.instance_name.contains("test-instance") {
                found = Some(d);
                break;
            }
        }
        adv.stop();
        let d = found.expect("did not discover own advertisement");
        assert_eq!(d.ports.ollama, Some(11435));
        assert_eq!(d.ports.pairing, Some(11436));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_ports_reregisters_with_new_txt() {
        if std::env::var("FERRISCRIBE_MDNS_TEST").ok().as_deref() != Some("1") {
            eprintln!("skipping: set FERRISCRIBE_MDNS_TEST=1 to run mDNS smoke test");
            return;
        }
        let ports_v1 = ServerPorts {
            ollama: Some(11435),
            whisper: Some(8081),
            lmstudio: None,
            omlx: None,
            pairing: Some(11436),
            vocab: Some(11437),
        };
        let ports_v2 = ServerPorts {
            ollama: Some(11435),
            whisper: Some(8081),
            lmstudio: Some(1235), // LM Studio came online
            omlx: Some(8001),     // oMLX came online
            pairing: Some(11436),
            vocab: Some(11437),
        };
        let mut adv = MdnsAdvertiser::start("update-test", &ports_v1, "0.0.0.0", None).unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;

        // Re-register with v2 ports (adds lmstudio).
        adv = adv.update_ports(&ports_v2, None);
        tokio::time::sleep(Duration::from_millis(400)).await;

        let mut rx = browse(Duration::from_secs(3)).unwrap();
        let mut found = None;
        while let Some(d) = rx.recv().await {
            if d.instance_name.contains("update-test") {
                found = Some(d);
                break;
            }
        }
        adv.stop();
        let d = found.expect("did not discover own advertisement after update");
        assert_eq!(
            d.ports.lmstudio,
            Some(1235),
            "lmstudio port must appear after update_ports"
        );
        assert_eq!(
            d.ports.omlx,
            Some(8001),
            "omlx port must appear after update_ports"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browse_closes_channel_when_timeout_elapses_on_quiet_lan() {
        let mut rx = browse(Duration::from_millis(120)).unwrap();
        let finished = tokio::time::timeout(Duration::from_secs(2), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(
            finished.is_ok(),
            "mdns::browse must close its channel once timeout elapses even on a quiet LAN"
        );
    }

    #[test]
    fn mdns_advertiser_drop_shuts_down_cleanly_without_explicit_stop() {
        let ports = ServerPorts {
            ollama: Some(11435),
            whisper: Some(8081),
            lmstudio: None,
            omlx: None,
            pairing: Some(11436),
            vocab: Some(11437),
        };
        let adv = MdnsAdvertiser::start("drop-cleanup-test", &ports, "0.0.0.0", None)
            .expect("start mdns advertiser");
        assert!(!adv.stopped);
        drop(adv);
    }

    #[test]
    fn update_ports_builds_service_info_before_unregistering_and_preserves_tailscale() {
        let ports = ServerPorts {
            ollama: Some(11435),
            whisper: Some(8081),
            lmstudio: None,
            omlx: None,
            pairing: Some(11436),
            vocab: Some(11437),
        };
        let adv = MdnsAdvertiser::start(
            "update-preserve-test",
            &ports,
            "0.0.0.0",
            Some("clinic.ts.net"),
        )
        .expect("start mdns advertiser");
        let adv = adv.update_ports(&ports, None);
        assert_eq!(adv.tailscale.as_deref(), Some("clinic.ts.net"));
        let adv = adv.update_ports(&ports, Some("updated.ts.net"));
        assert_eq!(adv.tailscale.as_deref(), Some("updated.ts.net"));
        adv.stop();
    }

    #[test]
    fn mdns_service_info_includes_normalized_tf_and_preserves_across_update_ports() {
        let ports = ServerPorts {
            ollama: Some(11435),
            whisper: Some(8081),
            lmstudio: None,
            omlx: None,
            pairing: Some(11436),
            vocab: Some(11437),
        };
        let fp_upper = format!("SHA256:{}", "AB".repeat(32));
        let fp_norm = format!("sha256:{}", "ab".repeat(32));
        let info = build_service_info("tls-test", &ports, "0.97.0", None, Some(&fp_upper))
            .expect("build service info");
        assert_eq!(
            info.get_properties().get_property_val_str("tf"),
            Some(fp_norm.as_str())
        );

        let adv = MdnsAdvertiser::start_with_tls(
            "tls-preserve-test",
            &ports,
            "0.97.0",
            None,
            Some(&fp_upper),
        )
        .expect("start mdns with tls");
        assert_eq!(adv.tls_fingerprint.as_deref(), Some(fp_norm.as_str()));
        let adv = adv.update_ports(&ports, Some("clinic.ts.net"));
        assert_eq!(adv.tls_fingerprint.as_deref(), Some(fp_norm.as_str()));
        adv.stop();
    }

    #[test]
    fn mdns_discovery_distinguishes_absent_from_invalid_tls_pin() {
        assert_eq!(discovered_tls_fingerprint(None).unwrap(), None);
        for invalid in ["", "malformed", "sha256:abcd"] {
            assert!(discovered_tls_fingerprint(Some(invalid)).is_err());
        }
        let raw = format!("SHA256:{}", "AB".repeat(32));
        assert_eq!(
            discovered_tls_fingerprint(Some(&raw)).unwrap(),
            Some(format!("sha256:{}", "ab".repeat(32)))
        );
    }
}

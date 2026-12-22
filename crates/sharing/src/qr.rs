//! Encode the `ferriscribe://pair?...` URL the QR carries.
//!
//! The URL is a custom-scheme deep link that the FerriScribe client app
//! recognises. It encodes the server's hostname, LAN/Tailscale addresses,
//! all proxy ports, and the 6-digit pairing code. Decoding happens in the
//! client's TypeScript (`usePairing.svelte.ts`), so only `encode` lives
//! here.
//!
//! ## URL format
//!
//! ```text
//! ferriscribe://pair?code=042917&host=Clinic+Server&lan=192.168.1.42
//!     &op=11435&wp=8081&pp=11436&ts=clinic.tail-abc.ts.net&vp=11437
//! ```
//!
//! Query params use a `BTreeMap` for deterministic key ordering (easier
//! visual diffing of QR payloads).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Payload encoded in a `ferriscribe://pair?...` QR URL.
///
/// Contains everything a client needs to connect: server identity, network
/// addresses (LAN and/or Tailscale), all service ports, and the pairing code.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairPayload {
    /// Human-readable server name (shown in the client's server picker).
    pub host: String,
    /// LAN IPv4 address (absent when the server is Tailscale-only).
    pub lan: Option<String>,
    /// Tailscale DNS name (absent when the server is LAN-only).
    pub tailscale: Option<String>,
    /// Service ports for all proxy endpoints.
    pub ports: PairPorts,
    /// 6-digit pairing code.
    pub code: String,
}

/// Service ports carried in the QR payload.
///
/// `lmstudio`, `omlx`, and `vocab` are optional because not every server runs
/// those subsystems. A missing `vocab` port means "vocab sync unavailable" and
/// clients fall back to local vocabulary.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairPorts {
    /// Ollama auth proxy port (query param `op`).
    pub ollama: u16,
    /// Whisper auth proxy port (query param `wp`).
    pub whisper: u16,
    /// Pairing HTTP service port (query param `pp`).
    pub pairing: u16,
    /// LM Studio auth proxy port (query param `lp`). Absent when LM Studio isn't running.
    pub lmstudio: Option<u16>,
    /// oMLX auth proxy port (query param `mp`). Absent when oMLX isn't running.
    #[serde(default)]
    pub omlx: Option<u16>,
    /// Vocabulary CRUD HTTP API port (query param `vp`). `None` when the
    /// office server predates the vocab-sync feature; clients should treat
    /// absence as "vocab sync unavailable" and fall back to local vocab.
    #[serde(default)]
    pub vocab: Option<u16>,
}

/// Decoded QR payload together with the optional pinned TLS certificate
/// fingerprint (`tf` query parameter).
///
/// Kept as a wrapper around [`PairPayload`] so existing struct-literal
/// constructors of [`PairPayload`] remain source-compatible while callers
/// adopting TLS can encode/decode the `tf` pin cleanly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecodedPairPayload {
    #[serde(flatten)]
    pub payload: PairPayload,
    /// Optional pinned TLS certificate fingerprint (`sha256:<64-lowercase-hex>`),
    /// carried in QR query parameter `tf`. `None` for legacy QR codes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint: Option<String>,
}

/// Errors returned when decoding a `ferriscribe://pair?...` QR URL.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum QrDecodeError {
    #[error("invalid QR URL scheme (expected ferriscribe://pair?...)")]
    InvalidScheme,
    #[error("missing required QR parameter: {0}")]
    MissingParam(&'static str),
    #[error("invalid QR parameter '{name}': {reason}")]
    InvalidParam { name: &'static str, reason: String },
}

/// Encode a [`PairPayload`] into a `ferriscribe://pair?...` URL string
/// without a TLS fingerprint (legacy / plaintext shape).
///
/// Keys are emitted in sorted order (via `BTreeMap`) for deterministic
/// output. Values are percent-encoded.
pub fn encode(p: &PairPayload) -> String {
    encode_with_tls(p, None)
}

/// Encode a [`PairPayload`] and optional pinned TLS certificate fingerprint
/// (`tf` query parameter) into a `ferriscribe://pair?...` URL string.
///
/// Keys are emitted in sorted order (via `BTreeMap`) for deterministic
/// output. Values are percent-encoded. When `tls_fingerprint` is `None` or
/// empty, `tf` is omitted.
pub fn encode_with_tls(p: &PairPayload, tls_fingerprint: Option<&str>) -> String {
    let mut q: BTreeMap<&'static str, String> = BTreeMap::new();
    q.insert("host", p.host.clone());
    if let Some(l) = &p.lan {
        q.insert("lan", l.clone());
    }
    if let Some(t) = &p.tailscale {
        q.insert("ts", t.clone());
    }
    q.insert("op", p.ports.ollama.to_string());
    q.insert("wp", p.ports.whisper.to_string());
    q.insert("pp", p.ports.pairing.to_string());
    if let Some(l) = p.ports.lmstudio {
        q.insert("lp", l.to_string());
    }
    if let Some(m) = p.ports.omlx {
        q.insert("mp", m.to_string());
    }
    if let Some(v) = p.ports.vocab {
        q.insert("vp", v.to_string());
    }
    if let Some(fp) = tls_fingerprint.map(str::trim).filter(|s| !s.is_empty()) {
        q.insert("tf", fp.to_string());
    }
    q.insert("code", p.code.clone());
    let qs: Vec<String> = q
        .into_iter()
        .map(|(k, v)| format!("{k}={}", urlencoding::encode(&v)))
        .collect();
    format!("ferriscribe://pair?{}", qs.join("&"))
}

/// Decode a `ferriscribe://pair?...` QR URL into a [`DecodedPairPayload`],
/// preserving the optional `tf` TLS certificate fingerprint (or `None` for
/// legacy QR codes).
pub fn decode_with_tls(url: &str) -> Result<DecodedPairPayload, QrDecodeError> {
    let query = url
        .strip_prefix("ferriscribe://pair?")
        .ok_or(QrDecodeError::InvalidScheme)?;
    let query = query.split_once('#').map_or(query, |(q, _)| q);

    let mut params: BTreeMap<String, String> = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair
            .split_once('=')
            .ok_or_else(|| QrDecodeError::InvalidParam {
                name: "query",
                reason: "malformed key=value segment".into(),
            })?;
        let key = urlencoding::decode(raw_k)
            .map_err(|e| QrDecodeError::InvalidParam {
                name: "query",
                reason: e.to_string(),
            })?
            .into_owned();
        let val = urlencoding::decode(raw_v)
            .map_err(|e| QrDecodeError::InvalidParam {
                name: "query",
                reason: e.to_string(),
            })?
            .into_owned();
        params.insert(key, val);
    }

    let req_str = |name: &'static str| -> Result<String, QrDecodeError> {
        params
            .get(name)
            .cloned()
            .filter(|s| !s.is_empty())
            .ok_or(QrDecodeError::MissingParam(name))
    };
    let req_port = |name: &'static str| -> Result<u16, QrDecodeError> {
        let raw = req_str(name)?;
        raw.parse::<u16>().map_err(|e| QrDecodeError::InvalidParam {
            name,
            reason: e.to_string(),
        })
    };
    let opt_port = |name: &'static str| -> Result<Option<u16>, QrDecodeError> {
        match params.get(name).filter(|s| !s.is_empty()) {
            Some(raw) => raw
                .parse::<u16>()
                .map(Some)
                .map_err(|e| QrDecodeError::InvalidParam {
                    name,
                    reason: e.to_string(),
                }),
            None => Ok(None),
        }
    };

    let tls_fingerprint = match params.get("tf").filter(|s| !s.is_empty()) {
        Some(raw) => Some(crate::tls::normalize_fingerprint(raw).map_err(|e| {
            QrDecodeError::InvalidParam {
                name: "tf",
                reason: e.to_string(),
            }
        })?),
        None => None,
    };

    let payload = PairPayload {
        host: req_str("host")?,
        lan: params.get("lan").filter(|s| !s.is_empty()).cloned(),
        tailscale: params.get("ts").filter(|s| !s.is_empty()).cloned(),
        ports: PairPorts {
            ollama: req_port("op")?,
            whisper: req_port("wp")?,
            pairing: req_port("pp")?,
            lmstudio: opt_port("lp")?,
            omlx: opt_port("mp")?,
            vocab: opt_port("vp")?,
        },
        code: req_str("code")?,
    };

    Ok(DecodedPairPayload {
        payload,
        tls_fingerprint,
    })
}

/// Backward-compatible QR decoder that returns [`PairPayload`] (ignoring `tf`).
pub fn decode(url: &str) -> Result<PairPayload, QrDecodeError> {
    decode_with_tls(url).map(|decoded| decoded.payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PairPayload {
        PairPayload {
            host: "Clinic Server".to_string(),
            lan: Some("192.168.1.42".to_string()),
            tailscale: Some("clinic.tail-abc.ts.net".to_string()),
            ports: PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: Some(1235),
                omlx: Some(8001),
                vocab: Some(11437),
            },
            code: "123456".to_string(),
        }
    }

    #[test]
    fn encodes_all_params_in_sorted_order() {
        let url = encode(&sample());
        // Sorted keys: code, host, lan, lp, mp, op, pp, ts, vp, wp. Spaces
        // percent-encode as %20 (urlencoding crate).
        assert!(url.starts_with("ferriscribe://pair?code=123456&host=Clinic%20Server"));
        assert!(url.contains("lan=192.168.1.42"));
        assert!(url.contains("op=11435"));
        assert!(url.contains("wp=8081"));
        assert!(url.contains("pp=11436"));
        assert!(url.contains("lp=1235"));
        assert!(url.contains("mp=8001"));
        assert!(url.contains("vp=11437"));
        assert!(url.contains("ts=clinic.tail-abc.ts.net"));
    }

    #[test]
    fn omits_absent_optional_ports() {
        // Pre-oMLX shape: no lp/mp/vp params at all.
        let mut p = sample();
        p.ports.lmstudio = None;
        p.ports.omlx = None;
        p.ports.vocab = None;
        let url = encode(&p);
        assert!(!url.contains("lp="));
        assert!(!url.contains("mp="));
        assert!(!url.contains("vp="));
        assert!(!url.contains("tf="));
        assert!(url.contains("op=11435"));
    }

    #[test]
    fn round_trips_tls_fingerprint_and_decodes_legacy_qr_without_tf() {
        let p = sample();
        let fp = format!("sha256:{}", "a1b2c3d4".repeat(8));

        // TLS-pinned QR round-trips cleanly.
        let url_with_tls = encode_with_tls(&p, Some(&fp));
        assert!(url_with_tls.contains("tf=sha256%3A"));
        let decoded = decode_with_tls(&url_with_tls).expect("decode TLS QR");
        assert_eq!(decoded.payload, p);
        assert_eq!(decoded.tls_fingerprint.as_deref(), Some(fp.as_str()));
        assert_eq!(decode(&url_with_tls).expect("compat decode"), p);

        // Legacy QR without `tf` decodes with `tls_fingerprint == None`.
        let legacy_url = encode(&p);
        assert!(!legacy_url.contains("tf="));
        let legacy_decoded = decode_with_tls(&legacy_url).expect("decode legacy QR");
        assert_eq!(legacy_decoded.payload, p);
        assert_eq!(legacy_decoded.tls_fingerprint, None);

        // Uppercase `tf` normalizes to lowercase; malformed `tf` is rejected.
        let upper_url = encode_with_tls(&p, Some(&fp.to_ascii_uppercase()));
        let norm = decode_with_tls(&upper_url).expect("normalize uppercase tf");
        assert_eq!(norm.tls_fingerprint.as_deref(), Some(fp.as_str()));

        let bad_url = encode_with_tls(&p, Some("sha256:not-a-valid-hex-digest"));
        assert!(matches!(
            decode_with_tls(&bad_url),
            Err(QrDecodeError::InvalidParam { name: "tf", .. })
        ));
    }

    #[test]
    fn decode_with_tls_strips_trailing_fragment() {
        let p = sample();
        let fp = format!("sha256:{}", "a1b2c3d4".repeat(8));

        let url_with_fragment = format!("{}#ignored-fragment", encode_with_tls(&p, Some(&fp)));
        let decoded = decode_with_tls(&url_with_fragment).expect("decode with #fragment");
        assert_eq!(decoded.payload, p);
        assert_eq!(decoded.tls_fingerprint.as_deref(), Some(fp.as_str()));

        // Fragment right after the final parameter when `tf` is absent must
        // not corrupt the last port value (`wp`).
        let legacy_with_fragment = format!("{}#section", encode(&p));
        let legacy_decoded =
            decode_with_tls(&legacy_with_fragment).expect("decode legacy with #fragment");
        assert_eq!(legacy_decoded.payload, p);
        assert_eq!(legacy_decoded.tls_fingerprint, None);
    }
}

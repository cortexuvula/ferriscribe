//! Pure-function helpers that mutate AppConfig when pairing / unpairing.
//! Extracted so pair/unpair logic is unit-testable without DB or keychain.

use medical_core::types::settings::{AppConfig, SttMode};
use medical_sharing::qr::PairPorts;

/// Apply the office server's resolved address + ports to AppConfig.
/// Preserves `cfg.ai_provider` — pair does NOT change which provider is active
/// (the separate availability check in `pair_with_server` handles the case
/// where the server doesn't serve the current provider). LM Studio / oMLX
/// fields are only touched when their ports are `Some`.
pub fn apply_paired_settings(cfg: &mut AppConfig, host: &str, ports: &PairPorts) {
    cfg.stt_mode = SttMode::Remote;
    cfg.stt_remote_host = host.to_string();
    cfg.stt_remote_port = ports.whisper;
    cfg.ollama_host = host.to_string();
    cfg.ollama_port = ports.ollama;
    if let Some(lp) = ports.lmstudio {
        cfg.lmstudio_host = host.to_string();
        cfg.lmstudio_port = lp;
    }
    if let Some(mp) = ports.omlx {
        cfg.omlx_host = host.to_string();
        cfg.omlx_port = mp;
    }
}

/// Services still owned by the pairing. Refresh never has explicit Pair's
/// authority to overwrite a local/custom endpoint or a custom credential.
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct RefreshedServices {
    pub stt: bool,
    pub ollama: bool,
    pub lmstudio: bool,
    pub omlx: bool,
}

pub(super) fn refresh_paired_settings(
    cfg: &mut AppConfig,
    old: &super::PairedConnection,
    next: &PairPorts,
    host: &str,
    owns_key: impl Fn(&str) -> bool,
) -> RefreshedServices {
    let paired_host =
        |h: &str| old.lan.as_deref() == Some(h) || old.tailscale.as_deref() == Some(h);
    let bound = |h: &str, port: u16, previous: u16| paired_host(h) && port == previous;
    let optional = |h: &str, port: u16, previous: Option<u16>, default_port: u16, active: bool| {
        if let Some(previous) = previous {
            return bound(h, port, previous);
        }
        !active && port == default_port && (h.is_empty() || h == "localhost" || paired_host(h))
    };
    let changed = RefreshedServices {
        stt: next.whisper != old.ports.whisper
            && cfg.stt_mode == SttMode::Remote
            && bound(&cfg.stt_remote_host, cfg.stt_remote_port, old.ports.whisper)
            && owns_key("stt_remote_api_key"),
        ollama: next.ollama != old.ports.ollama
            && bound(&cfg.ollama_host, cfg.ollama_port, old.ports.ollama)
            && owns_key("ollama_api_key"),
        lmstudio: next.lmstudio != old.ports.lmstudio
            && next.lmstudio.is_some()
            && optional(
                &cfg.lmstudio_host,
                cfg.lmstudio_port,
                old.ports.lmstudio,
                1234,
                cfg.ai_provider == "lmstudio",
            )
            && owns_key("lmstudio_api_key"),
        omlx: next.omlx != old.ports.omlx
            && next.omlx.is_some()
            && optional(
                &cfg.omlx_host,
                cfg.omlx_port,
                old.ports.omlx,
                8000,
                cfg.ai_provider == "omlx",
            )
            && owns_key("omlx_api_key"),
    };
    if changed.stt {
        cfg.stt_remote_host = host.into();
        cfg.stt_remote_port = next.whisper;
    }
    if changed.ollama {
        cfg.ollama_host = host.into();
        cfg.ollama_port = next.ollama;
    }
    if changed.lmstudio {
        cfg.lmstudio_host = host.into();
        cfg.lmstudio_port = next.lmstudio.expect("advertised port");
    }
    if changed.omlx {
        cfg.omlx_host = host.into();
        cfg.omlx_port = next.omlx.expect("advertised port");
    }
    changed
}

/// Reset the AppConfig fields the pair flow populated, back to local defaults.
/// Preserves `cfg.ai_provider`. Clears `translation_model` so an office-server
/// override adopted during pairing does not 404 against localhost after unpair.
pub fn reset_paired_settings(cfg: &mut AppConfig) {
    cfg.stt_mode = SttMode::Local;
    cfg.stt_remote_host = String::new();
    cfg.stt_remote_port = 8080;
    cfg.ollama_host = "localhost".into();
    cfg.ollama_port = 11434;
    cfg.lmstudio_host = "localhost".into();
    cfg.lmstudio_port = 1234;
    cfg.omlx_host = "localhost".into();
    cfg.omlx_port = 8000;
    cfg.translation_model = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use medical_core::types::settings::AppConfig;

    fn ports(lmstudio: Option<u16>) -> PairPorts {
        ports_with(lmstudio, None)
    }

    fn ports_with(lmstudio: Option<u16>, omlx: Option<u16>) -> PairPorts {
        PairPorts {
            ollama: 11435,
            whisper: 8081,
            pairing: 11436,
            lmstudio,
            omlx,
            vocab: Some(11437),
        }
    }

    #[test]
    fn background_refresh_preserves_independent_local_custom_and_vocab_only_choices() {
        let old = super::super::PairedConnection {
            lan: Some("192.168.1.2".into()),
            tailscale: None,
            label: "synthetic".into(),
            ports: ports(None),
            tls_fingerprint: None,
        };
        let mut next = old.ports.clone();
        next.whisper = 8082;
        next.ollama = 11438;
        next.omlx = Some(8001);
        for local_stt in [false, true] {
            for custom_ai in ["localhost", "192.168.1.9"] {
                let mut config = AppConfig {
                    ai_provider: "lmstudio".into(),
                    lmstudio_host: custom_ai.into(),
                    stt_mode: if local_stt {
                        SttMode::Local
                    } else {
                        SttMode::Remote
                    },
                    stt_remote_host: "192.168.1.2".into(),
                    stt_remote_port: 8081,
                    ..Default::default()
                };
                let changed =
                    refresh_paired_settings(&mut config, &old, &next, "192.168.1.2", |_| true);
                assert_eq!(config.lmstudio_host, custom_ai);
                assert!(!changed.lmstudio);
                assert!(!changed.ollama);
                assert_eq!(changed.stt, !local_stt);
                assert_eq!(config.stt_remote_port, if local_stt { 8081 } else { 8082 });
                assert!(changed.omlx);
                assert_eq!(config.omlx_port, 8001);
            }
        }
        let mut config = AppConfig {
            ai_provider: "omlx".into(),
            ..Default::default()
        };
        assert!(
            !refresh_paired_settings(&mut config, &old, &next, "192.168.1.2", |_| true).omlx,
            "active local oMLX is an intentional choice"
        );
        config.ai_provider = "ollama".into();
        config.omlx_host = "127.0.0.1".into();
        assert!(
            !refresh_paired_settings(&mut config, &old, &next, "192.168.1.2", |_| true).omlx,
            "explicit loopback override is not an untouched default"
        );
        let before = serde_json::to_value(&config).unwrap();
        let mut vocab = old.ports.clone();
        vocab.vocab = Some(11439);
        assert_eq!(
            refresh_paired_settings(&mut config, &old, &vocab, "192.168.1.2", |_| true),
            RefreshedServices::default()
        );
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
        config.stt_mode = SttMode::Remote;
        config.stt_remote_host = "192.168.1.2".into();
        config.stt_remote_port = 8081;
        assert!(
            !refresh_paired_settings(&mut config, &old, &next, "192.168.1.2", |_| false).stt,
            "custom service credentials are not pairing-owned"
        );
    }

    #[test]
    fn apply_paired_settings_populates_all_three_services_when_lmstudio_present() {
        let mut cfg = AppConfig::default();
        cfg.ai_provider = "lmstudio".into();
        apply_paired_settings(&mut cfg, "192.168.4.37", &ports(Some(1235)));

        assert_eq!(cfg.stt_mode, SttMode::Remote);
        assert_eq!(cfg.stt_remote_host, "192.168.4.37");
        assert_eq!(cfg.stt_remote_port, 8081);
        assert_eq!(cfg.ollama_host, "192.168.4.37");
        assert_eq!(cfg.ollama_port, 11435);
        assert_eq!(cfg.lmstudio_host, "192.168.4.37");
        assert_eq!(cfg.lmstudio_port, 1235);
        assert_eq!(cfg.ai_provider, "lmstudio", "ai_provider must be preserved");
    }

    #[test]
    fn apply_paired_settings_leaves_lmstudio_fields_alone_when_port_is_none() {
        let mut cfg = AppConfig::default();
        let original_lmstudio_host = cfg.lmstudio_host.clone();
        let original_lmstudio_port = cfg.lmstudio_port;

        apply_paired_settings(&mut cfg, "192.168.4.37", &ports(None));

        assert_eq!(cfg.lmstudio_host, original_lmstudio_host);
        assert_eq!(cfg.lmstudio_port, original_lmstudio_port);
        assert_eq!(cfg.stt_remote_host, "192.168.4.37");
        assert_eq!(cfg.ollama_host, "192.168.4.37");
    }

    #[test]
    fn apply_paired_settings_populates_omlx_when_port_present() {
        let mut cfg = AppConfig::default();
        apply_paired_settings(&mut cfg, "192.168.4.37", &ports_with(None, Some(8001)));

        assert_eq!(cfg.omlx_host, "192.168.4.37");
        assert_eq!(cfg.omlx_port, 8001);
        assert_eq!(
            cfg.lmstudio_host, "localhost",
            "lmstudio untouched when its port is absent"
        );
    }

    #[test]
    fn apply_paired_settings_leaves_omlx_fields_alone_when_port_is_none() {
        let mut cfg = AppConfig::default();
        cfg.omlx_host = "10.9.9.9".into();
        cfg.omlx_port = 9000;
        apply_paired_settings(&mut cfg, "192.168.4.37", &ports(None));

        assert_eq!(cfg.omlx_host, "10.9.9.9");
        assert_eq!(cfg.omlx_port, 9000);
    }

    #[test]
    fn apply_paired_settings_preserves_ai_provider() {
        let mut cfg = AppConfig::default();
        cfg.ai_provider = "ollama".into();
        apply_paired_settings(&mut cfg, "10.0.0.5", &ports(Some(1235)));
        assert_eq!(cfg.ai_provider, "ollama");

        let mut cfg2 = AppConfig::default();
        cfg2.ai_provider = "lmstudio".into();
        apply_paired_settings(&mut cfg2, "10.0.0.5", &ports(Some(1235)));
        assert_eq!(cfg2.ai_provider, "lmstudio");
    }

    #[test]
    fn reset_paired_settings_returns_to_local_defaults() {
        let mut cfg = AppConfig::default();
        cfg.ai_provider = "ollama".into();
        cfg.translation_model = Some("Qwen3-4B".into());
        apply_paired_settings(&mut cfg, "192.168.4.37", &ports(Some(1235)));
        assert_eq!(cfg.stt_mode, SttMode::Remote);

        reset_paired_settings(&mut cfg);

        assert_eq!(cfg.stt_mode, SttMode::Local);
        assert_eq!(cfg.stt_remote_host, "");
        assert_eq!(cfg.stt_remote_port, 8080);
        assert_eq!(cfg.ollama_host, "localhost");
        assert_eq!(cfg.ollama_port, 11434);
        assert_eq!(cfg.lmstudio_host, "localhost");
        assert_eq!(cfg.lmstudio_port, 1234);
        assert_eq!(cfg.omlx_host, "localhost");
        assert_eq!(cfg.omlx_port, 8000);
        assert_eq!(cfg.translation_model, None);
        assert_eq!(cfg.ai_provider, "ollama", "ai_provider must be preserved");
    }
}

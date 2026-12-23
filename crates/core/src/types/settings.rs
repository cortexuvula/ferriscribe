//! Application configuration types.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::agent::AgentSettings;

/// How speech-to-text is performed.
///
/// Selected in the settings UI. [`Local`](SttMode::Local) uses in-process
/// whisper-rs; [`Remote`](SttMode::Remote) sends audio to an
/// OpenAI-compatible Whisper server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SttMode {
    /// In-process whisper-rs on this machine.
    #[default]
    Local,
    /// HTTP POST to an OpenAI-compatible Whisper server.
    Remote,
}

/// Local speech recognition engine. Also names the engine a paired client
/// asks its office server for on the remote path (`stt_remote_engine`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LocalSttEngine {
    #[default]
    Whisper,
    Cohere,
}

impl LocalSttEngine {
    /// Wire token for the `x-ferriscribe-stt-engine` header (client request
    /// and authoritative server response).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Whisper => "whisper",
            Self::Cohere => "cohere",
        }
    }

    /// The other engine — the one this is not.
    pub const fn other(self) -> Self {
        match self {
            Self::Whisper => Self::Cohere,
            Self::Cohere => Self::Whisper,
        }
    }

    /// Parse the wire token as a closed enum. Anything else — other spellings,
    /// casing, padding — is `None`, never a guess.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "whisper" => Some(Self::Whisper),
            "cohere" => Some(Self::Cohere),
            _ => None,
        }
    }
}

/// Languages Cohere Transcribe 2.0 accepts. Auto-detect, Hindi (`hi`), and
/// Russian (`ru`) are not among them. Mirrors `COHERE_LANGUAGE_CODES` in
/// `src/lib/types/index.ts`.
pub const COHERE_LANGUAGE_CODES: [&str; 14] = [
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

/// Whether Cohere can transcribe `language` (base code of a BCP-47 tag).
pub fn cohere_supports_language(language: &str) -> bool {
    let code = language
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    COHERE_LANGUAGE_CODES.contains(&code.as_str())
}

fn default_cohere_model() -> String {
    "cohere-transcribe-2.0".into()
}

/// Supported local AI inference providers (closed enum).
///
/// Strongly typed counterpart to [`SUPPORTED_AI_PROVIDERS`]. Canonical order
/// in [`AiProviderId::ALL`] is `ollama`, `lmstudio`, `omlx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AiProviderId {
    Ollama,
    LmStudio,
    Omlx,
}

impl AiProviderId {
    /// All supported AI providers in canonical wire/display order.
    pub const ALL: [AiProviderId; 3] = [Self::Ollama, Self::LmStudio, Self::Omlx];

    /// Parse a wire identifier as a closed enum. Anything else — unknown
    /// names, uppercase, or surrounding whitespace — returns `None`, never a
    /// guess.
    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "ollama" => Some(Self::Ollama),
            "lmstudio" => Some(Self::LmStudio),
            "omlx" => Some(Self::Omlx),
            _ => None,
        }
    }

    /// Canonical wire identifier (`"ollama"`, `"lmstudio"`, `"omlx"`).
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::LmStudio => "lmstudio",
            Self::Omlx => "omlx",
        }
    }

    /// Human-readable display label (`"Ollama"`, `"LM Studio"`, `"oMLX"`).
    pub const fn display_name(&self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::Omlx => "oMLX",
        }
    }

    /// Default local TCP port for this provider's server.
    pub const fn default_port(&self) -> u16 {
        match self {
            Self::Ollama => 11434,
            Self::LmStudio => 1234,
            Self::Omlx => 8000,
        }
    }

    /// Key-storage slot name holding this provider's optional API / bearer key.
    pub const fn api_key_slot(&self) -> &'static str {
        match self {
            Self::Ollama => "ollama_api_key",
            Self::LmStudio => "lmstudio_api_key",
            Self::Omlx => "omlx_api_key",
        }
    }
}

impl std::fmt::Display for AiProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// AI providers supported at runtime.
///
/// Used by [`AppConfig::migrate`] to reject stale values left over from
/// older versions of the app that supported cloud providers. Valid values
/// are the local inference servers: `"lmstudio"`, `"ollama"`, and `"omlx"`.
pub const SUPPORTED_AI_PROVIDERS: &[&str] = &["lmstudio", "ollama", "omlx"];

/// Supported TTS provider names. Only local TTS is supported — AGENTS.md
/// forbids hosted AI APIs, so cloud providers (e.g. ElevenLabs) were removed.
pub const SUPPORTED_TTS_PROVIDERS: &[&str] = &["local"];

// ---------------------------------------------------------------------------
// Enums
// ---------------------------------------------------------------------------

/// UI theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    System,
    #[default]
    Dark,
    Light,
}

/// ICD coding version used when generating SOAP notes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum IcdVersion {
    #[default]
    Icd9,
    Icd10,
    Icd11,
    Both,
}

/// The SOAP note template style.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum SoapTemplate {
    #[default]
    FollowUp,
    NewPatient,
    Telehealth,
    Emergency,
    Pediatric,
    Geriatric,
}

// ---------------------------------------------------------------------------
// ContextTemplate
// ---------------------------------------------------------------------------

/// A named snippet of clinical context text the user can apply to the
/// Patient Context field at recording time.
///
/// Stored in [`AppConfig::custom_context_templates`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextTemplate {
    /// Display name shown in the template picker.
    pub name: String,
    /// The context text to insert.
    pub body: String,
}

// ---------------------------------------------------------------------------
// SoapNoteSettings
// ---------------------------------------------------------------------------

/// ICD coding settings for SOAP generation.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SoapNoteSettings {
    pub icd_code_version: IcdVersion,
}

// ---------------------------------------------------------------------------
// Default helpers
// ---------------------------------------------------------------------------

fn default_language() -> String {
    "en-US".into()
}

fn default_translation_provider_language() -> String {
    "en".into()
}

fn default_true() -> bool {
    true
}

fn default_conditions() -> Vec<String> {
    [
        "Hypertension",
        "Type 2 diabetes",
        "Hyperlipidemia",
        "Asthma",
        "COPD",
        "Hypothyroidism",
        "Atrial fibrillation",
        "Coronary artery disease",
        "CKD (chronic kidney disease)",
        "GERD",
        "Anxiety",
        "Depression",
        "Osteoarthritis",
        "Obesity",
        "Sleep apnea",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

fn default_sample_rate() -> u32 {
    44100
}

fn default_channels() -> u16 {
    1
}

fn default_ai_provider() -> String {
    "lmstudio".into()
}

fn default_ai_model() -> String {
    String::new()
}

fn default_whisper_model() -> String {
    "large-v3-turbo".into()
}

fn default_tts_provider() -> String {
    "local".into()
}

fn default_tts_voice() -> String {
    "default".into()
}

fn default_temperature() -> f32 {
    0.2
}

fn default_icd_version() -> IcdVersion {
    IcdVersion::default()
}

fn default_soap_template() -> SoapTemplate {
    SoapTemplate::default()
}

fn default_embedding_model() -> String {
    String::new()
}

fn default_search_top_k() -> u32 {
    5
}

fn default_mmr_lambda() -> f32 {
    0.7
}

fn default_autosave_enabled() -> bool {
    true
}

fn default_autosave_interval_secs() -> u64 {
    60
}

fn default_quick_continue_mode() -> bool {
    true
}

fn default_max_background_workers() -> u32 {
    2
}

fn default_show_processing_notifications() -> bool {
    true
}

fn default_auto_retry_failed() -> bool {
    true
}

fn default_auto_generate_soap() -> bool {
    false
}

fn default_soap_notification_sound() -> bool {
    true
}

fn default_max_retry_attempts() -> u32 {
    3
}

/// The trash undo windows the UI offers, in days. This is the single allowlist:
/// the backend save path rejects anything else and the read path maps anything
/// else to [`default_trash_retention_days`], so the stored value, the sweeper,
/// and the countdown label can never disagree.
pub const TRASH_RETENTION_DAYS_CHOICES: [u32; 5] = [2, 7, 14, 21, 30];

/// The previous hardcoded trash window — also the fallback for every config
/// that predates the setting, and the fail-closed value for an invalid one.
fn default_trash_retention_days() -> u32 {
    30
}

/// Resolve a possibly-untrusted trash window to one the app will act on.
///
/// Fail closed: an unsupported or zero value resolves to the 30-day default
/// rather than to a shorter window. Purge is irreversible (rows, transcripts,
/// notes and audio), so a corrupt setting must never authorise an aggressive
/// deletion schedule.
pub fn effective_trash_retention_days(days: u32) -> u32 {
    if TRASH_RETENTION_DAYS_CHOICES.contains(&days) {
        days
    } else {
        default_trash_retention_days()
    }
}

/// Tolerate an explicit JSON `null` for the trash window.
///
/// A plain `u32` would reject `null`, and `SettingsRepo::load_config` treats any
/// parse error as "reset the entire `AppConfig` to defaults" — one null field
/// would silently wipe every unrelated setting. Mapping null to the default
/// keeps a single bad field from taking the whole config with it.
fn deserialize_trash_retention_days<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<u32>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_else(default_trash_retention_days))
}

fn default_window_width() -> u32 {
    1200
}

fn default_window_height() -> u32 {
    800
}

fn default_auto_index_rag() -> bool {
    true
}

fn default_lmstudio_host() -> String {
    "localhost".into()
}

fn default_lmstudio_port() -> u16 {
    1234
}

fn default_stt_remote_port() -> u16 {
    8080
}

fn default_stt_remote_model() -> String {
    "whisper-1".into()
}

fn default_ollama_host() -> String {
    "localhost".into()
}

fn default_ollama_port() -> u16 {
    11434
}

fn default_omlx_host() -> String {
    "localhost".into()
}

fn default_omlx_port() -> u16 {
    8000
}

fn default_vocabulary_enabled() -> bool {
    true
}

fn default_medical_dict_enabled() -> bool {
    true
}

fn default_rsvp_wpm() -> u32 {
    300
}

fn default_rsvp_font_size() -> u32 {
    48
}

fn default_rsvp_chunk_size() -> u8 {
    1
}

fn default_rsvp_dark_theme() -> bool {
    true
}

fn default_rsvp_show_context() -> bool {
    false
}

fn default_rsvp_audio_cue() -> bool {
    false
}

fn default_rsvp_auto_start() -> bool {
    true
}

fn default_rsvp_remember_sections() -> bool {
    false
}

fn default_rsvp_remembered_sections() -> Vec<String> {
    Vec::new()
}

/// Credential wrapper whose `Debug` redacts the value — the `RemoteEndpoint`
/// precedent ("bearer tokens must not leak to logs"). Serializes as a plain
/// string, so the wire format and TS types are unchanged.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretString(#[serde(default)] pub String);

// Manual Debug — the derived one would print the credential verbatim
// into any {:?}/tracing/panic sink.
impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

impl SecretString {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

// ---------------------------------------------------------------------------
// AppConfig
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Stage07 B2b2: source-side backup qualification expectations
// ---------------------------------------------------------------------------

/// Hard bounds shared with the backup crate's raw-JSON import path.
pub const BACKUP_QUALIFICATION_JSON_MAX: usize = 64 * 1024;
pub const BACKUP_TRUST_ROOT_PEM_MAX: usize = 32 * 1024;

/// Stage07 B2b2: admin-provided NONSECRET source trust/expectations
/// export, manually imported by the source operator (Settings → Backup).
///
/// This is NOT the verifier configuration and NEVER contains a
/// verifier/admin token, target state key, wrapping key or secret path —
/// only the public identity the source must hold the target to before it
/// is allowed to upload, plus an optional public CA pin for the
/// transport. Strict snake_case JSON v1, `deny_unknown_fields`;
/// duplicates are rejected by the raw-text scanner in
/// `medical_backup::source_remote::parse_qualification_json` (serde
/// alone collapses repeated keys), which also enforces the size caps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupSourceQualification {
    pub version: u64,
    /// HTTPS origin only (scheme https, no userinfo/query/fragment, path
    /// empty or `/`). Normalized once at import; must equal the active
    /// configured source target URL before any upload.
    pub target_url: String,
    pub target_id: String,
    /// 64 lowercase hex chars — the wrapping key's recovery domain.
    pub recovery_domain: String,
    /// Positive.
    pub key_epoch: u64,
    /// Positive; the verifier epoch the source EXPECTS the target to
    /// report (no trust-on-first-use from capabilities).
    pub verifier_epoch: u64,
    /// "DEVICE" (this stage's automatic source job) or "LIBRARY"
    /// (existing library build/drill slots). "DB_ONLY" never qualifies.
    pub scope: String,
    /// Explicit admin-selected public CA (single PEM `CERTIFICATE`
    /// block, ≤ [`BACKUP_TRUST_ROOT_PEM_MAX`] bytes) pinning the checked
    /// transport to exactly that root. `None` = ordinary unconfined
    /// production TLS against the platform verifier — never an
    /// insecure/invalid-cert bypass.
    #[serde(default)]
    pub trust_root_pem: Option<String>,
}

impl BackupSourceQualification {
    /// Bounded NONSECRET shape validation (no network, no secrets).
    /// Identity/capability/transport validation against the live target
    /// happens in `medical_backup::source_remote`.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "qualification version {} not supported (expected 1)",
                self.version
            ));
        }
        // HTTPS origin: the same strict rule the verifier config applies.
        let parsed =
            reqwest::Url::parse(&self.target_url).map_err(|e| format!("target_url: {e}"))?;
        if parsed.scheme() != "https" {
            return Err("target_url must be an HTTPS origin".into());
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("target_url must not carry userinfo".into());
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err("target_url must not carry a query or fragment".into());
        }
        match parsed.path() {
            "" | "/" => {}
            other => {
                return Err(format!(
                    "target_url path must be empty or / (got {other:?})"
                ));
            }
        }
        if parsed.host_str().is_none() {
            return Err("target_url must have a host".into());
        }
        if uuid::Uuid::parse_str(&self.target_id).is_err() {
            return Err("target_id must be a UUID".into());
        }
        let domain_ok = self.recovery_domain.len() == 64
            && self
                .recovery_domain
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !domain_ok {
            return Err("recovery_domain must be exactly 64 lowercase hex chars".into());
        }
        if self.key_epoch == 0 || self.verifier_epoch == 0 {
            return Err("key_epoch and verifier_epoch must be positive".into());
        }
        if self.scope != "DEVICE" && self.scope != "LIBRARY" {
            return Err(format!(
                "unsupported scope {:?} (DEVICE or LIBRARY; DB_ONLY never qualifies)",
                self.scope
            ));
        }
        if let Some(pem) = &self.trust_root_pem {
            if pem.len() > BACKUP_TRUST_ROOT_PEM_MAX {
                return Err("trust_root_pem exceeds the 32 KiB cap".into());
            }
            // Exactly ONE CERTIFICATE block with a well-formed fence.
            let begins = pem.matches("-----BEGIN CERTIFICATE-----").count();
            let ends = pem.matches("-----END CERTIFICATE-----").count();
            if begins != 1 || ends != 1 {
                return Err("trust_root_pem must be exactly one PEM CERTIFICATE block".into());
            }
            if !pem.trim().starts_with("-----BEGIN CERTIFICATE-----")
                || !pem.trim().ends_with("-----END CERTIFICATE-----")
            {
                return Err("trust_root_pem block fence is malformed".into());
            }
        }
        Ok(())
    }

    /// Normalized origin comparison against the actively configured
    /// target URL (trailing-slash tolerant; a CLI URL override that does
    /// not match the saved expectations is a refusal, never a silent
    /// reuse of mismatched expectations).
    pub fn matches_target_url(&self, configured: &str) -> bool {
        let norm = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
        norm(&self.target_url) == norm(configured)
    }
}

/// The full application configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    // General
    #[serde(default)]
    pub theme: Theme,
    #[serde(default = "default_language")]
    pub language: String,
    /// Physician's language for the Translate tab (BCP-47 base code, e.g.
    /// "en"). Provider utterances are translated from this language.
    #[serde(default = "default_translation_provider_language")]
    pub translation_provider_language: String,
    /// Patient's language for the Translate tab (BCP-47 base code, e.g.
    /// "zh"). Empty string means "not chosen yet" — the tab prompts on first
    /// use and persists the choice here.
    #[serde(default)]
    pub translation_patient_language: String,
    #[serde(default)]
    pub storage_path: Option<String>,

    // Audio
    #[serde(default)]
    pub input_device: Option<String>,
    #[serde(default = "default_sample_rate")]
    pub sample_rate: u32,
    #[serde(default = "default_channels")]
    pub channels: u16,

    // Providers
    #[serde(default = "default_ai_provider")]
    pub ai_provider: String,
    #[serde(default = "default_ai_model")]
    pub ai_model: String,
    /// Vision-capable model name for OCR (e.g. "glm-ocr").
    /// If None, falls back to `ai_model` for OCR.
    #[serde(default)]
    pub ocr_model: Option<String>,
    /// Model used by the Translate tab's live translation. If None or
    /// empty, falls back to `ai_model` — conversational translation needs
    /// far less model than note generation, so pointing this at a small
    /// (1-4 B) model makes utterance turnaround much faster.
    #[serde(default)]
    pub translation_model: Option<String>,
    #[serde(default = "default_whisper_model")]
    pub whisper_model: String,
    #[serde(default = "default_tts_provider")]
    pub tts_provider: String,
    #[serde(default = "default_tts_voice")]
    pub tts_voice: String,
    // LM Studio remote server
    #[serde(default = "default_lmstudio_host")]
    pub lmstudio_host: String,
    #[serde(default = "default_lmstudio_port")]
    pub lmstudio_port: u16,
    /// Disable the reasoning/"thinking" phase for LM Studio models (Qwen3
    /// & co.). LM Studio drops API-level thinking parameters, so the
    /// provider injects an assistant prefill with a pre-closed `<think>`
    /// block instead. Default `false` — opt-in, saves minutes of latency
    /// per SOAP note on thinking models.
    #[serde(default)]
    pub lmstudio_disable_thinking: bool,

    // STT mode selection
    #[serde(default)]
    pub stt_mode: SttMode,
    #[serde(default)]
    pub local_stt_engine: LocalSttEngine,
    #[serde(default = "default_cohere_model")]
    pub cohere_model: String,
    // Remote Whisper server (when stt_mode == Remote)
    #[serde(default)]
    pub stt_remote_host: String,
    #[serde(default = "default_stt_remote_port")]
    pub stt_remote_port: u16,
    #[serde(default = "default_stt_remote_model")]
    pub stt_remote_model: String,
    /// Engine this client asks its paired office server for. `None` (the
    /// default, and every config saved before this field existed) follows
    /// the server's active engine — no `x-ferriscribe-stt-engine` request
    /// header is sent. The server's response header stays authoritative.
    #[serde(default)]
    pub stt_remote_engine: Option<LocalSttEngine>,

    // Ollama server (local or remote on LAN)
    #[serde(default = "default_ollama_host")]
    pub ollama_host: String,
    #[serde(default = "default_ollama_port")]
    pub ollama_port: u16,
    /// Disable the reasoning/"thinking" phase for Ollama models (Qwen3 &
    /// co.). Sends `reasoning_effort: "none"` on the OpenAI-compatible
    /// endpoint. Default `false` — opt-in, saves minutes of latency per
    /// SOAP note on thinking models.
    #[serde(default)]
    pub ollama_disable_thinking: bool,

    // oMLX server (local MLX inference for Apple Silicon)
    #[serde(default = "default_omlx_host")]
    pub omlx_host: String,
    #[serde(default = "default_omlx_port")]
    pub omlx_port: u16,
    /// Disable the reasoning/"thinking" phase for oMLX models (Qwen3 &
    /// co.). oMLX renders mlx-lm's Jinja chat templates but drops
    /// API-level thinking parameters, so the provider injects an assistant
    /// prefill with a pre-closed `<think>` block instead (same strategy as
    /// LM Studio). Default `false` — opt-in, saves minutes of latency per
    /// SOAP note on thinking models.
    #[serde(default)]
    pub omlx_disable_thinking: bool,

    // Temperature
    #[serde(default = "default_temperature")]
    pub temperature: f32,

    // Processing
    #[serde(default)]
    pub auto_generate_referral: bool,
    #[serde(default)]
    pub auto_generate_letter: bool,
    #[serde(default = "default_auto_generate_soap")]
    pub auto_generate_soap: bool,
    /// Play a short local chime when a SOAP note finishes generating.
    /// Purely local (Web Audio synthesis in the app webview) — no TTS
    /// provider, no audio asset, no network. Frontend-only concern; the
    /// backend just persists the preference.
    #[serde(default = "default_soap_notification_sound")]
    pub soap_notification_sound: bool,
    #[serde(default = "default_auto_index_rag")]
    pub auto_index_rag: bool,
    #[serde(default = "default_vocabulary_enabled")]
    pub vocabulary_enabled: bool,
    #[serde(default = "default_medical_dict_enabled")]
    pub medical_dict_enabled: bool,
    // Diarization: cap the number of speaker clusters. When set, the greedy
    // clustering algorithm merges the most-similar centroids until the count
    // is at or below this value. `None` means no limit (auto-detect).
    #[serde(default)]
    pub max_speakers: Option<u32>,
    /// Diarization master switch — off by default. When false, transcription
    /// never runs speaker diarization (regardless of the models on disk) and
    /// transcripts carry no speaker labels. When true, the local/remote STT
    /// providers run pyannote diarization alongside Whisper, subject to the
    /// models being present (missing models degrade to unlabeled text with a
    /// surfaced warning, never a hard failure).
    ///
    /// Labels are neutral ("Speaker 1", "Speaker 2", …) with NO clinical
    /// role inference — the model cannot tell doctor from patient and must
    /// never pretend to. See docs/design/speaker-labelling.md.
    #[serde(default)]
    pub diarize: bool,
    /// Run live background diarization during recording so speaker labels are
    /// ready almost immediately after Stop (~<50 ms clustering instead of a
    /// full post-stop scan). Default `true`.
    #[serde(default = "default_true")]
    pub diarization_streaming: bool,
    /// Opt-in post-diarization local-LLM turn-seam refinement (TPST-verified,
    /// strict verbatim text preservation — never modifies any word). Default
    /// `false`.
    #[serde(default)]
    pub diarization_llm_refine: bool,
    /// Opt-in conservative local-LLM Clinician / Patient role labeling (only
    /// relabels when confidence clears threshold; falls back to neutral
    /// `"Speaker N"` labels otherwise). Default `false`.
    #[serde(default)]
    pub diarization_role_labels: bool,
    // RSVP speed-reader
    #[serde(default = "default_rsvp_wpm")]
    pub rsvp_wpm: u32,
    #[serde(default = "default_rsvp_font_size")]
    pub rsvp_font_size: u32,
    #[serde(default = "default_rsvp_chunk_size")]
    pub rsvp_chunk_size: u8,
    #[serde(default = "default_rsvp_dark_theme")]
    pub rsvp_dark_theme: bool,
    #[serde(default = "default_rsvp_show_context")]
    pub rsvp_show_context: bool,
    #[serde(default = "default_rsvp_audio_cue")]
    pub rsvp_audio_cue: bool,
    #[serde(default = "default_rsvp_auto_start")]
    pub rsvp_auto_start: bool,
    #[serde(default = "default_rsvp_remember_sections")]
    pub rsvp_remember_sections: bool,
    #[serde(default = "default_rsvp_remembered_sections")]
    pub rsvp_remembered_sections: Vec<String>,
    #[serde(default)]
    pub custom_context_templates: Vec<ContextTemplate>,
    #[serde(default = "default_icd_version")]
    pub icd_version: IcdVersion,

    // Templates
    #[serde(default = "default_soap_template")]
    pub soap_template: SoapTemplate,
    /// Selected specialty prompt pack (`medical_processing::specialty` pack
    /// `id`). `None`/empty = the built-in family-medicine defaults. The
    /// selected pack's per-doc-type prompt artifacts override the built-in
    /// prompts (assembled with the compiled-in safety block) but LOSE to the
    /// per-doc-type `custom_*_prompt` free-text overrides below.
    #[serde(default)]
    pub specialty: Option<String>,
    #[serde(default)]
    pub custom_soap_prompt: Option<String>,
    #[serde(default)]
    pub custom_referral_prompt: Option<String>,
    #[serde(default)]
    pub custom_letter_prompt: Option<String>,
    /// Optional custom system prompt for the standalone Letter Writer
    /// (OCR → letter). When None/empty, the built-in default is used.
    #[serde(default)]
    pub custom_letter_writer_prompt: Option<String>,
    #[serde(default)]
    pub custom_synopsis_prompt: Option<String>,
    #[serde(default)]
    pub custom_peer_discussion_prompt: Option<String>,

    // RAG
    #[serde(default = "default_embedding_model")]
    pub embedding_model: String,
    #[serde(default = "default_search_top_k")]
    pub search_top_k: u32,
    #[serde(default = "default_mmr_lambda")]
    pub mmr_lambda: f32,

    // Autosave
    #[serde(default = "default_autosave_enabled")]
    pub autosave_enabled: bool,
    #[serde(default = "default_autosave_interval_secs")]
    pub autosave_interval_secs: u64,

    // Features
    #[serde(default = "default_quick_continue_mode")]
    pub quick_continue_mode: bool,
    #[serde(default = "default_max_background_workers")]
    pub max_background_workers: u32,
    #[serde(default = "default_show_processing_notifications")]
    pub show_processing_notifications: bool,
    #[serde(default = "default_auto_retry_failed")]
    pub auto_retry_failed: bool,
    #[serde(default = "default_max_retry_attempts")]
    pub max_retry_attempts: u32,

    // Retention
    /// Per-machine recordings retention policy — soft-delete recordings
    /// older than this many days. `None` = keep forever (default).
    #[serde(default)]
    pub retention_days: Option<u32>,

    /// Trash undo window in days — how long a recording stays in Trash before
    /// it is permanently deleted. Counted from each recording's own
    /// local Trash clock (`local_deleted_at`, or `deleted_at` for local/legacy
    /// deletions), never from the moment this setting changed.
    ///
    /// Pre-existing configs deserialize to 30, the window that was hardcoded
    /// before this became user-settable, so upgrades change no behaviour. Only
    /// the values in [`TRASH_RETENTION_DAYS_CHOICES`] are honoured; anything
    /// else falls back to 30 (see [`effective_trash_retention_days`]) — a
    /// corrupt or unsupported window must never shorten the undo period.
    #[serde(
        default = "default_trash_retention_days",
        deserialize_with = "deserialize_trash_retention_days"
    )]
    pub trash_retention_days: u32,

    // Window
    #[serde(default = "default_window_width")]
    pub window_width: u32,
    #[serde(default = "default_window_height")]
    pub window_height: u32,

    // Sub-configs
    #[serde(default)]
    pub soap_note_settings: SoapNoteSettings,
    #[serde(default)]
    pub agent_settings: HashMap<String, AgentSettings>,

    // Endpoint policy
    /// Opt-out for the local-only AI/STT endpoint allowlist. When `true`,
    /// `validate_local_endpoint` accepts public hosts. Default `false`.
    /// See `crates/core/src/endpoint_policy.rs`.
    #[serde(default)]
    pub allow_public_endpoint: bool,

    // Off-machine backup (configured by Settings → Backup; the schedule
    // itself is a launchd agent invoking the bundled sidecar, NOT the app)
    /// Backup target agent URL (e.g. http://100.64.0.2:8741). None until
    /// the user configures the target.
    #[serde(default)]
    pub backup_target_url: Option<String>,
    /// Append token for the backup target. Stored here (encrypted DB) so
    /// the in-app "Back up now" reuses the scheduled job's credentials.
    /// The admin/prune token NEVER lives on this machine.
    #[serde(default)]
    pub backup_append_token: Option<SecretString>,
    /// Folder destination for backups (USB / network / cloud-synced
    /// folder), alternative to `backup_target_url`. Mutually exclusive
    /// with it; configuring one clears the other. Absolute path.
    #[serde(default)]
    pub backup_dest_path: Option<String>,
    /// Stage07 B2b2: imported NONSECRET source expectations for the agent
    /// target (see [`BackupSourceQualification`]). Cleared whenever the
    /// destination moves to a folder or a different target URL; a time-only
    /// reinstall against the same target preserves it.
    #[serde(default)]
    pub backup_source_qualification: Option<BackupSourceQualification>,

    // Onboarding
    /// `true` once the user has completed (or skipped through) the first-run
    /// onboarding wizard. The wizard is shown only when this is `false` AND no
    /// prior config existed (existing installs are auto-marked in `get_settings`).
    #[serde(default)]
    pub onboarding_completed: bool,

    /// ISO-8601 timestamp of when the user accepted the Terms of Service
    /// (TERMS_OF_SERVICE.md). `None` until accepted — the app gates on this
    /// exactly once. Amendments are governed by §13.2 of the Terms (continued
    /// use constitutes acceptance), so a single timestamp suffices.
    #[serde(default)]
    pub tos_accepted_at: Option<String>,

    // Updates
    /// When true, the app checks GitHub Releases for updates on launch and
    /// every 12h. The user consents to this in onboarding and can toggle it in
    /// Settings → About. Default true (the recommended path). The check is an
    /// anonymous GET for latest.json — no PHI transmitted.
    #[serde(default = "default_true")]
    pub auto_update_check: bool,

    // Quick-add condition chips
    /// User-customizable list of conditions shown as clickable chips under
    /// "Known conditions" in both the Record tab sidebar and the Generate tab.
    /// Default is a set of common chronic conditions; the user can add/remove
    /// to match their practice. Empty vec for fresh installs is backfilled by
    /// the frontend when the list is empty (see default_conditions).
    #[serde(default = "default_conditions")]
    pub custom_conditions: Vec<String>,

    // Training corpus
    /// When true, every successful SOAP generation is captured into the
    /// `generations` table for the training-corpus feature. Defaults to
    /// false — captures are opt-in. See
    /// docs/superpowers/specs/2026-05-11-training-corpus-design.md.
    #[serde(default)]
    pub capture_for_training: bool,

    // Condition chip sync
    /// When true, condition chip presets sync two-way between this machine
    /// and the paired server via the vocab API. Defaults to false — each
    /// machine keeps its own list unless the user opts in.
    #[serde(default)]
    pub sync_condition_chips: bool,

    // User dictionary sync
    /// When true, the per-user spellcheck dictionary syncs two-way between
    /// this machine and the paired server via the vocab API. Defaults to
    /// false — each machine keeps its own dictionary unless the user opts in.
    #[serde(default)]
    pub sync_user_dictionary: bool,

    // Content sync
    /// When true, patient content (transcripts, SOAP notes, letters, peer
    /// discussions, audio) syncs two-way between this machine and a paired
    /// server over Tailscale. Requires Tailscale on both machines. Defaults
    /// to false.
    #[serde(default)]
    pub sync_content: bool,

    // Screenshot-region OCR (v0.75)
    /// When true, the app registers the screenshot-OCR global hotkey at
    /// startup: press it, drag-select a screen region, the captured pixels
    /// are OCR'd through the local vision model and the text lands on the
    /// clipboard. Under Wayland the OS-level hotkey must instead be bound by
    /// the compositor (the in-app trigger works everywhere).
    #[serde(default = "default_true")]
    pub screenshot_ocr_hotkey_enabled: bool,
    /// Accelerator string for the screenshot-OCR hotkey (Tauri/global-hotkey
    /// syntax, e.g. "CmdOrCtrl+Alt+O"). `None`/empty = the default binding.
    #[serde(default)]
    pub screenshot_ocr_hotkey: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("AppConfig default deserialization should never fail")
    }
}

impl AppConfig {
    /// Migrate deserialized config values to match the current supported set.
    ///
    /// Run after deserialization; silently corrects values that are no
    /// longer valid (e.g. cloud provider names like `"openai"` or
    /// `"anthropic"` left over from older versions are migrated to
    /// `"lmstudio"`).
    ///
    /// Note: `diarize` needs no explicit migration case — it is new, has no
    /// legacy predecessor flag, and `#[serde(default)]` yields `false`
    /// (the intended default-off state) for every pre-existing config JSON.
    pub fn migrate(&mut self) {
        if !SUPPORTED_AI_PROVIDERS.contains(&self.ai_provider.as_str()) {
            tracing::warn!(
                stale = %self.ai_provider,
                "ai_provider migrated to 'lmstudio' (cloud providers are no longer supported)"
            );
            self.ai_provider = "lmstudio".into();
        }

        // Migrate the removed cloud TTS provider to local. AGENTS.md forbids
        // hosted AI APIs; the ElevenLabs provider was deleted, so any config
        // still naming it (or any non-local value) is migrated via a positive
        // allowlist (mirrors the ai_provider migration pattern).
        if !SUPPORTED_TTS_PROVIDERS.contains(&self.tts_provider.as_str()) {
            tracing::warn!(
                stale = %self.tts_provider,
                "tts_provider migrated to 'local' (cloud TTS providers are no longer supported)"
            );
            self.tts_provider = "local".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_values() {
        let config = AppConfig::default();
        assert_eq!(config.theme, Theme::Dark);
        assert_eq!(config.language, "en-US");
        assert_eq!(config.sample_rate, 44100);
        assert_eq!(config.channels, 1);
        assert_eq!(config.ai_provider, "lmstudio");
        assert_eq!(config.ai_model, "");
        assert_eq!(config.whisper_model, "large-v3-turbo");
        assert_eq!(config.tts_provider, "local");
        assert_eq!(config.tts_voice, "default");
        assert!((config.temperature - 0.2).abs() < f32::EPSILON);
        assert!(!config.auto_generate_referral);
        assert!(!config.auto_generate_letter);
        assert!(!config.auto_generate_soap);
        assert!(config.auto_index_rag);
        assert_eq!(config.icd_version, IcdVersion::Icd9);
        assert_eq!(config.soap_template, SoapTemplate::FollowUp);
        assert_eq!(config.embedding_model, "");
        assert_eq!(config.search_top_k, 5);
        assert!((config.mmr_lambda - 0.7).abs() < f32::EPSILON);
        assert!(config.autosave_enabled);
        assert_eq!(config.autosave_interval_secs, 60);
        assert!(config.quick_continue_mode);
        assert_eq!(config.max_background_workers, 2);
        assert!(config.show_processing_notifications);
        assert!(config.auto_retry_failed);
        assert_eq!(config.max_retry_attempts, 3);
        assert_eq!(config.window_width, 1200);
        assert_eq!(config.window_height, 800);
        assert_eq!(config.lmstudio_host, "localhost");
        assert_eq!(config.lmstudio_port, 1234);
        assert!(!config.lmstudio_disable_thinking);
        assert!(!config.ollama_disable_thinking);
        assert_eq!(config.omlx_host, "localhost");
        assert_eq!(config.omlx_port, 8000);
        assert!(!config.omlx_disable_thinking);
        assert!(config.vocabulary_enabled);
        assert!(!config.diarize, "diarize must default to off");
        assert!(
            config.diarization_streaming,
            "diarization_streaming must default to on"
        );
        assert!(
            !config.diarization_llm_refine,
            "diarization_llm_refine must default to off"
        );
        assert!(
            !config.diarization_role_labels,
            "diarization_role_labels must default to off"
        );
        assert_eq!(config.rsvp_wpm, 300);
        assert_eq!(config.rsvp_font_size, 48);
        assert_eq!(config.rsvp_chunk_size, 1);
        assert!(config.rsvp_dark_theme);
        assert!(!config.rsvp_show_context);
        assert!(!config.rsvp_audio_cue);
        assert!(config.rsvp_auto_start);
        assert!(!config.rsvp_remember_sections);
        assert!(config.rsvp_remembered_sections.is_empty());
        assert!(!config.onboarding_completed);
        assert!(config.tos_accepted_at.is_none());
        assert!(config.auto_update_check);
    }

    #[test]
    fn round_trip_json() {
        let config = AppConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.ai_provider, config.ai_provider);
        assert_eq!(back.theme, config.theme);
        assert_eq!(back.window_width, config.window_width);
        assert_eq!(back.diarization_streaming, config.diarization_streaming);
        assert_eq!(back.diarization_llm_refine, config.diarization_llm_refine);
        assert_eq!(back.diarization_role_labels, config.diarization_role_labels);
    }

    #[test]
    fn diarization_v2_flags_round_trip_and_default_from_legacy_json() {
        let legacy: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(legacy.diarization_streaming);
        assert!(!legacy.diarization_llm_refine);
        assert!(!legacy.diarization_role_labels);

        let custom: AppConfig = serde_json::from_str(
            r#"{"diarization_streaming": false, "diarization_llm_refine": true, "diarization_role_labels": true}"#,
        )
        .unwrap();
        assert!(!custom.diarization_streaming);
        assert!(custom.diarization_llm_refine);
        assert!(custom.diarization_role_labels);

        let encoded = serde_json::to_string(&custom).unwrap();
        let decoded: AppConfig = serde_json::from_str(&encoded).unwrap();
        assert!(!decoded.diarization_streaming);
        assert!(decoded.diarization_llm_refine);
        assert!(decoded.diarization_role_labels);
    }

    #[test]
    fn partial_json_deserialize() {
        // Only override a few fields; all others should use defaults.
        let json = r#"{"ai_provider": "anthropic", "window_width": 1920}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.ai_provider, "anthropic");
        assert_eq!(config.window_width, 1920);
        // Defaults still in place
        assert_eq!(config.language, "en-US");
        assert_eq!(config.sample_rate, 44100);
        assert_eq!(config.tts_provider, "local");
    }

    #[test]
    fn theme_serialization() {
        let system = Theme::System;
        assert_eq!(serde_json::to_value(system).unwrap(), "system");
        assert_eq!(
            serde_json::from_str::<Theme>("\"system\"").unwrap(),
            Theme::System
        );

        let dark = Theme::Dark;
        let json = serde_json::to_value(dark).unwrap();
        assert_eq!(json, "dark");
        assert_eq!(
            serde_json::from_str::<Theme>("\"dark\"").unwrap(),
            Theme::Dark
        );

        let light: Theme = serde_json::from_str("\"light\"").unwrap();
        assert_eq!(light, Theme::Light);
        assert_eq!(serde_json::to_value(light).unwrap(), "light");

        // Missing theme key in older/partial config defaults to Dark.
        let cfg: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.theme, Theme::Dark);
    }

    #[test]
    fn icd_version_serialization() {
        let icd10 = IcdVersion::Icd10;
        let json = serde_json::to_value(&icd10).unwrap();
        assert_eq!(json, "icd10");

        let both: IcdVersion = serde_json::from_str("\"both\"").unwrap();
        assert_eq!(both, IcdVersion::Both);

        let icd11 = IcdVersion::Icd11;
        let json11 = serde_json::to_value(&icd11).unwrap();
        assert_eq!(json11, "icd11");
        let parsed11: IcdVersion = serde_json::from_str("\"icd11\"").unwrap();
        assert_eq!(parsed11, IcdVersion::Icd11);
    }

    #[test]
    fn soap_template_serialization() {
        let template = SoapTemplate::NewPatient;
        let json = serde_json::to_value(&template).unwrap();
        assert_eq!(json, "new_patient");

        let telehealth: SoapTemplate = serde_json::from_str("\"telehealth\"").unwrap();
        assert_eq!(telehealth, SoapTemplate::Telehealth);
    }

    #[test]
    fn context_templates_default_empty() {
        let config = AppConfig::default();
        assert!(config.custom_context_templates.is_empty());
    }

    #[test]
    fn context_template_round_trip() {
        let mut config = AppConfig::default();
        config.custom_context_templates = vec![
            ContextTemplate {
                name: "Follow-up".into(),
                body: "Follow-up visit.".into(),
            },
            ContextTemplate {
                name: "Telehealth".into(),
                body: "Video consult.".into(),
            },
        ];
        let json = serde_json::to_string(&config).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.custom_context_templates.len(), 2);
        assert_eq!(back.custom_context_templates[0].name, "Follow-up");
        assert_eq!(back.custom_context_templates[1].body, "Video consult.");
    }

    #[test]
    fn context_templates_missing_from_json_defaults_empty() {
        let json = r#"{"ai_provider": "openai"}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert!(config.custom_context_templates.is_empty());
    }

    #[test]
    fn stale_ai_provider_migrates_to_lmstudio() {
        let json = r#"{"ai_provider": "anthropic"}"#;
        let mut config: AppConfig = serde_json::from_str(json).unwrap();
        config.migrate();
        assert_eq!(config.ai_provider, "lmstudio");
    }

    #[test]
    fn valid_ai_provider_not_changed_by_migrate() {
        let json = r#"{"ai_provider": "ollama"}"#;
        let mut config: AppConfig = serde_json::from_str(json).unwrap();
        config.migrate();
        assert_eq!(config.ai_provider, "ollama");

        let json = r#"{"ai_provider": "omlx"}"#;
        let mut config: AppConfig = serde_json::from_str(json).unwrap();
        config.migrate();
        assert_eq!(config.ai_provider, "omlx");
    }

    #[test]
    fn all_legacy_cloud_providers_migrate_to_lmstudio() {
        for legacy in ["openai", "anthropic", "gemini", "groq", "cerebras"] {
            let json = format!(r#"{{"ai_provider": "{legacy}"}}"#);
            let mut config: AppConfig = serde_json::from_str(&json).unwrap();
            config.migrate();
            assert_eq!(
                config.ai_provider, "lmstudio",
                "Expected '{legacy}' to migrate"
            );
        }
    }

    #[test]
    fn new_config_defaults_stt_mode_to_local() {
        let config: AppConfig = serde_json::from_str("{}").expect("parse empty");
        assert_eq!(config.stt_mode, SttMode::Local);
        assert_eq!(config.stt_remote_host, "");
        assert_eq!(config.stt_remote_port, 8080);
        assert_eq!(config.stt_remote_model, "whisper-1");
    }

    #[test]
    fn new_config_defaults_ollama_host_and_port() {
        let config: AppConfig = serde_json::from_str("{}").expect("parse empty");
        assert_eq!(config.ollama_host, "localhost");
        assert_eq!(config.ollama_port, 11434);
    }

    #[test]
    fn new_config_defaults_omlx_host_and_port() {
        let config: AppConfig = serde_json::from_str("{}").expect("parse empty");
        assert_eq!(config.omlx_host, "localhost");
        assert_eq!(config.omlx_port, 8000);
        assert!(!config.omlx_disable_thinking);
    }

    #[test]
    fn stt_mode_roundtrips_through_json() {
        let json = r#"{"stt_mode":"remote"}"#;
        let config: AppConfig = serde_json::from_str(json).expect("parse");
        assert_eq!(config.stt_mode, SttMode::Remote);

        let out = serde_json::to_string(&config).expect("serialize");
        assert!(
            out.contains(r#""stt_mode":"remote""#),
            "expected remote, got: {out}"
        );
    }

    #[test]
    fn capture_for_training_defaults_to_false_in_older_configs() {
        // Simulate an older config JSON missing the new field.
        let old_json = r#"{"ai_provider":"ollama","stt_mode":"local"}"#;
        let cfg: AppConfig =
            serde_json::from_str(old_json).expect("should parse with serde defaults");
        assert!(!cfg.capture_for_training, "default must be false");
    }

    #[test]
    fn sync_condition_chips_defaults_to_false_in_older_configs() {
        let old_json = r#"{"ai_provider":"ollama","stt_mode":"local"}"#;
        let cfg: AppConfig =
            serde_json::from_str(old_json).expect("should parse with serde defaults");
        assert!(!cfg.sync_condition_chips, "default must be false");
    }

    #[test]
    fn sync_user_dictionary_defaults_to_false_in_older_configs() {
        let old_json = r#"{"ai_provider":"ollama","stt_mode":"local"}"#;
        let cfg: AppConfig =
            serde_json::from_str(old_json).expect("should parse with serde defaults");
        assert!(!cfg.sync_user_dictionary, "default must be false");
    }

    #[test]
    fn sync_content_defaults_to_false_in_older_configs() {
        let old_json = r#"{"ai_provider":"ollama","stt_mode":"local"}"#;
        let cfg: AppConfig =
            serde_json::from_str(old_json).expect("should parse with serde defaults");
        assert!(!cfg.sync_content, "default must be false");
    }

    #[test]
    fn screenshot_ocr_hotkey_defaults_in_older_configs() {
        // Hotkey ON with the default binding — additive fields, older configs
        // parse with defaults.
        let old_json = r#"{"ai_provider":"ollama","stt_mode":"local"}"#;
        let cfg: AppConfig =
            serde_json::from_str(old_json).expect("should parse with serde defaults");
        assert!(cfg.screenshot_ocr_hotkey_enabled);
        assert_eq!(cfg.screenshot_ocr_hotkey, None);

        let json =
            r#"{"screenshot_ocr_hotkey_enabled":false,"screenshot_ocr_hotkey":"Ctrl+Shift+O"}"#;
        let cfg: AppConfig = serde_json::from_str(json).expect("should parse with overrides");
        assert!(!cfg.screenshot_ocr_hotkey_enabled);
        assert_eq!(cfg.screenshot_ocr_hotkey.as_deref(), Some("Ctrl+Shift+O"));
    }

    #[test]
    fn capture_for_training_round_trips() {
        let mut cfg = AppConfig::default();
        cfg.capture_for_training = true;
        let json = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&json).unwrap();
        assert!(back.capture_for_training);
    }

    #[test]
    fn allow_public_endpoint_defaults_to_false() {
        let cfg: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(!cfg.allow_public_endpoint);
    }

    #[test]
    fn ocr_model_defaults_to_none() {
        let json = r#"{"theme":"dark","language":"en"}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap_or_default();
        assert!(
            config.ocr_model.is_none(),
            "ocr_model should default to None"
        );
    }

    #[test]
    fn translation_model_defaults_to_none_in_older_configs() {
        let json = r#"{"theme":"dark","language":"en"}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap_or_default();
        assert!(
            config.translation_model.is_none(),
            "translation_model is additive — older configs must parse to None"
        );

        let config: AppConfig = AppConfig::default();
        assert!(config.translation_model.is_none());
    }

    #[test]
    fn retention_days_defaults_to_none_when_missing() {
        // Older config JSON without the field must keep-forever by default.
        let old_json = r#"{"ai_provider":"ollama","stt_mode":"local"}"#;
        let cfg: AppConfig = serde_json::from_str(old_json).expect("parse old config");
        assert_eq!(
            cfg.retention_days, None,
            "missing field must default to None"
        );
    }

    #[test]
    fn retention_days_round_trips() {
        let json = r#"{"retention_days": 42}"#;
        let cfg: AppConfig = serde_json::from_str(json).expect("parse");
        assert_eq!(cfg.retention_days, Some(42));

        let out = serde_json::to_string(&cfg).expect("serialize");
        assert!(
            out.contains(r#""retention_days":42"#),
            "expected retention_days in output, got: {out}"
        );
        let back: AppConfig = serde_json::from_str(&out).expect("re-parse");
        assert_eq!(back.retention_days, Some(42));
    }

    #[test]
    fn trash_retention_days_defaults_to_30_for_older_configs() {
        // The window was hardcoded to 30 before it became settable: an upgrading
        // config must keep exactly that behaviour, not gain a new policy.
        let old_json = r#"{"ai_provider":"ollama","stt_mode":"local"}"#;
        let cfg: AppConfig = serde_json::from_str(old_json).expect("parse old config");
        assert_eq!(cfg.trash_retention_days, 30);
        assert_eq!(AppConfig::default().trash_retention_days, 30);
    }

    #[test]
    fn trash_retention_days_accepts_only_offered_windows() {
        assert_eq!(TRASH_RETENTION_DAYS_CHOICES.as_slice(), &[2, 7, 14, 21, 30]);
        for days in TRASH_RETENTION_DAYS_CHOICES {
            assert_eq!(effective_trash_retention_days(days), days);
        }
        // Fail closed: anything else — including 0, a value from a future
        // build, or a hand-edited config — resolves to the 30-day default so a
        // corrupt setting can never shorten the undo window.
        for bad in [0u32, 1, 6, 8, 29, 31, 90, 365, u32::MAX] {
            assert_eq!(
                effective_trash_retention_days(bad),
                30,
                "unsupported window {bad} must resolve to the 30-day default"
            );
        }
    }

    #[test]
    fn two_day_trash_window_round_trips_and_is_effective() {
        let cfg: AppConfig = serde_json::from_str(r#"{"trash_retention_days":2}"#).unwrap();
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.trash_retention_days, 2);
        assert_eq!(effective_trash_retention_days(back.trash_retention_days), 2);
        assert_eq!(back.retention_days, AppConfig::default().retention_days);
    }

    #[test]
    fn trash_retention_days_round_trips() {
        let json = r#"{"trash_retention_days": 7}"#;
        let cfg: AppConfig = serde_json::from_str(json).expect("parse");
        assert_eq!(cfg.trash_retention_days, 7);

        let out = serde_json::to_string(&cfg).expect("serialize");
        assert!(
            out.contains(r#""trash_retention_days":7"#),
            "expected trash_retention_days in output, got: {out}"
        );
        let back: AppConfig = serde_json::from_str(&out).expect("re-parse");
        assert_eq!(back.trash_retention_days, 7);
    }

    #[test]
    fn trash_retention_days_null_deserializes_to_default() {
        // A JSON null (an older writer, or a hand-edited config) must not fail
        // the whole config parse — SettingsRepo treats any parse error as
        // "reset every setting to defaults".
        let json = r#"{"trash_retention_days": null, "theme":"dark"}"#;
        let cfg: AppConfig =
            serde_json::from_str(json).expect("a null window must not fail the whole parse");
        assert_eq!(cfg.trash_retention_days, 30);
        assert_eq!(cfg.theme, Theme::Dark, "unrelated settings must survive");
    }
}

#[cfg(test)]
mod cohere_config_tests {
    use super::*;

    #[test]
    fn legacy_configs_keep_whisper_and_cohere_selection_round_trips() {
        let legacy: AppConfig = serde_json::from_str(r#"{"stt_mode":"remote"}"#).unwrap();
        assert_eq!(legacy.stt_mode, SttMode::Remote);
        assert_eq!(legacy.local_stt_engine, LocalSttEngine::Whisper);
        assert_eq!(legacy.cohere_model, "cohere-transcribe-2.0");
        let config = AppConfig {
            local_stt_engine: LocalSttEngine::Cohere,
            cohere_model: "cohere-transcribe-2.0-nano".into(),
            ..AppConfig::default()
        };
        let saved: AppConfig =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(saved.local_stt_engine, LocalSttEngine::Cohere);
        assert_eq!(saved.cohere_model, "cohere-transcribe-2.0-nano");
        assert_eq!(saved.stt_mode, SttMode::Local);
    }
}

#[cfg(test)]
mod remote_stt_engine_tests {
    use super::*;

    #[test]
    fn legacy_configs_without_the_remote_engine_default_to_none() {
        let legacy: AppConfig = serde_json::from_str(r#"{"stt_mode":"remote"}"#).unwrap();
        assert_eq!(legacy.stt_remote_engine, None);
        let explicit_null: AppConfig =
            serde_json::from_str(r#"{"stt_remote_engine":null}"#).unwrap();
        assert_eq!(explicit_null.stt_remote_engine, None);
        assert_eq!(AppConfig::default().stt_remote_engine, None);
    }

    #[test]
    fn remote_engine_selection_round_trips_both_engines() {
        for (wire, engine) in [
            ("whisper", LocalSttEngine::Whisper),
            ("cohere", LocalSttEngine::Cohere),
        ] {
            let config: AppConfig =
                serde_json::from_str(&format!(r#"{{"stt_remote_engine":"{wire}"}}"#)).unwrap();
            assert_eq!(config.stt_remote_engine, Some(engine));
            let out = serde_json::to_string(&config).unwrap();
            assert!(
                out.contains(&format!(r#""stt_remote_engine":"{wire}""#)),
                "{out}"
            );
        }
    }

    #[test]
    fn remote_engine_local_setting_is_independent_of_the_host_engine() {
        let config: AppConfig =
            serde_json::from_str(r#"{"local_stt_engine":"cohere","stt_remote_engine":"whisper"}"#)
                .unwrap();
        assert_eq!(config.local_stt_engine, LocalSttEngine::Cohere);
        assert_eq!(config.stt_remote_engine, Some(LocalSttEngine::Whisper));
    }

    #[test]
    fn engine_wire_tokens_are_a_closed_enum() {
        assert_eq!(LocalSttEngine::Whisper.as_str(), "whisper");
        assert_eq!(LocalSttEngine::Cohere.as_str(), "cohere");
        assert_eq!(
            LocalSttEngine::from_wire("whisper"),
            Some(LocalSttEngine::Whisper)
        );
        assert_eq!(
            LocalSttEngine::from_wire("cohere"),
            Some(LocalSttEngine::Cohere)
        );
        for bad in [
            "",
            "WHISPER",
            " cohere",
            "cohere ",
            "tensorrt",
            "whisper.cpp",
        ] {
            assert_eq!(
                LocalSttEngine::from_wire(bad),
                None,
                "{bad:?} must not parse"
            );
        }
        assert_eq!(LocalSttEngine::Whisper.other(), LocalSttEngine::Cohere);
        assert_eq!(LocalSttEngine::Cohere.other(), LocalSttEngine::Whisper);
    }

    #[test]
    fn cohere_language_guard_matches_the_frontend_list() {
        for supported in COHERE_LANGUAGE_CODES {
            assert!(cohere_supports_language(supported), "{supported}");
            assert!(
                cohere_supports_language(&format!("{supported}-US")),
                "{supported}-US"
            );
            assert!(
                cohere_supports_language(&supported.to_uppercase()),
                "{supported}"
            );
        }
        for unsupported in ["", "hi", "hi-IN", "auto", "xx"] {
            assert!(!cohere_supports_language(unsupported), "{unsupported:?}");
        }
        assert_eq!(COHERE_LANGUAGE_CODES.len(), 14);
    }

    #[test]
    fn ai_provider_id_wire_and_metadata_are_closed_and_consistent() {
        assert_eq!(
            AiProviderId::ALL,
            [
                AiProviderId::Ollama,
                AiProviderId::LmStudio,
                AiProviderId::Omlx,
            ]
        );
        for (id, wire, display, port, slot) in [
            (
                AiProviderId::Ollama,
                "ollama",
                "Ollama",
                11434,
                "ollama_api_key",
            ),
            (
                AiProviderId::LmStudio,
                "lmstudio",
                "LM Studio",
                1234,
                "lmstudio_api_key",
            ),
            (AiProviderId::Omlx, "omlx", "oMLX", 8000, "omlx_api_key"),
        ] {
            assert_eq!(id.as_str(), wire);
            assert_eq!(id.to_string(), wire);
            assert_eq!(id.display_name(), display);
            assert_eq!(id.default_port(), port);
            assert_eq!(id.api_key_slot(), slot);
            assert_eq!(AiProviderId::from_wire(wire), Some(id));
            assert!(SUPPORTED_AI_PROVIDERS.contains(&wire));

            let json = serde_json::to_string(&id).expect("serialize");
            assert_eq!(json, format!("\"{wire}\""));
            let back: AiProviderId = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, id);
        }

        // Exact closed-enum discipline: no case-folding, trimming, or aliases.
        for bad in [
            "",
            "OLLAMA",
            "Ollama",
            "lm_studio",
            "lm-studio",
            "LMStudio",
            "oMLX",
            " ollama",
            "ollama ",
            "openai",
            "anthropic",
        ] {
            assert_eq!(
                AiProviderId::from_wire(bad),
                None,
                "{bad:?} must not parse as AiProviderId"
            );
            assert!(
                serde_json::from_str::<AiProviderId>(&format!("\"{bad}\"")).is_err(),
                "{bad:?} must fail serde deserialization"
            );
        }
    }
}

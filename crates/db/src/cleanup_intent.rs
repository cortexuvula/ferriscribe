//! Immutable cleanup intents (Stage10 C2 / DB-02).
//!
//! The durable cleanup queue stored under the `sync_state` key
//! `pending_file_removals` evolves from a plain JSON array of path strings
//! (Stage08 C1 and earlier) to a VERSIONED, TYPED queue of immutable
//! intents:
//!
//! ```json
//! {"version": 2, "intents": [
//!   {"intent_id": "intent:<uuid4>", "recording_id": "<uuid>|null",
//!    "path": "<exact binding string>", "generation": "<gen>|null",
//!    "target": {"kind": "unbound"}
//!              | {"kind": "missing", "canonical_parent": "...", "entry_name": "..."}
//!              | {"kind": "file", "canonical_parent": "...", "entry_name": "...",
//!                 "platform": "unix"|"windows", "volume_id": "...", "file_id": "...",
//!                 "content_sha256": "<64 lower hex>", "content_len": 0,
//!                 "crypto_kind": "finalizedAead"|"legacyPlaintext"}}
//! ]}
//! ```
//!
//! ## Contract (stage10-brief §2, selected and binding)
//!
//! - `intent_id` is the IMMUTABLE operation identity. New intents mint
//!   `intent:<uuid v4>`. A legacy path-only queue entry decodes STRICTLY to
//!   a stable `legacy-sha256:<sha256 of the exact UTF-8 path>` id with an
//!   `unbound` target — dedup only for equivalent legacy obligations.
//! - `unbound` carries NO destructive authority: it stays durable and
//!   visible, settles only when the target is demonstrably absent under
//!   guarded checks, and is never "blessed" with today's file identity.
//! - `file` targets carry a platform-qualified file-object identity
//!   (volume/file ids are honest OS metadata, never faked across
//!   platforms), the content hash of the exact bytes authorized for
//!   destruction, and how those bytes were classified (`finalizedAead`
//!   only after full AEAD authentication at capture time;
//!   `legacyPlaintext` for authorized legacy plaintext handling).
//! - Decoding is STRICT: a missing key / SQL NULL means an empty queue;
//!   a valid legacy string array decodes as unbound intents with the
//!   ORIGINAL BYTES untouched (readers never write and never mint fresh
//!   ids); anything else — malformed JSON, wrong root, non-string legacy
//!   elements, unsupported version, wrong intent fields, invalid proof
//!   shape, duplicate CONFLICTING intent ids — is a bounded, PHI-safe
//!   error. The stored value is preserved; there is no permissive
//!   fallback and no reset.
//! - Filename, mtime or an FE1 magic prefix are never treated as
//!   generation or full authority.

use uuid::Uuid;

use crate::{DbError, DbResult};

/// Prefix for intents minted by this implementation.
pub const INTENT_ID_PREFIX: &str = "intent:";
/// Prefix for strictly-decoded legacy path-only obligations.
pub const LEGACY_ID_PREFIX: &str = "legacy-sha256:";

/// Platform qualifier for a file-object identity. Honest: a Unix
/// `st_dev`/`st_ino` pair is never invented on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePlatform {
    Unix,
    Windows,
}

impl FilePlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            FilePlatform::Unix => "unix",
            FilePlatform::Windows => "windows",
        }
    }
    fn from_wire(s: &str) -> Option<Self> {
        match s {
            "unix" => Some(FilePlatform::Unix),
            "windows" => Some(FilePlatform::Windows),
            _ => None,
        }
    }
    /// The platform this build can actually verify file-object identity
    /// on. Other platforms fail closed at drain time (the intent stays
    /// durable and pending — never destructively guessed).
    pub fn current() -> Self {
        #[cfg(unix)]
        {
            FilePlatform::Unix
        }
        #[cfg(not(unix))]
        {
            FilePlatform::Windows
        }
    }
}

/// How the bytes bound by a `file` target were classified at capture
/// time. `FinalizedAead` is only ever produced after the FULL AES-GCM
/// authentication of the exact bytes (`medical_security::file_crypto`);
/// an FE1 magic prefix alone cannot produce it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoKind {
    FinalizedAead,
    LegacyPlaintext,
}

impl CryptoKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CryptoKind::FinalizedAead => "finalizedAead",
            CryptoKind::LegacyPlaintext => "legacyPlaintext",
        }
    }
    fn from_wire(s: &str) -> Option<Self> {
        match s {
            "finalizedAead" => Some(CryptoKind::FinalizedAead),
            "legacyPlaintext" => Some(CryptoKind::LegacyPlaintext),
            _ => None,
        }
    }
}

/// Tagged, structured proof of WHAT an intent is authorized to destroy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupTarget {
    /// Legacy / unqualifiable obligation: NO destructive authority. Stays
    /// durable and visible; settles only on guarded demonstrable absence.
    Unbound,
    /// The bound file was already absent at qualification time. Settles
    /// only while that exact locator stays absent — a later entry at the
    /// same name is a replacement and is NEVER adopted.
    Missing {
        canonical_parent: String,
        entry_name: String,
    },
    /// A fully qualified file-object identity for the authorized bytes.
    File(FileTarget),
}

/// The `file` target proof (see the module docs for the exact wire shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTarget {
    pub canonical_parent: String,
    pub entry_name: String,
    pub platform: FilePlatform,
    /// Non-lossy string of the Unix `st_dev` (volume) identity.
    pub volume_id: String,
    /// Non-lossy string of the Unix `st_ino` (file-object) identity.
    pub file_id: String,
    /// SHA-256 of the exact authorized bytes, 64 lowercase hex.
    pub content_sha256: String,
    pub content_len: u64,
    pub crypto_kind: CryptoKind,
}

/// Durable AUTHORIZED publication evidence captured by the purge
/// transaction BEFORE the destructive cascade deleted the B row
/// (`audio_artifact_state`, `lifecycle = FINALIZED` only): the exact
/// ciphertext bytes the publication verified at finalize time.
///
/// Carried only on `unbound` intents whose pre-deletion preflight could
/// not produce a full file proof (e.g. the artifact guard was busy on a
/// real capture). The retry drain may then qualify the obligation UNDER
/// the guard by matching TODAY's file bytes against these AUTHORIZED
/// bytes — this is NOT a legacy today's-object blessing: the authority
/// is the pre-cascade finalized evidence, and any different bytes,
/// length, or classification are refused before destructive IO. Legacy
/// `legacy-sha256:` entries never carry this evidence and can never be
/// blessed by it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedEvidence {
    /// SHA-256 of the authorized ciphertext bytes, 64 lowercase hex.
    pub content_sha256: String,
    pub content_len: u64,
    pub crypto_kind: CryptoKind,
}

/// One immutable durable cleanup intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupIntent {
    /// `intent:<uuid>` (minted) or `legacy-sha256:<64 hex>` (strict legacy
    /// decode). Immutable — acknowledgments match THIS id exactly.
    pub intent_id: String,
    /// The purged recording, when known. `None` for legacy entries.
    /// Linkage survives the row's FK cascade by living in the queue.
    pub recording_id: Option<Uuid>,
    /// The ORIGINAL exact binding string from the purge transaction.
    pub path: String,
    /// The B publication generation captured BEFORE the destructive
    /// cascade deleted `audio_artifact_state` (null for legacy rows with
    /// no evidence row).
    pub generation: Option<String>,
    pub target: CleanupTarget,
    /// Optional authorized publication evidence (unbound targets only;
    /// see [`AuthorizedEvidence`]). `None` for every legacy entry.
    pub authorized_evidence: Option<AuthorizedEvidence>,
}

impl CleanupIntent {
    /// Mint a fresh intent identity for a new obligation.
    pub fn mint_intent_id() -> String {
        format!("{INTENT_ID_PREFIX}{}", Uuid::new_v4())
    }

    /// Stable identity for a strictly-decoded legacy path obligation.
    /// Dedups only equivalent legacy obligations (same exact path).
    pub fn legacy_intent_id(path: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(path.as_bytes());
        let d = h.finalize();
        format!("{LEGACY_ID_PREFIX}{d:x}")
    }

    /// Whether this intent is an equivalent obligation to `other`:
    /// same path AND same generation AND same target proof. Used for
    /// dedup at enqueue — a path reused for different bytes/generation is
    /// a DIFFERENT obligation and both stay.
    pub fn equivalent_to(&self, other: &CleanupIntent) -> bool {
        self.path == other.path
            && self.generation == other.generation
            && self.target == other.target
    }
}

/// A deletion-identity proof prepared by the production orchestration
/// WHILE HOLDING the artifact mutation guard, OUTSIDE any DB write
/// transaction. The purge transaction REVALIDATES the current row's
/// binding (path + generation) before binding this proof to the
/// immutable intent — a proof for a superseded binding is refused, never
/// granted stale authority.
#[derive(Debug, Clone)]
pub struct PreparedCleanupProof {
    pub recording_id: Uuid,
    /// The binding string observed at preflight time.
    pub path: String,
    /// The audio-artifact generation observed at preflight time (None for
    /// legacy rows with no evidence row).
    pub generation: Option<String>,
    pub target: CleanupTarget,
}

// ─── Wire codec (strict) ─────────────────────────────────────────────

#[derive(serde::Serialize, serde::Deserialize)]
struct TargetWire {
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    canonical_parent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    entry_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    volume_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_len: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    crypto_kind: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EvidenceWire {
    content_sha256: String,
    content_len: u64,
    crypto_kind: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct IntentWire {
    intent_id: String,
    recording_id: Option<Uuid>,
    path: String,
    generation: Option<String>,
    target: TargetWire,
    /// Optional authorized publication evidence (unbound targets only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authorized_evidence: Option<EvidenceWire>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct QueueWire {
    version: u32,
    intents: Vec<IntentWire>,
}

/// Bounded, PHI-safe decode/validation failure. Carries a static category
/// and position only — never the stored value, a path, or serde's Display
/// (which would echo payload bytes).
#[derive(Debug, thiserror::Error)]
#[error("cleanup queue rejected: {0}")]
pub struct IntentDecodeError(&'static str);

fn err(category: &'static str) -> IntentDecodeError {
    IntentDecodeError(category)
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_intent_id(id: &str) -> Result<(), IntentDecodeError> {
    if let Some(rest) = id.strip_prefix(INTENT_ID_PREFIX) {
        if Uuid::parse_str(rest).is_err() {
            return Err(err("intent id after `intent:` is not a uuid"));
        }
        return Ok(());
    }
    if let Some(rest) = id.strip_prefix(LEGACY_ID_PREFIX) {
        if !is_lower_hex_64(rest) {
            return Err(err("legacy intent id digest is not 64 lower hex"));
        }
        return Ok(());
    }
    Err(err("intent id has an unknown form"))
}

fn decode_target(w: TargetWire) -> Result<CleanupTarget, IntentDecodeError> {
    match w.kind.as_str() {
        "unbound" => {
            if w.canonical_parent.is_some()
                || w.entry_name.is_some()
                || w.platform.is_some()
                || w.volume_id.is_some()
                || w.file_id.is_some()
                || w.content_sha256.is_some()
                || w.content_len.is_some()
                || w.crypto_kind.is_some()
            {
                return Err(err("unbound target carries proof fields"));
            }
            Ok(CleanupTarget::Unbound)
        }
        "missing" => {
            let canonical_parent = w
                .canonical_parent
                .filter(|s| !s.is_empty())
                .ok_or(err("missing target without canonical_parent"))?;
            let entry_name = w
                .entry_name
                .filter(|s| !s.is_empty())
                .ok_or(err("missing target without entry_name"))?;
            if w.platform.is_some()
                || w.volume_id.is_some()
                || w.file_id.is_some()
                || w.content_sha256.is_some()
                || w.content_len.is_some()
                || w.crypto_kind.is_some()
            {
                return Err(err("missing target carries file-proof fields"));
            }
            Ok(CleanupTarget::Missing {
                canonical_parent,
                entry_name,
            })
        }
        "file" => {
            let need =
                |s: Option<String>, category: &'static str| -> Result<String, IntentDecodeError> {
                    s.filter(|v| !v.is_empty()).ok_or(err(category))
                };
            let canonical_parent =
                need(w.canonical_parent, "file target without canonical_parent")?;
            let entry_name = need(w.entry_name, "file target without entry_name")?;
            let platform_str = need(w.platform, "file target without platform")?;
            let platform = FilePlatform::from_wire(&platform_str)
                .ok_or_else(|| err("file target platform not unix/windows"))?;
            let volume_id = need(w.volume_id, "file target without volume_id")?;
            let file_id = need(w.file_id, "file target without file_id")?;
            let content_sha256 = need(w.content_sha256, "file target without content_sha256")?;
            if !is_lower_hex_64(&content_sha256) {
                return Err(err("file target content_sha256 not 64 lower hex"));
            }
            let crypto_kind_str = need(w.crypto_kind, "file target without crypto_kind")?;
            let crypto_kind = CryptoKind::from_wire(&crypto_kind_str)
                .ok_or_else(|| err("file target crypto_kind unknown"))?;
            let content_len = w
                .content_len
                .ok_or(err("file target without content_len"))?;
            Ok(CleanupTarget::File(FileTarget {
                canonical_parent,
                entry_name,
                platform,
                volume_id,
                file_id,
                content_sha256,
                content_len,
                crypto_kind,
            }))
        }
        _ => Err(err("target kind not unbound/missing/file")),
    }
}

fn encode_target(t: &CleanupTarget) -> TargetWire {
    let mut w = TargetWire {
        kind: match t {
            CleanupTarget::Unbound => "unbound",
            CleanupTarget::Missing { .. } => "missing",
            CleanupTarget::File(_) => "file",
        }
        .to_string(),
        canonical_parent: None,
        entry_name: None,
        platform: None,
        volume_id: None,
        file_id: None,
        content_sha256: None,
        content_len: None,
        crypto_kind: None,
    };
    match t {
        CleanupTarget::Unbound => {}
        CleanupTarget::Missing {
            canonical_parent,
            entry_name,
        } => {
            w.canonical_parent = Some(canonical_parent.clone());
            w.entry_name = Some(entry_name.clone());
        }
        CleanupTarget::File(f) => {
            w.canonical_parent = Some(f.canonical_parent.clone());
            w.entry_name = Some(f.entry_name.clone());
            w.platform = Some(f.platform.as_str().to_string());
            w.volume_id = Some(f.volume_id.clone());
            w.file_id = Some(f.file_id.clone());
            w.content_sha256 = Some(f.content_sha256.clone());
            w.content_len = Some(f.content_len);
            w.crypto_kind = Some(f.crypto_kind.as_str().to_string());
        }
    }
    w
}

fn decode_evidence(w: EvidenceWire) -> Result<AuthorizedEvidence, IntentDecodeError> {
    if !is_lower_hex_64(&w.content_sha256) {
        return Err(err("authorized evidence content_sha256 not 64 lower hex"));
    }
    if w.content_len == 0 {
        return Err(err("authorized evidence content_len must be positive"));
    }
    let crypto_kind = CryptoKind::from_wire(&w.crypto_kind)
        .ok_or_else(|| err("authorized evidence crypto_kind unknown"))?;
    Ok(AuthorizedEvidence {
        content_sha256: w.content_sha256,
        content_len: w.content_len,
        crypto_kind,
    })
}

impl serde::Serialize for CleanupIntent {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        IntentWire {
            intent_id: self.intent_id.clone(),
            recording_id: self.recording_id,
            path: self.path.clone(),
            generation: self.generation.clone(),
            target: encode_target(&self.target),
            authorized_evidence: self.authorized_evidence.as_ref().map(|e| EvidenceWire {
                content_sha256: e.content_sha256.clone(),
                content_len: e.content_len,
                crypto_kind: e.crypto_kind.as_str().to_string(),
            }),
        }
        .serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for CleanupIntent {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let w = IntentWire::deserialize(d)?;
        (|| {
            validate_intent_id(&w.intent_id).map_err(|e| e.to_string())?;
            if w.path.is_empty() {
                return Err("intent path is empty".to_string());
            }
            if w.generation.as_ref().is_some_and(|g| g.is_empty()) {
                return Err("intent generation is empty".to_string());
            }
            let target = decode_target(w.target).map_err(|e| e.to_string())?;
            // Authorized evidence is an UNBOUND-only extension: a file
            // target already carries the superior full proof, and a
            // missing target has no bytes to authorize.
            let authorized_evidence = match w.authorized_evidence {
                Some(ev) => {
                    if target != CleanupTarget::Unbound {
                        return Err("authorized evidence only valid on unbound targets".to_string());
                    }
                    Some(decode_evidence(ev).map_err(|e| e.to_string())?)
                }
                None => None,
            };
            Ok(CleanupIntent {
                intent_id: w.intent_id,
                recording_id: w.recording_id,
                path: w.path,
                generation: w.generation,
                target,
                authorized_evidence,
            })
        })()
        .map_err(serde::de::Error::custom)
    }
}

/// Decode the stored `sync_state.pending_file_removals` value STRICTLY.
///
/// - `None` (missing key or SQL NULL) → empty queue.
/// - A JSON array whose EVERY element is a string → the LEGACY queue:
///   each path decodes to an unbound intent with the stable
///   `legacy-sha256:` id. The caller never rewrites these bytes on read;
///   they upgrade to the v2 form only inside a real queue mutation.
/// - `{"version":2,"intents":[…]}` → typed intents, strictly validated
///   (fields, proof shape, intent-id forms, duplicate CONFLICTING ids —
///   byte-identical duplicates are tolerated as a concurrent-writer
///   artifact and collapsed).
/// - Anything else (invalid JSON, wrong root, non-string legacy element,
///   unsupported version, invalid intent/proof) → a bounded, PHI-safe
///   error carrying a static category + line/column only.
pub fn decode_queue(raw: Option<&str>) -> DbResult<Vec<CleanupIntent>> {
    let Some(json) = raw else {
        return Ok(Vec::new());
    };
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return Err(DbError::Migration(
            IntentDecodeError("empty stored value").to_string(),
        ));
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| {
        // Position only — never serde's Display (payload echo).
        DbError::Migration(format!(
            "cleanup queue unreadable at line {} column {}",
            e.line(),
            e.column()
        ))
    })?;
    match value {
        serde_json::Value::Array(items) => {
            // Legacy queue: strict — every element must be a string.
            let mut out = Vec::with_capacity(items.len());
            for item in &items {
                let Some(path) = item.as_str() else {
                    return Err(DbError::Migration(
                        IntentDecodeError("legacy queue element is not a string").to_string(),
                    ));
                };
                if path.is_empty() {
                    return Err(DbError::Migration(
                        IntentDecodeError("legacy queue element is an empty path").to_string(),
                    ));
                }
                out.push(CleanupIntent {
                    intent_id: CleanupIntent::legacy_intent_id(path),
                    recording_id: None,
                    path: path.to_string(),
                    generation: None,
                    target: CleanupTarget::Unbound,
                    authorized_evidence: None,
                });
            }
            Ok(out)
        }
        serde_json::Value::Object(map) => {
            let version = map
                .get("version")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| {
                    DbError::Migration(
                        IntentDecodeError("queue root missing integer version").to_string(),
                    )
                })?;
            if version != 2 {
                return Err(DbError::Migration(
                    IntentDecodeError("unsupported queue version").to_string(),
                ));
            }
            let intents_json = map.get("intents").ok_or_else(|| {
                DbError::Migration(IntentDecodeError("queue root missing intents").to_string())
            })?;
            let Some(intents_json) = intents_json.as_array() else {
                return Err(DbError::Migration(
                    IntentDecodeError("queue intents is not an array").to_string(),
                ));
            };
            let mut intents: Vec<CleanupIntent> = Vec::with_capacity(intents_json.len());
            for (idx, item) in intents_json.iter().enumerate() {
                let intent: CleanupIntent = serde_json::from_value(item.clone()).map_err(|e| {
                    // Never embed serde's Display text (which echoes string payloads).
                    // Report only a fixed structural category and item index.
                    DbError::Migration(format!(
                        "cleanup queue intent[{idx}] rejected ({:?})",
                        e.classify()
                    ))
                })?;
                intents.push(intent);
            }
            // Duplicate ids: byte-identical duplicates collapse (a
            // concurrent-writer artifact); CONFLICTING duplicates are a
            // bounded error — the stored bytes are preserved upstream.
            let mut out: Vec<CleanupIntent> = Vec::with_capacity(intents.len());
            for intent in intents {
                if let Some(prior) = out.iter().find(|i| i.intent_id == intent.intent_id) {
                    if prior != &intent {
                        return Err(DbError::Migration(
                            IntentDecodeError("duplicate conflicting intent ids").to_string(),
                        ));
                    }
                    continue; // identical duplicate collapses
                }
                out.push(intent);
            }
            Ok(out)
        }
        _ => Err(DbError::Migration(
            IntentDecodeError("queue root is neither array nor object").to_string(),
        )),
    }
}

/// Encode the queue in the canonical v2 form. Writers serialize the full
/// queue inside the mutation that owns it (purge transaction or the
/// serialized RMW) — there is no id-minting on read.
pub fn encode_queue(intents: &[CleanupIntent]) -> DbResult<String> {
    let wire = QueueWire {
        version: 2,
        intents: intents
            .iter()
            .map(|i| IntentWire {
                intent_id: i.intent_id.clone(),
                recording_id: i.recording_id,
                path: i.path.clone(),
                generation: i.generation.clone(),
                target: encode_target(&i.target),
                authorized_evidence: i.authorized_evidence.as_ref().map(|e| EvidenceWire {
                    content_sha256: e.content_sha256.clone(),
                    content_len: e.content_len,
                    crypto_kind: e.crypto_kind.as_str().to_string(),
                }),
            })
            .collect(),
    };
    serde_json::to_string(&wire)
        .map_err(|e| DbError::Migration(format!("serialize cleanup queue: {e}")))
}

/// Merge new intents into an existing queue, deduplicating only
/// EQUIVALENT obligations (same path + generation + target). A path
/// reused for different bytes/generation keeps BOTH intents — they are
/// different obligations. Returns the merged queue.
pub fn merge_intents(queue: &mut Vec<CleanupIntent>, additions: Vec<CleanupIntent>) {
    for add in additions {
        if let Some(existing) = queue.iter_mut().find(|e| e.equivalent_to(&add)) {
            // Equivalent obligation: keep ONE entry, but never DOWNGRADE
            // authorized evidence — an evidence-carrying merge upgrades an
            // equivalent plain-unbound survivor in place (same immutable
            // identity; evidence adds qualification authority, never a
            // different obligation).
            if existing.authorized_evidence.is_none() && add.authorized_evidence.is_some() {
                existing.authorized_evidence = add.authorized_evidence.clone();
            }
            continue;
        }
        queue.push(add);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unbound(path: &str) -> CleanupIntent {
        CleanupIntent {
            intent_id: CleanupIntent::mint_intent_id(),
            recording_id: Some(Uuid::new_v4()),
            path: path.to_string(),
            generation: None,
            target: CleanupTarget::Unbound,
            authorized_evidence: None,
        }
    }

    #[test]
    fn missing_and_null_decode_empty() {
        assert!(decode_queue(None).unwrap().is_empty());
    }

    #[test]
    fn legacy_array_decodes_strict_unbound_with_stable_ids() {
        let intents = decode_queue(Some(r#"["/a/b.enc","/a/c.wav"]"#)).unwrap();
        assert_eq!(intents.len(), 2);
        assert_eq!(intents[0].target, CleanupTarget::Unbound);
        assert_eq!(intents[0].path, "/a/b.enc");
        assert_eq!(
            intents[0].intent_id,
            CleanupIntent::legacy_intent_id("/a/b.enc")
        );
        // Stable: same path → same id (dedup of equivalent legacy work).
        assert_eq!(
            intents[0].intent_id,
            decode_queue(Some(r#"["/a/b.enc","/other"]"#)).unwrap()[0].intent_id
        );
    }

    #[test]
    fn malformed_legacy_elements_rejected_with_bytes_preserved_category() {
        let e = decode_queue(Some(r#"["/a/b.enc",42]"#)).unwrap_err();
        assert!(e.to_string().contains("not a string"));
        assert!(decode_queue(Some(r#"{}"#)).is_err(), "wrong root");
        assert!(
            decode_queue(Some("null")).is_err(),
            "JSON null is not empty"
        );
        assert!(decode_queue(Some("not json")).is_err());
    }

    #[test]
    fn v2_round_trip_and_strictness() {
        let mut intents = vec![unbound("/x/y.enc")];
        merge_intents(&mut intents, vec![unbound("/x/z.enc")]);
        let json = encode_queue(&intents).unwrap();
        let back = decode_queue(Some(&json)).unwrap();
        assert_eq!(back, intents);

        // Unsupported version refuses.
        let bad = json.replace("\"version\":2", "\"version\":3");
        let e = decode_queue(Some(&bad)).unwrap_err();
        assert!(e.to_string().contains("unsupported queue version"));

        // Missing intents field refuses.
        let no_intents = r#"{"version":2}"#;
        assert!(decode_queue(Some(no_intents)).is_err());
    }

    #[test]
    fn file_target_proof_validation() {
        let good = CleanupIntent {
            intent_id: CleanupIntent::mint_intent_id(),
            recording_id: None,
            path: "/p/q.enc".into(),
            generation: Some("gen-1".into()),
            target: CleanupTarget::File(FileTarget {
                canonical_parent: "/p".into(),
                entry_name: "q.enc".into(),
                platform: FilePlatform::Unix,
                volume_id: "12345".into(),
                file_id: "67890".into(),
                content_sha256: "a".repeat(64),
                content_len: 10,
                crypto_kind: CryptoKind::FinalizedAead,
            }),
            authorized_evidence: None,
        };
        let json = encode_queue(&[good]).unwrap();
        assert_eq!(decode_queue(Some(&json)).unwrap().len(), 1);

        // Uppercase/malformed digest refuses.
        let bad = json.replace(&"a".repeat(64), &"A".repeat(64));
        assert!(
            decode_queue(Some(&bad)).is_err(),
            "non-lower-hex digest must refuse"
        );

        // Unknown platform refuses.
        let bad_platform = json.replace("\"unix\"", "\"plan9\"");
        assert!(decode_queue(Some(&bad_platform)).is_err());

        // Unknown crypto kind refuses.
        let bad_kind = json.replace("finalizedAead", "magicOnly");
        assert!(decode_queue(Some(&bad_kind)).is_err());

        // Unbound with stray proof fields refuses.
        let stray = r#"{"version":2,"intents":[{"intent_id":"legacy-sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","path":"/p","target":{"kind":"unbound","file_id":"1"}}]}"#;
        assert!(decode_queue(Some(stray)).is_err());
    }

    #[test]
    fn duplicate_conflicting_ids_reject_identical_collapse() {
        let id = CleanupIntent::mint_intent_id();
        let a = CleanupIntent {
            intent_id: id.clone(),
            recording_id: None,
            path: "/p".into(),
            generation: None,
            target: CleanupTarget::Unbound,
            authorized_evidence: None,
        };
        let json = encode_queue(&[a.clone(), a.clone()]).unwrap();
        assert_eq!(decode_queue(Some(&json)).unwrap().len(), 1);

        let mut b = a.clone();
        b.path = "/OTHER".into();
        let conflict = encode_queue(&[a, b]).unwrap();
        let e = decode_queue(Some(&conflict)).unwrap_err();
        assert!(e.to_string().contains("duplicate conflicting"));
    }

    #[test]
    fn merge_dedups_equivalent_only() {
        let mut queue = vec![unbound("/p")];
        let n = queue.len();
        merge_intents(&mut queue, vec![unbound("/p")]);
        assert_eq!(queue.len(), n, "equivalent obligation dedups");

        let mut different_gen = unbound("/p");
        different_gen.generation = Some("g2".into());
        merge_intents(&mut queue, vec![different_gen]);
        assert_eq!(
            queue.len(),
            n + 1,
            "same path new generation is a NEW obligation"
        );
    }

    #[test]
    fn authorized_evidence_codec_strict() {
        // Valid evidence on an unbound intent round-trips.
        let mut with_ev = unbound("/v/w.enc");
        with_ev.authorized_evidence = Some(AuthorizedEvidence {
            content_sha256: "b".repeat(64),
            content_len: 42,
            crypto_kind: CryptoKind::FinalizedAead,
        });
        let json = encode_queue(&[with_ev.clone()]).unwrap();
        assert_eq!(decode_queue(Some(&json)).unwrap()[0], with_ev);

        // Malformed digest refuses.
        let bad = json.replace(&"b".repeat(64), &"B".repeat(64));
        assert!(
            decode_queue(Some(&bad)).is_err(),
            "uppercase digest refuses"
        );

        // Zero length refuses.
        let zero = json.replace("\"content_len\":42", "\"content_len\":0");
        assert!(
            decode_queue(Some(&zero)).is_err(),
            "zero-length evidence refuses"
        );

        // Evidence on a FILE target refuses (the file proof governs).
        let file_intent = CleanupIntent {
            intent_id: CleanupIntent::mint_intent_id(),
            recording_id: None,
            path: "/p/q.enc".into(),
            generation: None,
            target: CleanupTarget::File(FileTarget {
                canonical_parent: "/p".into(),
                entry_name: "q.enc".into(),
                platform: FilePlatform::Unix,
                volume_id: "1".into(),
                file_id: "2".into(),
                content_sha256: "a".repeat(64),
                content_len: 10,
                crypto_kind: CryptoKind::FinalizedAead,
            }),
            authorized_evidence: with_ev.authorized_evidence.clone(),
        };
        let mixed = encode_queue(&[file_intent]).unwrap();
        assert!(
            decode_queue(Some(&mixed)).is_err(),
            "evidence on a file target refuses"
        );
    }

    #[test]
    fn merge_upgrades_equivalent_survivor_with_evidence() {
        let mut queue = vec![unbound("/p")];
        let survivor_id = queue[0].intent_id.clone();
        let mut ev = unbound("/p");
        ev.authorized_evidence = Some(AuthorizedEvidence {
            content_sha256: "c".repeat(64),
            content_len: 7,
            crypto_kind: CryptoKind::FinalizedAead,
        });
        merge_intents(&mut queue, vec![ev]);
        assert_eq!(queue.len(), 1, "still one obligation");
        assert_eq!(queue[0].intent_id, survivor_id, "immutable identity kept");
        assert!(queue[0].authorized_evidence.is_some(), "survivor upgraded");
    }
}

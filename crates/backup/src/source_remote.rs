//! Stage07 B2b2: shared SOURCE-side remote qualification helpers — one
//! implementation of expectation parsing, checked-transport construction,
//! pre-push capability preflight and the bounded CURRENT-anchor readback,
//! consumed by `job.rs`, the CLI (`main.rs`) and the app commands
//! (`src-tauri/src/commands/backup.rs`).
//!
//! Trust model (fixed by the stage07 brief, superseding the B2b1 handoff
//! §4 suggestion): the SOURCE never receives the verifier/admin/target
//! state secret, never accesses verifier state and never launches,
//! schedules or invokes the independent verifier or any privileged
//! worker. It holds ONLY its existing append credential and its own
//! clinical/wrapping keys. Qualification is performed by the separately
//! provisioned verifier on its OWN invocation; the source merely:
//!
//! 1. refuses to upload until the imported NONSECRET expectations match
//!    the live target's authenticated capabilities (no trust-on-first-use),
//! 2. performs a real source drill and a qualified upload, durably
//!    retaining PENDING candidate facts plus a local recoverable copy,
//! 3. performs a BOUNDED append-role read of the CURRENT anchor — an
//!    upload ACK (`TRANSPORT_COMMITTED_UNQUALIFIED`) is never treated as
//!    verification, and a readback that matches the pending candidate
//!    merely OBSERVES the independent verifier's promotion.
//!
//! Everything here is append-role and read-only aside from the explicit
//! qualified push performed by `BackupClient::push_snapshot_qualified`.

use std::path::{Path, PathBuf};

use medical_core::types::settings::BackupSourceQualification;

use crate::BackupResult;
use crate::client::{BackupClient, ClientRole, RemoteRetentionClient};
use crate::remote_retention::{
    self, AnchorsResponse, CapabilitiesResponse, PROTOCOL_VERSION, QualificationContext,
};

/// Re-exported for callers validating raw import text.
pub use medical_core::types::settings::{
    BACKUP_QUALIFICATION_JSON_MAX as QUALIFICATION_JSON_MAX,
    BACKUP_TRUST_ROOT_PEM_MAX as TRUST_ROOT_PEM_MAX,
};

/// Strictly parse + validate an admin trust-export document. Duplicate
/// keys at ANY object depth are refused by the existing raw-text scanner
/// (serde collapses repeats); unknown fields are refused by
/// `deny_unknown_fields`; the whole document is bounded to
/// [`QUALIFICATION_JSON_MAX`] bytes so an oversized paste can never be
/// buffered whole.
pub fn parse_qualification_json(raw: &str) -> BackupResult<BackupSourceQualification> {
    if raw.len() > QUALIFICATION_JSON_MAX {
        return Err(crate::BackupError::Setup(format!(
            "qualification export is {} bytes — over the {} byte cap",
            raw.len(),
            QUALIFICATION_JSON_MAX
        )));
    }
    remote_retention::reject_duplicate_keys(raw)
        .map_err(|e| crate::BackupError::Setup(format!("qualification export: {e}")))?;
    let parsed: BackupSourceQualification = serde_json::from_str(raw).map_err(|e| {
        // serde errors name the offending field but never echo a value.
        crate::BackupError::Setup(format!("qualification export rejected: {e}"))
    })?;
    parsed
        .validate()
        .map_err(|e| crate::BackupError::Setup(format!("qualification export rejected: {e}")))?;
    Ok(parsed)
}

/// Validate the imported expectations against the LOCAL facts that must
/// hold before ANY network traffic or build: the expectations must name
/// the actively configured target URL, and the recovery domain must
/// equal the domain of the wrapping key actually in hand. A wrong
/// domain/upload would otherwise push an unrecoverable point.
pub fn validate_against_local(
    expect: &BackupSourceQualification,
    configured_target_url: &str,
    wrapping_key: &[u8; 32],
) -> BackupResult<()> {
    if !expect.matches_target_url(configured_target_url) {
        return Err(crate::BackupError::Setup(format!(
            "the imported qualification is for target {} but the configured target is {} — \
             refusing to upload under mismatched expectations",
            expect.target_url, configured_target_url
        )));
    }
    let domain = crate::retention::recovery_domain(wrapping_key);
    if domain != expect.recovery_domain {
        return Err(crate::BackupError::Setup(
            "the imported qualification's recovery domain does not match this machine's \
             wrapping key — the target could never verify this source's snapshots; \
             refusing before upload"
                .into(),
        ));
    }
    Ok(())
}

/// Pre-push capability preflight against the LIVE target (brief §1):
/// capabilities are read with the append credential and compared to the
/// IMPORTED expectations — never manufactured from the current target
/// and compared to themselves. Checks: protocol v1, mode QUALIFIED_V1,
/// exact target/domain/key-epoch identity, the EXPECTED verifier epoch
/// (adopting whatever the target reports would be trust-on-first-use),
/// and the expectation's scope among the allowed scopes. A legacy
/// (404/protocol-0), future, CONSERVATIVE_NO_PRUNE or mismatched target
/// refuses BEFORE any new remote blob/commit or prune.
pub fn preflight_capabilities(
    caps: &CapabilitiesResponse,
    expect: &BackupSourceQualification,
) -> BackupResult<()> {
    if caps.protocol_version != PROTOCOL_VERSION {
        return Err(crate::BackupError::Verification(format!(
            "target qualification protocol {} is not supported (supported: {PROTOCOL_VERSION}) \
             — refusing before upload",
            caps.protocol_version
        )));
    }
    if caps.mode != remote_retention::MODE_QUALIFIED_V1 {
        return Err(crate::BackupError::Verification(format!(
            "target retention mode {:?} is not qualified — refusing before upload",
            caps.mode
        )));
    }
    if caps.target_id != expect.target_id
        || caps.recovery_domain != expect.recovery_domain
        || caps.key_epoch != expect.key_epoch
    {
        return Err(crate::BackupError::Verification(
            "target identity does not match the imported source expectations — refusing \
             before upload"
                .into(),
        ));
    }
    match caps.verifier_epoch {
        Some(epoch) if epoch == expect.verifier_epoch => {}
        Some(other) => {
            return Err(crate::BackupError::Verification(format!(
                "target reports verifier epoch {other} but the imported expectations bind \
                 epoch {} — a verifier change needs a fresh admin trust export; refusing \
                 before upload",
                expect.verifier_epoch
            )));
        }
        None => {
            return Err(crate::BackupError::Verification(
                "target reports no verifier epoch (not fully provisioned) — refusing before \
                 upload"
                    .into(),
            ));
        }
    }
    if !caps.allowed_scopes.iter().any(|s| s == &expect.scope) {
        return Err(crate::BackupError::Verification(format!(
            "the target does not allow scope {} — refusing before upload",
            expect.scope
        )));
    }
    Ok(())
}

/// The qualification context the qualified upload commits under.
pub fn qualification_context(expect: &BackupSourceQualification) -> QualificationContext {
    QualificationContext {
        protocol_version: PROTOCOL_VERSION,
        target_id: expect.target_id.clone(),
        recovery_domain: expect.recovery_domain.clone(),
        key_epoch: expect.key_epoch,
    }
}

/// A checked append-role transport pair built from the imported
/// expectations. Production: `qualified_production[_with_trust_root]`
/// (HTTPS, certificate+hostname validation ON, redirects never
/// followed; a pinned CA is the ONLY trust root). `loopback_test` is
/// the EXPLICIT library fixture seam — plaintext loopback only, never
/// a saved production policy. When a pinned PEM is used, it is written
/// to a private 0600 file under `pem_scratch_dir` and removed when this
/// guard drops (no system temp, no ambient credential files).
pub struct CheckedSourceTransport {
    pub push: BackupClient,
    pub retention: RemoteRetentionClient,
    pem_path: Option<PathBuf>,
}

impl Drop for CheckedSourceTransport {
    fn drop(&mut self) {
        if let Some(p) = self.pem_path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl CheckedSourceTransport {
    pub fn build(
        url: &str,
        append_token: &str,
        expect: &BackupSourceQualification,
        loopback_test: bool,
        pem_scratch_dir: &Path,
    ) -> BackupResult<Self> {
        if let Some(pem) = &expect.trust_root_pem {
            // "Parse exactly a usable CA": the pinned PEM must construct a
            // real reqwest certificate — a syntactically-fenced but
            // unusable blob refuses here, before any connection.
            reqwest::Certificate::from_pem(pem.as_bytes())
                .map_err(|e| crate::BackupError::Setup(format!("trust root pem: {e}")))?;
        }
        let (push, retention, pem_path) = if loopback_test {
            // Fixture seam: loopback host only, no trust-root pinning
            // (the loopback seam is plaintext by definition).
            (
                BackupClient::qualified_loopback_test(url, append_token)?,
                RemoteRetentionClient::loopback_test(url, append_token, ClientRole::Append)?,
                None,
            )
        } else if let Some(pem) = &expect.trust_root_pem {
            std::fs::create_dir_all(pem_scratch_dir)?;
            let pem_path = pem_scratch_dir.join(format!(
                "source-trust-root-{}.pem",
                uuid::Uuid::new_v4().simple()
            ));
            let mut pem_guard = crate::agent::TempFileGuard::new(pem_path.clone());
            {
                #[cfg(unix)]
                {
                    use std::io::Write;
                    use std::os::unix::fs::OpenOptionsExt;
                    let mut f = std::fs::OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .mode(0o600)
                        .open(&pem_path)?;
                    f.write_all(pem.as_bytes())?;
                    f.flush()?;
                }
                #[cfg(not(unix))]
                std::fs::write(&pem_path, pem.as_bytes())?;
            }
            let push =
                BackupClient::qualified_production_with_trust_root(url, append_token, &pem_path)?;
            let retention = RemoteRetentionClient::production_with_trust_root(
                url,
                append_token,
                ClientRole::Append,
                &pem_path,
            )?;
            pem_guard.disarm();
            (push, retention, Some(pem_path))
        } else {
            (
                BackupClient::qualified_production(url, append_token)?,
                RemoteRetentionClient::production(url, append_token, ClientRole::Append)?,
                None,
            )
        };
        Ok(Self {
            push,
            retention,
            pem_path,
        })
    }
}

/// The bounded CURRENT-anchor readback result. Distinguishes transport
/// availability (an unreachable target is UNAVAILABLE, never a cached
/// green) from qualification refusals (identity mismatch/malformed
/// anchors) from an honest no-anchor-yet state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurrentRead {
    /// Transport/auth/read failed — availability problem, NEVER green.
    Unavailable(String),
    /// The response exists but cannot be trusted for these expectations
    /// (identity mismatch, malformed/contradictory anchors).
    Unqualified(String),
    /// Authenticated response, no same-scope anchor yet.
    NoAnchor,
    /// Authenticated current anchor facts for the expected scope.
    /// Boxed so the common `Unavailable`/`NoAnchor` replies stay small
    /// (clippy::large_enum_variant, no allow attribute).
    Current(Box<RemoteCurrentFacts>),
}

/// Nonsecret facts of an independently verified CURRENT remote anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCurrentFacts {
    pub target_id: String,
    pub recovery_domain: String,
    pub key_epoch: u64,
    pub verifier_epoch: u64,
    pub scope: String,
    pub snapshot_id: String,
    pub envelope_sha256: String,
    pub commit_sequence: u64,
    pub generation: u64,
    pub verified_at: chrono::DateTime<chrono::Utc>,
    /// Digest of the verifier's persisted drill evidence for this
    /// anchor (nonsecret).
    pub evidence_sha256: String,
    /// The exact public aggregate coverage the anchor was verified for.
    pub coverage: crate::coverage::CoverageSummary,
}

impl RemoteCurrentFacts {
    /// True when the pending candidate and this anchor share the exact
    /// target identity, key/verifier epochs, and backup scope.
    pub fn same_identity_and_scope(&self, pending: &crate::status::RemoteCandidateFacts) -> bool {
        self.target_id == pending.target_id
            && self.recovery_domain == pending.recovery_domain
            && self.key_epoch == pending.key_epoch
            && self.verifier_epoch == pending.verifier_epoch
            && self.scope == pending.scope
    }

    /// True when the pending candidate facts are exactly this anchor:
    /// the independent verifier promoted THE candidate this source
    /// uploaded (same identity/scope/epochs + exact snapshot + envelope +
    /// commit sequence).
    pub fn matches_candidate(&self, pending: &crate::status::RemoteCandidateFacts) -> bool {
        self.same_identity_and_scope(pending)
            && self.snapshot_id == pending.snapshot_id
            && self.envelope_sha256 == pending.envelope_sha256
            && self.commit_sequence == pending.commit_sequence
    }
}

/// Bounded append-role CURRENT readback. The response identity is
/// validated AGAINST the caller's imported expectations — a
/// server-supplied identity never overwrites them, and a same-looking
/// wrong target never qualifies. At most one anchor per scope is
/// accepted; duplicates/contradictions refuse.
pub async fn read_current(
    retention: &RemoteRetentionClient,
    expect: &BackupSourceQualification,
) -> CurrentRead {
    let anchors = match retention.anchors().await {
        Ok(a) => a,
        Err(e) => return CurrentRead::Unavailable(format!("current read failed: {e}")),
    };
    classify_anchors(&anchors, expect)
}

/// Pure classification (directly unit-testable). `AnchorsResponse`
/// fields: protocol/target/domain/key-epoch/verifier-epoch bindings plus
/// per-scope anchor details.
pub fn classify_anchors(resp: &AnchorsResponse, expect: &BackupSourceQualification) -> CurrentRead {
    if resp.protocol_version != PROTOCOL_VERSION {
        return CurrentRead::Unqualified(format!(
            "anchors response protocol {} is not supported",
            resp.protocol_version
        ));
    }
    if resp.target_id != expect.target_id
        || resp.recovery_domain != expect.recovery_domain
        || resp.key_epoch != expect.key_epoch
        || resp.verifier_epoch != expect.verifier_epoch
    {
        return CurrentRead::Unqualified(
            "anchors response identity does not match the imported expectations".into(),
        );
    }
    let same_scope: Vec<_> = resp
        .anchors
        .iter()
        .filter(|a| a.scope == expect.scope)
        .collect();
    match same_scope.as_slice() {
        [] => CurrentRead::NoAnchor,
        [one] => {
            // Structural honesty: positive monotonic counters and a
            // canonical envelope digest — anything else refuses rather
            // than rendering a half-trusted anchor.
            if one.commit_sequence == 0 || one.generation == 0 {
                return CurrentRead::Unqualified(
                    "current anchor carries a non-positive commit sequence/generation".into(),
                );
            }
            if !valid_digest(&one.envelope_sha256) {
                return CurrentRead::Unqualified(
                    "current anchor envelope digest is not canonical".into(),
                );
            }
            CurrentRead::Current(Box::new(RemoteCurrentFacts {
                target_id: resp.target_id.clone(),
                recovery_domain: resp.recovery_domain.clone(),
                key_epoch: resp.key_epoch,
                verifier_epoch: resp.verifier_epoch,
                scope: one.scope.clone(),
                snapshot_id: one.snapshot_id.clone(),
                envelope_sha256: one.envelope_sha256.clone(),
                commit_sequence: one.commit_sequence,
                generation: one.generation,
                verified_at: one.verified_at,
                evidence_sha256: one.evidence_sha256.clone(),
                coverage: one.coverage.clone(),
            }))
        }
        _ => CurrentRead::Unqualified(
            "more than one anchor for the scope — contradictory target state refused".into(),
        ),
    }
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Candidate-vs-current classification for status rendering: the
/// pending candidate may be CURRENT (promotion observed), superseded by
/// a genuinely newer same-scope successor (historical, NOT current), or
/// still awaiting independent verification (either no anchor yet or the
/// current anchor has a strictly lower commit sequence than the newly
/// uploaded pending candidate). Only a same-sequence disagreement or an
/// identity/epoch/scope mismatch refuses (contradiction).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCandidateState {
    AwaitingVerification,
    Current,
    Superseded,
    /// Contradictory target state — never rendered green.
    Refused,
}

pub fn classify_candidate(
    pending: Option<&crate::status::RemoteCandidateFacts>,
    current: Option<&RemoteCurrentFacts>,
) -> Option<RemoteCandidateState> {
    let pending = pending?;
    let current = match current {
        None => return Some(RemoteCandidateState::AwaitingVerification),
        Some(c) => c,
    };
    if !current.same_identity_and_scope(pending) {
        return Some(RemoteCandidateState::Refused);
    }
    match current.commit_sequence.cmp(&pending.commit_sequence) {
        std::cmp::Ordering::Less => {
            // The current anchor is an older verified point; the newer
            // pending candidate is waiting for the independent verifier.
            Some(RemoteCandidateState::AwaitingVerification)
        }
        std::cmp::Ordering::Greater => {
            // A genuinely newer same-scope successor exists: the pending
            // point is superseded history, never "current".
            Some(RemoteCandidateState::Superseded)
        }
        std::cmp::Ordering::Equal => {
            if current.matches_candidate(pending) {
                Some(RemoteCandidateState::Current)
            } else {
                Some(RemoteCandidateState::Refused)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_expect() -> BackupSourceQualification {
        BackupSourceQualification {
            version: 1,
            target_url: "https://backup.example.com/".into(),
            target_id: "0f0e0d0c-0b0a-4901-8201-030405060708".into(),
            recovery_domain: "aa".repeat(32),
            key_epoch: 1,
            verifier_epoch: 3,
            scope: "DEVICE".into(),
            trust_root_pem: None,
        }
    }

    fn caps(expect: &BackupSourceQualification) -> CapabilitiesResponse {
        CapabilitiesResponse {
            protocol_version: PROTOCOL_VERSION,
            target_id: expect.target_id.clone(),
            recovery_domain: expect.recovery_domain.clone(),
            key_epoch: expect.key_epoch,
            verifier_epoch: Some(expect.verifier_epoch),
            allowed_scopes: vec!["DEVICE".into(), "LIBRARY".into()],
            mode: remote_retention::MODE_QUALIFIED_V1.to_string(),
            anchors: vec![],
        }
    }

    #[test]
    fn parse_accepts_valid_export() {
        let e = valid_expect();
        let json = format!(
            "{{\"version\":1,\"target_url\":\"https://backup.example.com/\",\
             \"target_id\":\"{}\",\"recovery_domain\":\"{}\",\"key_epoch\":1,\
             \"verifier_epoch\":3,\"scope\":\"DEVICE\",\"trust_root_pem\":null}}",
            e.target_id, e.recovery_domain
        );
        let parsed = parse_qualification_json(&json).expect("valid export parses");
        assert_eq!(parsed, e);
    }

    #[test]
    fn parse_rejects_duplicates_unknown_oversize_and_bad_shapes() {
        let e = valid_expect();
        // Build the JSON from a field map so each mutation replaces its
        // own field cleanly (no string surgery on the serialized doc).
        let mk = |fields: std::collections::BTreeMap<&str, String>| -> String {
            let body: Vec<String> = fields.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
            format!("{{{}}}", body.join(","))
        };
        let valid = |url: &str, domain: &str, key: &str, ve: &str, scope: &str, pem: &str| {
            let mut m = std::collections::BTreeMap::new();
            m.insert("version", "1".to_string());
            m.insert("target_url", format!("\"{url}\""));
            m.insert("target_id", format!("\"{}\"", e.target_id));
            m.insert("recovery_domain", format!("\"{domain}\""));
            m.insert("key_epoch", key.to_string());
            m.insert("verifier_epoch", ve.to_string());
            m.insert("scope", format!("\"{scope}\""));
            m.insert("trust_root_pem", pem.to_string());
            mk(m)
        };
        let dom = e.recovery_domain.clone();
        assert!(
            parse_qualification_json(&valid(
                "https://backup.example.com/",
                &dom,
                "1",
                "3",
                "DEVICE",
                "null"
            ))
            .is_ok()
        );
        // Duplicate key at the TOP level…
        let dup_top = format!(
            "{{\"version\":1,\"version\":2,\"target_url\":\"https://backup.example.com/\",\
             \"target_id\":\"{}\",\"recovery_domain\":\"{dom}\",\"key_epoch\":1,\
             \"verifier_epoch\":3,\"scope\":\"DEVICE\",\"trust_root_pem\":null}}",
            e.target_id
        );
        assert!(parse_qualification_json(&dup_top).is_err());
        // …and smuggled VERIFIER material is an unknown field.
        let smuggle = format!(
            "{{\"version\":1,\"target_url\":\"https://backup.example.com/\",\
             \"target_id\":\"{}\",\"recovery_domain\":\"{dom}\",\"key_epoch\":1,\
             \"verifier_epoch\":3,\"scope\":\"DEVICE\",\"trust_root_pem\":null,\
             \"verifier_token\":\"x\"}}",
            e.target_id
        );
        assert!(parse_qualification_json(&smuggle).is_err());
        // Bad shapes: http origin, userinfo, path, bad domain, zero
        // epochs, DB_ONLY scope, broken PEM fence, wrong version.
        for (label, doc) in [
            (
                "http",
                valid(
                    "http://backup.example.com/",
                    &dom,
                    "1",
                    "3",
                    "DEVICE",
                    "null",
                ),
            ),
            (
                "userinfo",
                valid(
                    "https://user:pw@backup.example.com/",
                    &dom,
                    "1",
                    "3",
                    "DEVICE",
                    "null",
                ),
            ),
            (
                "path",
                valid(
                    "https://backup.example.com/base",
                    &dom,
                    "1",
                    "3",
                    "DEVICE",
                    "null",
                ),
            ),
            (
                "query",
                valid(
                    "https://backup.example.com/?q=1",
                    &dom,
                    "1",
                    "3",
                    "DEVICE",
                    "null",
                ),
            ),
            (
                "domain-case",
                valid(
                    "https://backup.example.com/",
                    &"A".repeat(64),
                    "1",
                    "3",
                    "DEVICE",
                    "null",
                ),
            ),
            (
                "key-zero",
                valid(
                    "https://backup.example.com/",
                    &dom,
                    "0",
                    "3",
                    "DEVICE",
                    "null",
                ),
            ),
            (
                "verifier-zero",
                valid(
                    "https://backup.example.com/",
                    &dom,
                    "1",
                    "0",
                    "DEVICE",
                    "null",
                ),
            ),
            (
                "scope-dbonly",
                valid(
                    "https://backup.example.com/",
                    &dom,
                    "1",
                    "3",
                    "DB_ONLY",
                    "null",
                ),
            ),
            (
                "pem-fence",
                valid(
                    "https://backup.example.com/",
                    &dom,
                    "1",
                    "3",
                    "DEVICE",
                    "\"-----BEGIN CERTIFICATE-----\\nonly-one-fence\"",
                ),
            ),
        ] {
            assert!(
                parse_qualification_json(&doc).is_err(),
                "mutation {label} must be refused"
            );
        }
        // Wrong version.
        let mut m = std::collections::BTreeMap::new();
        m.insert("version", "2".to_string());
        m.insert("target_url", "\"https://backup.example.com/\"".to_string());
        m.insert("target_id", format!("\"{}\"", e.target_id));
        m.insert("recovery_domain", format!("\"{dom}\""));
        m.insert("key_epoch", "1".to_string());
        m.insert("verifier_epoch", "3".to_string());
        m.insert("scope", "\"DEVICE\"".to_string());
        m.insert("trust_root_pem", "null".to_string());
        assert!(
            parse_qualification_json(&mk(m)).is_err(),
            "version 2 refused"
        );
        // Oversized document.
        let oversized = format!("{{\"pad\":\"{}\"}}", "a".repeat(70_000));
        assert!(parse_qualification_json(&oversized).is_err());
    }

    #[test]
    fn local_validation_binds_url_and_domain() {
        let e = valid_expect();
        let wrapping = [0x11u8; 32];
        let domain = crate::retention::recovery_domain(&wrapping);
        let mut bound = e.clone();
        bound.recovery_domain = domain.clone();
        bound.target_url = "https://configured.example.com/".into();
        assert!(
            validate_against_local(&bound, "https://configured.example.com", &wrapping).is_ok()
        );
        assert!(
            validate_against_local(&bound, "https://other.example.com", &wrapping).is_err(),
            "CLI URL override mismatching saved expectations refuses"
        );
        // Wrong domain for the actual key refuses.
        assert!(validate_against_local(&e, &e.target_url, &wrapping).is_err());
    }

    #[test]
    fn preflight_binds_every_identity_dimension() {
        let e = valid_expect();
        assert!(preflight_capabilities(&caps(&e), &e).is_ok());

        let mut legacy = caps(&e);
        legacy.protocol_version = 0;
        legacy.mode = remote_retention::MODE_CONSERVATIVE_NO_PRUNE.into();
        assert!(preflight_capabilities(&legacy, &e).is_err());

        let mut future = caps(&e);
        future.protocol_version = PROTOCOL_VERSION + 1;
        assert!(preflight_capabilities(&future, &e).is_err());

        let mut wrong_id = caps(&e);
        wrong_id.target_id = "1f0e0d0c-0b0a-4901-8201-030405060708".into();
        assert!(preflight_capabilities(&wrong_id, &e).is_err());

        // Verifier-epoch change must NOT be adopted (no TOFU).
        let mut new_epoch = caps(&e);
        new_epoch.verifier_epoch = Some(4);
        assert!(preflight_capabilities(&new_epoch, &e).is_err());
        let mut none_epoch = caps(&e);
        none_epoch.verifier_epoch = None;
        assert!(preflight_capabilities(&none_epoch, &e).is_err());

        // Scope not allowed by the target refuses.
        let mut no_device = caps(&e);
        no_device.allowed_scopes = vec!["LIBRARY".into()];
        assert!(preflight_capabilities(&no_device, &e).is_err());
    }

    fn anchors_resp(
        expect: &BackupSourceQualification,
        anchor: Option<remote_retention::AnchorDetail>,
    ) -> AnchorsResponse {
        AnchorsResponse {
            protocol_version: PROTOCOL_VERSION,
            target_id: expect.target_id.clone(),
            recovery_domain: expect.recovery_domain.clone(),
            key_epoch: expect.key_epoch,
            verifier_epoch: expect.verifier_epoch,
            anchors: anchor.into_iter().collect(),
        }
    }

    fn detail(seq: u64, snap: &str) -> remote_retention::AnchorDetail {
        remote_retention::AnchorDetail {
            scope: "DEVICE".into(),
            snapshot_id: snap.into(),
            envelope_sha256: "ab".repeat(32),
            commit_sequence: seq,
            generation: seq,
            verified_at: chrono::Utc::now(),
            evidence_sha256: "cd".repeat(32),
            coverage: crate::coverage::CoverageSummary {
                scope: "DEVICE".into(),
                required: 1,
                captured: 1,
                excluded_remote: 0,
                pending: 0,
                missing_required: 0,
                unknown: 0,
                audio_free: 0,
                pending_reservations: 0,
                recording_count: 1,
            },
        }
    }

    #[test]
    fn anchor_classification_identity_and_contradictions() {
        let e = valid_expect();
        // No anchor yet.
        assert_eq!(
            classify_anchors(&anchors_resp(&e, None), &e),
            CurrentRead::NoAnchor
        );
        // Matching current.
        let resp = anchors_resp(&e, Some(detail(2, "snap-2")));
        let current = match classify_anchors(&resp, &e) {
            CurrentRead::Current(f) => f,
            other => panic!("expected current, got {other:?}"),
        };
        assert_eq!(current.snapshot_id, "snap-2");
        // Wrong target identity never qualifies.
        let mut foreign = anchors_resp(&e, Some(detail(2, "snap-2")));
        foreign.target_id = "1f0e0d0c-0b0a-4901-8201-030405060709".into();
        assert!(matches!(
            classify_anchors(&foreign, &e),
            CurrentRead::Unqualified(_)
        ));
        // Duplicate same-scope anchors refuse.
        let mut dup = anchors_resp(&e, Some(detail(2, "snap-2")));
        dup.anchors.push(detail(3, "snap-3"));
        assert!(matches!(
            classify_anchors(&dup, &e),
            CurrentRead::Unqualified(_)
        ));
        // Non-positive counters refuse.
        let mut zero = anchors_resp(&e, Some(detail(2, "snap-2")));
        zero.anchors[0].commit_sequence = 0;
        assert!(matches!(
            classify_anchors(&zero, &e),
            CurrentRead::Unqualified(_)
        ));
    }

    #[test]
    fn candidate_classification_current_superseded_refused() {
        use crate::status::RemoteCandidateFacts;
        let pending = RemoteCandidateFacts {
            target_id: "t".into(),
            recovery_domain: "d".into(),
            key_epoch: 1,
            verifier_epoch: 1,
            scope: "DEVICE".into(),
            snapshot_id: "snap-2".into(),
            envelope_sha256: "ab".repeat(32),
            commit_sequence: 2,
        };
        let mut facts = RemoteCurrentFacts {
            target_id: "t".into(),
            recovery_domain: "d".into(),
            key_epoch: 1,
            verifier_epoch: 1,
            scope: "DEVICE".into(),
            snapshot_id: "snap-2".into(),
            envelope_sha256: "ab".repeat(32),
            commit_sequence: 2,
            generation: 2,
            verified_at: chrono::Utc::now(),
            evidence_sha256: "cd".repeat(32),
            coverage: crate::coverage::CoverageSummary {
                scope: "DEVICE".into(),
                required: 1,
                captured: 1,
                excluded_remote: 0,
                pending: 0,
                missing_required: 0,
                unknown: 0,
                audio_free: 0,
                pending_reservations: 0,
                recording_count: 1,
            },
        };
        assert_eq!(
            classify_candidate(Some(&pending), None),
            Some(RemoteCandidateState::AwaitingVerification)
        );
        assert_eq!(
            classify_candidate(Some(&pending), Some(&facts)),
            Some(RemoteCandidateState::Current)
        );
        // A genuinely newer successor: pending is superseded history.
        facts.snapshot_id = "snap-3".into();
        facts.commit_sequence = 3;
        assert_eq!(
            classify_candidate(Some(&pending), Some(&facts)),
            Some(RemoteCandidateState::Superseded)
        );
        // Normal pending backup after anchor #1: current anchor is older
        // (`current.commit_sequence < pending.commit_sequence`) → awaiting
        // independent verification, NEVER refused.
        facts.commit_sequence = 1;
        facts.snapshot_id = "snap-1".into();
        facts.envelope_sha256 = "00".repeat(32);
        assert_eq!(
            classify_candidate(Some(&pending), Some(&facts)),
            Some(RemoteCandidateState::AwaitingVerification)
        );
        // Same commit_sequence with disagreeing snapshot_id or envelope refuses.
        facts.commit_sequence = 2;
        facts.snapshot_id = "snap-other".into();
        facts.envelope_sha256 = pending.envelope_sha256.clone();
        assert_eq!(
            classify_candidate(Some(&pending), Some(&facts)),
            Some(RemoteCandidateState::Refused)
        );
        facts.snapshot_id = pending.snapshot_id.clone();
        facts.envelope_sha256 = "ff".repeat(32);
        assert_eq!(
            classify_candidate(Some(&pending), Some(&facts)),
            Some(RemoteCandidateState::Refused)
        );
        // Any identity, epoch, or scope mismatch refuses regardless of commit_sequence.
        for (label, mutate) in [
            (
                "target_id",
                Box::new(|f: &mut RemoteCurrentFacts| f.target_id = "other-target".into())
                    as Box<dyn Fn(&mut RemoteCurrentFacts)>,
            ),
            (
                "recovery_domain",
                Box::new(|f: &mut RemoteCurrentFacts| f.recovery_domain = "other-domain".into()),
            ),
            (
                "key_epoch",
                Box::new(|f: &mut RemoteCurrentFacts| f.key_epoch = 99),
            ),
            (
                "verifier_epoch",
                Box::new(|f: &mut RemoteCurrentFacts| f.verifier_epoch = 99),
            ),
            (
                "scope",
                Box::new(|f: &mut RemoteCurrentFacts| f.scope = "LIBRARY".into()),
            ),
        ] {
            for seq in [1u64, 2, 3] {
                let mut f = RemoteCurrentFacts {
                    target_id: pending.target_id.clone(),
                    recovery_domain: pending.recovery_domain.clone(),
                    key_epoch: pending.key_epoch,
                    verifier_epoch: pending.verifier_epoch,
                    scope: pending.scope.clone(),
                    snapshot_id: pending.snapshot_id.clone(),
                    envelope_sha256: pending.envelope_sha256.clone(),
                    commit_sequence: seq,
                    generation: seq,
                    verified_at: chrono::Utc::now(),
                    evidence_sha256: "cd".repeat(32),
                    coverage: facts.coverage.clone(),
                };
                mutate(&mut f);
                assert_eq!(
                    classify_candidate(Some(&pending), Some(&f)),
                    Some(RemoteCandidateState::Refused),
                    "mismatch on {label} at seq={seq} must refuse"
                );
                assert!(
                    !f.matches_candidate(&pending),
                    "matches_candidate must reject {label} mismatch"
                );
            }
        }
        assert_eq!(classify_candidate(None, Some(&facts)), None);
    }

    #[test]
    fn checked_source_transport_build_cleans_up_pem_on_client_error() {
        let scratch = tempfile::tempdir().unwrap();
        let cert = rcgen::generate_simple_self_signed(vec!["backup.example".into()]).unwrap();
        let mut expect = valid_expect();
        expect.trust_root_pem = Some(cert.cert.pem());

        // Plaintext HTTP is rejected by qualified_production_with_trust_root;
        // the temporary source-trust-root-*.pem file must be unlinked via RAII.
        let res = CheckedSourceTransport::build(
            "http://not-https.example",
            "tok",
            &expect,
            false,
            scratch.path(),
        );
        assert!(res.is_err(), "non-HTTPS URL must fail production build");

        let leftovers: Vec<_> = std::fs::read_dir(scratch.path())
            .unwrap()
            .flatten()
            .collect();
        assert!(
            leftovers.is_empty(),
            "failed build must unlink source-trust-root-*.pem: {leftovers:?}"
        );
    }
}

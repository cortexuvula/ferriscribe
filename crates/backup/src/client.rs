//! Source-side client: push a built snapshot to the target agent, and
//! pull one back (restore-on-clean-machine, or the weekly drill pulling
//! from the target to test the FULL path).
//!
//! v3 (CAS) pushes upload each unique blob exactly once (`HEAD` first,
//! `PUT` only the absent ones — the target store is content-addressed),
//! then commit with the receipt + plaintext blob-hash list. Legacy (v2)
//! snapshot dirs are still pushed per-file over the original routes.

use std::path::{Path, PathBuf};

use serde::Serialize;
use zeroize::Zeroizing;

use crate::BackupResult;
use crate::remote_retention::{
    AnchorsResponse, CandidatesResponse, CapabilitiesResponse, ChallengeRequest, ChallengeResponse,
    PROTOCOL_VERSION, QualificationContext, QualifiedCommitReceipt, QualifyAck, QualifyRequest,
};
use crate::snapshot::{self, MANIFEST_FILE, PAYLOAD_DIR, RECEIPT_FILE, SnapshotReceipt};

/// Upper bound on JSON responses read by the client (capabilities,
/// snapshot listings, retention acks/challenges/candidates) so a hostile
/// or broken server cannot OOM the client.
const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Upper bound on HTTP error response text included in diagnostics.
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

/// What a CAS push actually transferred, for job events and the
/// incremental-backup acceptance tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PushStats {
    /// Blobs the target did not hold and were uploaded.
    pub uploaded: u64,
    /// Blobs already on the target (HEAD said present) — skipped.
    pub skipped: u64,
}

/// HTTP client for the backup target agent.
pub struct BackupClient {
    base_url: String,
    token: Zeroizing<String>,
    http: reqwest::Client,
    /// True ONLY for the checked constructors (Stage06 B2b1):
    /// `qualified_production`, `qualified_production_with_trust_root`,
    /// `qualified_loopback_test`. A legacy [`BackupClient::new`] can
    /// never perform a qualified push — enforced at the method boundary.
    transport_qualified: bool,
}

impl BackupClient {
    pub fn new(base_url: impl Into<String>, append_token: impl Into<String>) -> Self {
        // NO total request timeout: a single blob PUT can legitimately run
        // for hours on a relayed Tailscale link (the initial full push is
        // ~33 GB). Stalled DOWNLOADS/reads are bounded by the connect +
        // read timeouts; a SLOW upload survives, and a fully dead upload
        // peer is bounded only by the server closing the request — the
        // old blanket 300 s timeout aborted any blob larger than the link
        // could carry in five minutes, which was strictly worse.
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(120))
            // Credentials never follow redirects.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client builds");
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: Zeroizing::new(append_token.into()),
            http,
            transport_qualified: false,
        }
    }

    /// Checked production constructor (Stage06 B2b1): HTTPS origin only,
    /// TLS certificates/hostname actually verified, redirects NEVER
    /// followed, bearer never forwarded on downgrade/cross-origin. This
    /// is the ONLY constructor (besides the explicit loopback test seam
    /// and the pinned trust-root variant) that can perform qualified
    /// pushes and verifier raw transfer.
    pub fn qualified_production(
        base_url: impl Into<String>,
        append_token: impl Into<String>,
    ) -> BackupResult<Self> {
        Self::qualified_build(base_url, append_token, None)
    }

    /// Checked production constructor with a PINNED admin trust-root CA
    /// file (protected offline custom trust root): full certificate AND
    /// hostname validation stay ON — this never disables TLS or trusts
    /// everything. Since Stage06 R2 the pinned CA is the ONLY trust
    /// root (platform/system roots are NOT merged): see the
    /// `qualified_build` sandbox-TLS note.
    pub fn qualified_production_with_trust_root(
        base_url: impl Into<String>,
        append_token: impl Into<String>,
        ca_pem: &Path,
    ) -> BackupResult<Self> {
        let pem = std::fs::read(ca_pem)
            .map_err(|e| crate::BackupError::Setup(format!("trust root {e}")))?;
        let cert = reqwest::Certificate::from_pem(&pem)
            .map_err(|e| crate::BackupError::Setup(format!("trust root pem: {e}")))?;
        Self::qualified_build(base_url, append_token, Some(cert))
    }

    /// EXPLICIT loopback test seam (documented unqualified for
    /// production): plaintext HTTP to a loopback host only. Qualified
    /// pushes driven over this seam are test traffic, never production.
    /// (Deliberately does NOT enforce https — that is the point of the
    /// seam; redirects stay unfollowed and the loopback host is
    /// enforced.)
    pub fn qualified_loopback_test(
        base_url: impl Into<String>,
        append_token: impl Into<String>,
    ) -> BackupResult<Self> {
        let base = base_url.into().trim_end_matches('/').to_string();
        let parsed = reqwest::Url::parse(&base)
            .map_err(|e| crate::BackupError::Setup(format!("base URL: {e}")))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| crate::BackupError::Setup("base URL has no host".into()))?;
        if !is_loopback_host(&parsed) {
            return Err(crate::BackupError::Setup(format!(
                "loopback-test policy refuses non-loopback host {host:?}"
            )));
        }
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(120))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| crate::BackupError::Setup(format!("http client build failed: {e}")))?;
        Ok(Self {
            base_url: base,
            token: Zeroizing::new(append_token.into()),
            http,
            transport_qualified: true,
        })
    }

    fn qualified_build(
        base_url: impl Into<String>,
        append_token: impl Into<String>,
        extra_root: Option<reqwest::Certificate>,
    ) -> BackupResult<Self> {
        let base = base_url.into().trim_end_matches('/').to_string();
        let parsed = reqwest::Url::parse(&base)
            .map_err(|e| crate::BackupError::Setup(format!("base URL: {e}")))?;
        if parsed.scheme() != "https" {
            return Err(crate::BackupError::Setup(format!(
                "qualified production transport requires https:// (got {:?}) — no runtime \
                 allow-insecure switch exists",
                parsed.scheme()
            )));
        }
        let mut builder = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(120))
            // Credentials never follow redirects: an insecure redirect
            // can never carry the bearer token.
            .redirect(reqwest::redirect::Policy::none());
        // Stage06 R2 (J8 TLS backend): a PINNED trust root must take the
        // pure-rustls path. `add_root_certificate` merges the pinned CA
        // into rustls-platform-verifier (security-framework /
        // SecPolicyCreateSSL), which constructs a NULL policy under the
        // launcher's correct `(deny mach-lookup)` and PANICS at
        // transport construction inside the sandbox (reviewer R2 native
        // receipt). `tls_certs_only` disables platform roots entirely:
        // certificate AND hostname are validated against ONLY the pinned
        // CA — strictly stronger pinning (a platform-trusted MITM
        // certificate is now refused too). Nothing is disabled.
        if let Some(cert) = extra_root {
            builder = builder.tls_certs_only([cert]);
        }
        // No pinned root (system trust) deliberately keeps the platform
        // verifier: the OS trust store cannot be consulted without the
        // OS trust APIs. That constructor is for the UNCONFINED
        // app/agent context; a confined run reaching it fails closed
        // rather than widening the sandbox or silently trusting a
        // bundled root set.
        let http = builder
            .build()
            .map_err(|e| crate::BackupError::Setup(format!("http client build failed: {e}")))?;
        Ok(Self {
            base_url: base,
            token: Zeroizing::new(append_token.into()),
            http,
            transport_qualified: true,
        })
    }

    /// Whether this client was built by a checked constructor (B2b1).
    pub fn is_transport_qualified(&self) -> bool {
        self.transport_qualified
    }

    /// Push a built snapshot directory to the agent, then commit it. The
    /// snapshot id and receipt come from the local `receipt.json`.
    /// Re-pushing an already-committed id fails with a 409 from the target
    /// (append-only).
    ///
    /// v3 (CAS): every unique blob is uploaded at most once (HEAD first);
    /// `recordings_dir` resolves stream-staged entries that have no local
    /// payload file, and `wrapping_key` decrypts the manifest to learn
    /// the blob list (also sent with the commit — the agent is key-free;
    /// that list is its ONLY way to know GC reachability). v2 dirs keep
    /// the legacy per-file push and ignore both.
    ///
    /// Stage05 B2a: this is the LEGACY/unqualified transport (v2/v3 and
    /// context-less v4) — separately labelled and unqualified; it must
    /// not and cannot bypass the new qualification APIs. For
    /// qualified-protocol pushes use [`Self::push_snapshot_qualified`].
    pub async fn push_snapshot(
        &self,
        snapshot_dir: &Path,
        recordings_dir: Option<&Path>,
        wrapping_key: &[u8; 32],
    ) -> BackupResult<(SnapshotReceipt, PushStats)> {
        let (receipt, stats, _qualified) = self
            .push_snapshot_impl(snapshot_dir, recordings_dir, wrapping_key, None)
            .await?;
        Ok((receipt, stats))
    }

    /// Discover the target's retention capabilities BEFORE any qualified
    /// upload (append-role read of the public route).
    pub async fn discover_capabilities(&self) -> BackupResult<CapabilitiesResponse> {
        let resp = self
            .http
            .get(format!("{}/v1/retention/capabilities", self.base_url))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(crate::BackupError::Verification(format!(
                "capabilities failed: HTTP {} {}",
                status,
                read_bounded_error_text(resp).await
            )));
        }
        read_bounded_json(resp, "capabilities").await
    }

    /// Qualified-protocol push (Stage05 B2a): discover capabilities
    /// FIRST (an old/404/future/conservative target fails WITHOUT any
    /// upload), require mode QUALIFIED_V1 at protocol v1 with an exact
    /// identity match against `expect`, then push and commit with the
    /// `qualification_context`. The commit returns the target-computed
    /// envelope digest + monotonic commit_sequence — the target stays
    /// key-free; envelope integrity is NOT clinical qualification.
    pub async fn push_snapshot_qualified(
        &self,
        snapshot_dir: &Path,
        recordings_dir: Option<&Path>,
        wrapping_key: &[u8; 32],
        expect: &QualificationContext,
    ) -> BackupResult<(SnapshotReceipt, PushStats, QualifiedCommitReceipt)> {
        if !self.transport_qualified {
            return Err(crate::BackupError::Setup(
                "legacy BackupClient::new cannot perform a qualified push — use a checked \\
                 constructor (qualified_production / qualified_production_with_trust_root / \\
                 qualified_loopback_test)"
                    .into(),
            ));
        }
        let caps = self.discover_capabilities().await?;
        if caps.protocol_version != PROTOCOL_VERSION {
            return Err(crate::BackupError::Verification(format!(
                "target qualification protocol {} is not supported by this client \
                 (supported: {PROTOCOL_VERSION}) — refusing before upload",
                caps.protocol_version
            )));
        }
        if caps.mode != crate::remote_retention::MODE_QUALIFIED_V1 {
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
                "target identity does not match the expected qualification context — \
                 refusing before upload"
                    .into(),
            ));
        }
        let (receipt, stats, qualified) = self
            .push_snapshot_impl(snapshot_dir, recordings_dir, wrapping_key, Some(expect))
            .await?;
        let qualified = qualified.ok_or_else(|| {
            crate::BackupError::Verification(
                "qualified commit response missing qualified receipt".into(),
            )
        })?;
        Ok((receipt, stats, qualified))
    }

    async fn push_snapshot_impl(
        &self,
        snapshot_dir: &Path,
        recordings_dir: Option<&Path>,
        wrapping_key: &[u8; 32],
        qualification: Option<&QualificationContext>,
    ) -> BackupResult<(SnapshotReceipt, PushStats, Option<QualifiedCommitReceipt>)> {
        let receipt: SnapshotReceipt =
            serde_json::from_slice(&std::fs::read(snapshot_dir.join(RECEIPT_FILE))?)?;

        // The manifest is needed in both branches: the blob list for a CAS
        // push, and the commit payload. Decrypt once.
        let manifest_bytes = std::fs::read(snapshot_dir.join(MANIFEST_FILE))?;
        let manifest = if receipt.version >= 3 {
            let aes_key = crate::keys::snapshot_aes_key(wrapping_key);
            let plain =
                medical_security::file_crypto::decrypt_bytes_with_key(&aes_key, &manifest_bytes)
                    .map_err(|e| {
                        crate::BackupError::Verification(format!("manifest decrypt failed: {e}"))
                    })?;
            Some(
                serde_json::from_slice::<snapshot::SnapshotManifest>(&plain)
                    .map_err(|e| crate::BackupError::Format(format!("manifest parse: {e}")))?,
            )
        } else {
            None
        };

        let stats = match &manifest {
            Some(m) => {
                self.push_cas(snapshot_dir, &receipt, recordings_dir, m)
                    .await?
            }
            None => self.push_legacy(snapshot_dir, &receipt).await?,
        };

        // Commit — the agent freezes the snapshot read-only.
        let mut body = serde_json::to_value(&receipt)?;
        if let Some(m) = &manifest {
            let mut hashes: Vec<String> = m.entries.iter().map(|e| e.sha256.clone()).collect();
            hashes.sort();
            hashes.dedup();
            body["blobs"] = serde_json::json!(hashes);
        }
        if let Some(ctx) = qualification {
            // Optional v4 qualification context (exact-match required by
            // the target; a mismatch refuses the commit).
            body["qualification_context"] = serde_json::to_value(ctx)?;
        }
        let resp = self
            .http
            .post(format!(
                "{}/v1/snapshots/{}/commit",
                self.base_url, receipt.snapshot_id
            ))
            .bearer_auth(self.token.as_str())
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(crate::BackupError::Verification(format!(
                "commit failed: HTTP {} {}",
                status,
                read_bounded_error_text(resp).await
            )));
        }
        let qualified = if qualification.is_some() {
            let q: QualifiedCommitReceipt = read_bounded_json(resp, "commit ack").await?;
            Some(q)
        } else {
            None
        };
        Ok((receipt, stats, qualified))
    }

    /// Legacy (v2) per-file push: manifest + every payload file.
    async fn push_legacy(
        &self,
        snapshot_dir: &Path,
        receipt: &SnapshotReceipt,
    ) -> BackupResult<PushStats> {
        // manifest.json.enc at the snapshot root…
        self.put_file(
            &receipt.snapshot_id,
            MANIFEST_FILE,
            &std::fs::read(snapshot_dir.join(MANIFEST_FILE))?,
        )
        .await?;
        // …and every payload file.
        let payload_dir = snapshot_dir.join(PAYLOAD_DIR);
        let mut names: Vec<String> = std::fs::read_dir(&payload_dir)?
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect();
        names.sort();
        let mut uploaded = 0u64;
        for name in names {
            let bytes = std::fs::read(payload_dir.join(&name))?;
            self.put_file(
                &receipt.snapshot_id,
                &format!("{PAYLOAD_DIR}/{name}"),
                &bytes,
            )
            .await?;
            uploaded += 1;
        }
        Ok(PushStats {
            uploaded,
            skipped: 0,
        })
    }

    /// CAS (v3) push: manifest via the snapshot file route, then each
    /// referenced blob once. Stream-staged recordings (no local payload
    /// file) are streamed from `recordings_dir`.
    async fn push_cas(
        &self,
        snapshot_dir: &Path,
        receipt: &SnapshotReceipt,
        recordings_dir: Option<&Path>,
        manifest: &snapshot::SnapshotManifest,
    ) -> BackupResult<PushStats> {
        self.put_file(
            &receipt.snapshot_id,
            MANIFEST_FILE,
            &std::fs::read(snapshot_dir.join(MANIFEST_FILE))?,
        )
        .await?;

        let payload_dir = snapshot_dir.join(PAYLOAD_DIR);
        let mut stats = PushStats::default();
        let mut seen = std::collections::HashSet::new();
        for entry in &manifest.entries {
            if !seen.insert(entry.sha256.clone()) {
                continue; // two manifest entries may share one blob
            }
            // Staged locally, or stream from the recordings source?
            let staged = payload_dir.join(&entry.sha256);
            let source: PathBuf = if staged.is_file() {
                staged
            } else if let Some(dir) = recordings_dir
                && let Some(name) = entry.relative_path.strip_prefix("recordings/")
            {
                let p = dir.join(name);
                if !p.is_file() {
                    // PHI rule: the recording filename may embed a patient
                    // name and lives only inside the ENCRYPTED manifest —
                    // errors carry the blob hash prefix, never the name.
                    return Err(crate::BackupError::Verification(format!(
                        "stream-staged blob source missing for blob {}",
                        &entry.sha256[..8.min(entry.sha256.len())]
                    )));
                }
                p
            } else {
                return Err(crate::BackupError::Verification(format!(
                    "no local payload for blob {} and no recordings_dir to stream it from \
                     (was this snapshot built in Stream mode?)",
                    &entry.sha256[..8.min(entry.sha256.len())]
                )));
            };
            if self.head_blob(&entry.sha256).await? {
                stats.skipped += 1;
            } else {
                self.put_blob(&entry.sha256, &source).await?;
                stats.uploaded += 1;
            }
        }
        Ok(stats)
    }

    async fn put_file(&self, id: &str, path: &str, body: &[u8]) -> BackupResult<()> {
        let resp = self
            .http
            .put(format!(
                "{}/v1/snapshots/{id}/file?path={path}",
                self.base_url
            ))
            .bearer_auth(self.token.as_str())
            .body(body.to_vec())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = read_bounded_error_text(resp).await;
            // Exact-retry after a commit whose durable-state write failed
            // (or any re-push of an already-committed id): the target
            // refuses the upload as append-only, and the commit below
            // re-validates byte equality and returns the EXISTING durable
            // result — tolerating this specific refusal lets the retry
            // reach that idempotent commit.
            if status == reqwest::StatusCode::CONFLICT && text.contains("already committed") {
                return Ok(());
            }
            return Err(crate::BackupError::Verification(format!(
                "upload of {path} failed: HTTP {} {}",
                status, text
            )));
        }
        Ok(())
    }

    /// Does the target already hold this blob?
    async fn head_blob(&self, hash: &str) -> BackupResult<bool> {
        let resp = self
            .http
            .head(format!("{}/v1/blobs/{hash}", self.base_url))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        match resp.status() {
            reqwest::StatusCode::NO_CONTENT => Ok(true),
            reqwest::StatusCode::NOT_FOUND => Ok(false),
            other => Err(crate::BackupError::Verification(format!(
                "blob existence check failed: HTTP {other}"
            ))),
        }
    }

    /// Stream a blob from `source` — the file is never buffered whole
    /// (blobs can be ~1 GB).
    async fn put_blob(&self, hash: &str, source: &Path) -> BackupResult<()> {
        let file = tokio::fs::File::open(source).await?;
        let stream = tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024);
        let resp = self
            .http
            .put(format!("{}/v1/blobs/{hash}", self.base_url))
            .bearer_auth(self.token.as_str())
            .body(reqwest::Body::wrap_stream(stream))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(crate::BackupError::Verification(format!(
                "blob upload failed: HTTP {} {}",
                status,
                read_bounded_error_text(resp).await
            )));
        }
        Ok(())
    }

    /// List committed snapshots on the target (newest first).
    pub async fn list_snapshots(&self) -> BackupResult<Vec<SnapshotReceipt>> {
        let resp = self
            .http
            .get(format!("{}/v1/snapshots", self.base_url))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(crate::BackupError::Verification(format!(
                "list failed: HTTP {}",
                resp.status()
            )));
        }
        read_bounded_json(resp, "list snapshots").await
    }

    /// Pull a snapshot (or the latest, when `id` is `None`) into
    /// `dest_dir/<snapshot-id>/` and verify it end-to-end (R5) before
    /// trusting a single byte's placement. Returns the local path.
    pub async fn pull_snapshot(
        &self,
        id: Option<&str>,
        dest_dir: &Path,
        wrapping_key: &[u8; 32],
    ) -> BackupResult<PathBuf> {
        let receipts = self.list_snapshots().await?;
        let receipt = match id {
            Some(wanted) => receipts
                .iter()
                .find(|r| r.snapshot_id == wanted)
                .ok_or_else(|| {
                    crate::BackupError::Verification(format!(
                        "snapshot {wanted} not found on target"
                    ))
                })?,
            None => receipts.first().ok_or_else(|| {
                crate::BackupError::Verification("target has no snapshots".into())
            })?,
        };
        let local_dir = dest_dir.join(&receipt.snapshot_id);
        // Wire-supplied names are joined into local paths and interpolated
        // into request URLs — validate them BEFORE any use. A malicious or
        // corrupted target must not be able to traverse out of the
        // destination or corrupt the request URL.
        validate_plain_name("snapshot id", &receipt.snapshot_id)?;
        std::fs::create_dir_all(dest_dir)?;

        // Stage into a unique sibling directory under `dest_dir` with an RAII
        // cleanup guard so network drops, wrong keys, or tampering never leave
        // partial/unverified files at `dest_dir/<snapshot_id>` that break retries.
        struct PullStagingGuard(Option<PathBuf>);
        impl Drop for PullStagingGuard {
            fn drop(&mut self) {
                if let Some(dir) = self.0.take() {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
        let staging_dir = dest_dir.join(format!(
            ".tmp-pull-{}-{}",
            receipt.snapshot_id,
            uuid::Uuid::new_v4().simple()
        ));
        let mut guard = PullStagingGuard(Some(staging_dir.clone()));
        std::fs::create_dir_all(staging_dir.join(PAYLOAD_DIR))?;

        // Receipt from the target.
        let receipt_bytes = self.get_file(&receipt.snapshot_id, RECEIPT_FILE).await?;
        std::fs::write(staging_dir.join(RECEIPT_FILE), &receipt_bytes)?;

        // Manifest + every payload blob. The manifest is encrypted on the
        // wire (it contains PHI-sensitive paths); decrypt locally with the
        // wrapping key to learn which blobs to fetch.
        let manifest_bytes = self.get_file(&receipt.snapshot_id, MANIFEST_FILE).await?;
        std::fs::write(staging_dir.join(MANIFEST_FILE), &manifest_bytes)?;
        let aes_key = crate::keys::snapshot_aes_key(wrapping_key);
        let manifest_plain =
            medical_security::file_crypto::decrypt_bytes_with_key(&aes_key, &manifest_bytes)
                .map_err(|e| {
                    crate::BackupError::Verification(format!("manifest decrypt failed: {e}"))
                })?;
        let manifest: snapshot::SnapshotManifest = serde_json::from_slice(&manifest_plain)
            .map_err(|e| crate::BackupError::Format(format!("manifest parse: {e}")))?;

        let mut fetched = std::collections::HashSet::new();
        for entry in &manifest.entries {
            validate_plain_name("entry opaque_name", &entry.opaque_name)?;
            let dest = staging_dir.join(PAYLOAD_DIR).join(&entry.opaque_name);
            if receipt.version >= 3 {
                // CAS: one shared blob on the target serves every entry
                // referencing it (opaque_name == hash). Dedup by hash only
                // in this branch — a v2 snapshot may hold two entries with
                // identical bytes under DIFFERENT opaque names, and each
                // private copy must still be fetched.
                validate_cas_hash(&entry.sha256)?;
                if entry.opaque_name != entry.sha256 {
                    return Err(crate::BackupError::Format(
                        "v3 manifest entry has opaque_name != sha256".into(),
                    ));
                }
                if !fetched.insert(entry.sha256.clone()) {
                    continue;
                }
                self.get_blob(&entry.sha256, &dest).await?;
            } else {
                let bytes = self
                    .get_file(
                        &receipt.snapshot_id,
                        &format!("{PAYLOAD_DIR}/{}", entry.opaque_name),
                    )
                    .await?;
                std::fs::write(&dest, bytes)?;
            }
        }

        // Fail closed: the pulled snapshot must verify before atomic publish.
        snapshot::verify_snapshot(&staging_dir, wrapping_key)?;
        std::fs::rename(&staging_dir, &local_dir)?;
        guard.0 = None;
        Ok(local_dir)
    }

    /// Stream a blob down to `dest` — never buffered whole.
    async fn get_blob(&self, hash: &str, dest: &Path) -> BackupResult<()> {
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;

        let resp = self
            .http
            .get(format!("{}/v1/blobs/{hash}", self.base_url))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(crate::BackupError::Verification(format!(
                "blob download failed: HTTP {}",
                resp.status()
            )));
        }
        let mut file = tokio::fs::File::create(dest).await?;
        let write_res: BackupResult<()> = async {
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| {
                    crate::BackupError::Verification(format!("blob download aborted: {e}"))
                })?;
                file.write_all(&chunk).await?;
            }
            file.sync_all().await?;
            Ok(())
        }
        .await;
        drop(file);
        if let Err(e) = write_res {
            let _ = tokio::fs::remove_file(dest).await;
            return Err(e);
        }
        Ok(())
    }

    async fn get_file(&self, id: &str, path: &str) -> BackupResult<Vec<u8>> {
        let resp = self
            .http
            .get(format!(
                "{}/v1/snapshots/{id}/file?path={path}",
                self.base_url
            ))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(crate::BackupError::Verification(format!(
                "download of {path} failed: HTTP {}",
                resp.status()
            )));
        }
        Ok(resp.bytes().await?.to_vec())
    }

    // ── checked verifier raw transfer (Stage06 B2b1) ─────────────────

    /// Checked literal fetch of one bounded snapshot file for the
    /// verifier's target-copy transfer. Refuses oversize responses
    /// BEFORE returning anything usable; only plain validated names are
    /// interpolated into the URL (no traversal/metacharacters).
    pub async fn fetch_snapshot_file_bounded(
        &self,
        id: &str,
        name: &str,
        max_bytes: u64,
    ) -> BackupResult<Vec<u8>> {
        validate_plain_name("snapshot file", name)?;
        validate_plain_name("snapshot id", id)?;
        let resp = self
            .http
            .get(format!(
                "{}/v1/snapshots/{id}/file?path={name}",
                self.base_url
            ))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(crate::BackupError::Verification(format!(
                "verifier fetch of snapshot file failed: HTTP {}",
                resp.status()
            )));
        }
        let len = resp.content_length().unwrap_or(0);
        if len > max_bytes {
            return Err(crate::BackupError::Verification(format!(
                "snapshot file declares {len} bytes — over the transfer cap"
            )));
        }
        let mut buf: Vec<u8> = Vec::with_capacity(len as usize);
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                crate::BackupError::Verification(format!("verifier file transfer aborted: {e}"))
            })?;
            if (buf.len() as u64) + (chunk.len() as u64) > max_bytes {
                return Err(crate::BackupError::Verification(
                    "snapshot file exceeded the transfer cap mid-stream — refusing".into(),
                ));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    /// Checked literal fetch of a committed snapshot's stored
    /// `blobs.idx` (hash reference index — PHI-free).
    pub async fn fetch_blobs_idx_bounded(&self, id: &str, max_bytes: u64) -> BackupResult<Vec<u8>> {
        validate_plain_name("snapshot id", id)?;
        let resp = self
            .http
            .get(format!("{}/v1/snapshots/{id}/blobs.idx", self.base_url))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(crate::BackupError::Verification(format!(
                "verifier fetch of blobs.idx failed: HTTP {}",
                resp.status()
            )));
        }
        let len = resp.content_length().unwrap_or(0);
        if len > max_bytes {
            return Err(crate::BackupError::Verification(
                "blobs.idx exceeds the transfer cap".into(),
            ));
        }
        let mut buf: Vec<u8> = Vec::with_capacity(len as usize);
        let mut stream = resp.bytes_stream();
        use futures_util::StreamExt;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                crate::BackupError::Verification(format!("blobs.idx transfer aborted: {e}"))
            })?;
            if (buf.len() as u64) + (chunk.len() as u64) > max_bytes {
                return Err(crate::BackupError::Verification(
                    "blobs.idx exceeded the transfer cap mid-stream".into(),
                ));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    /// Checked streaming blob fetch into `dest` — bounded by
    /// `max_bytes`, never buffered whole, content-length declared caps
    /// honored. Returns the stored length actually written.
    pub async fn fetch_blob_bounded(
        &self,
        hash: &str,
        dest: &Path,
        max_bytes: u64,
    ) -> BackupResult<u64> {
        validate_cas_hash(hash)?;
        let resp = self
            .http
            .get(format!("{}/v1/blobs/{hash}", self.base_url))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(crate::BackupError::Verification(format!(
                "verifier blob fetch failed: HTTP {}",
                resp.status()
            )));
        }
        let len = resp.content_length().unwrap_or(0);
        if len > max_bytes {
            return Err(crate::BackupError::Verification(format!(
                "blob declares {len} bytes — over the transfer cap"
            )));
        }
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::create(dest).await?;
        let write_res: BackupResult<u64> = async {
            let mut written: u64 = 0;
            let mut stream = resp.bytes_stream();
            use futures_util::StreamExt;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| {
                    crate::BackupError::Verification(format!("verifier blob transfer aborted: {e}"))
                })?;
                written = written
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| crate::BackupError::Verification("blob size overflow".into()))?;
                if written > max_bytes {
                    return Err(crate::BackupError::Verification(
                        "blob exceeded the transfer cap mid-stream — refusing".into(),
                    ));
                }
                file.write_all(&chunk).await?;
            }
            file.sync_all().await?;
            Ok(written)
        }
        .await;
        drop(file);
        match write_res {
            Ok(written) => Ok(written),
            Err(e) => {
                let _ = tokio::fs::remove_file(dest).await;
                Err(e)
            }
        }
    }
}

// ── remote retention client (Stage05 B2a) ────────────────────────────────

/// Which principal a [`RemoteRetentionClient`] authenticates as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientRole {
    Append,
    Verifier,
    Admin,
}

/// Checked transport policy, enforced at the constructor boundary so no
/// typed method can create an unsafe default:
///
/// - `ProductionHttpsOnly` — the base URL MUST be `https://`; a
///   Tailscale-looking hostname on plain HTTP is NOT protection.
/// - `LoopbackTestOnly` — an EXPLICIT test seam: plaintext HTTP is
///   allowed solely for `127.0.0.1` / `::1` / `localhost` hosts. This
///   policy is documented as UNQUALIFIED for production use.
///
/// Credentials never follow redirects (`Policy::none`) — an insecure
/// redirect can never carry the bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportPolicy {
    ProductionHttpsOnly,
    LoopbackTestOnly,
}

/// Typed client for the v1 remote retention/qualification protocol.
pub struct RemoteRetentionClient {
    base_url: String,
    token: Zeroizing<String>,
    http: reqwest::Client,
}

impl RemoteRetentionClient {
    /// Production constructor: HTTPS only. The B2b production
    /// source/verifier client uses this; it must never talk plaintext.
    pub fn production(
        base_url: impl Into<String>,
        token: impl Into<String>,
        _role: ClientRole,
    ) -> BackupResult<Self> {
        Self::build(base_url, token, TransportPolicy::ProductionHttpsOnly)
    }

    /// Explicit loopback TEST seam (documented unqualified for
    /// production): plaintext HTTP to a loopback host only.
    pub fn loopback_test(
        base_url: impl Into<String>,
        token: impl Into<String>,
        _role: ClientRole,
    ) -> BackupResult<Self> {
        Self::build(base_url, token, TransportPolicy::LoopbackTestOnly)
    }

    fn build(
        base_url: impl Into<String>,
        token: impl Into<String>,
        policy: TransportPolicy,
    ) -> BackupResult<Self> {
        Self::build_with_root(base_url, token, policy, None)
    }

    fn build_with_root(
        base_url: impl Into<String>,
        token: impl Into<String>,
        policy: TransportPolicy,
        extra_root: Option<reqwest::Certificate>,
    ) -> BackupResult<Self> {
        let base = base_url.into().trim_end_matches('/').to_string();
        let parsed = reqwest::Url::parse(&base)
            .map_err(|e| crate::BackupError::Setup(format!("base URL: {e}")))?;
        match policy {
            TransportPolicy::ProductionHttpsOnly => {
                if parsed.scheme() != "https" {
                    return Err(crate::BackupError::Setup(format!(
                        "production retention client requires https:// (got {:?}) — a \
                         Tailscale-looking hostname on plain HTTP is not protection",
                        parsed.scheme()
                    )));
                }
            }
            TransportPolicy::LoopbackTestOnly => {
                let host = parsed
                    .host_str()
                    .ok_or_else(|| crate::BackupError::Setup("base URL has no host".into()))?;
                if !is_loopback_host(&parsed) {
                    return Err(crate::BackupError::Setup(format!(
                        "loopback-test policy refuses non-loopback host {host:?}"
                    )));
                }
            }
        }
        let mut builder = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(30))
            .read_timeout(std::time::Duration::from_secs(120))
            // Credentials never follow redirects.
            .redirect(reqwest::redirect::Policy::none());
        // Stage06 R2 (J8 TLS backend): pinned trust root => pure-rustls
        // `tls_certs_only` (validate cert AND hostname against ONLY the
        // pinned CA). `add_root_certificate` kept the
        // rustls-platform-verifier path (security-framework /
        // SecPolicyCreateSSL), which PANICS under the launcher's `(deny
        // mach-lookup)` — the R2 confined-native blocker. See the
        // BackupClient::qualified_build note for the full rationale.
        if let Some(cert) = extra_root {
            builder = builder.tls_certs_only([cert]);
        }
        let http = builder
            .build()
            .map_err(|e| crate::BackupError::Setup(format!("http client build failed: {e}")))?;
        Ok(Self {
            base_url: base,
            token: Zeroizing::new(token.into()),
            http,
        })
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> BackupResult<T> {
        let resp = self
            .http
            .get(format!("{}{path}", self.base_url))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(crate::BackupError::Verification(format!(
                "GET {path} failed: HTTP {} {}",
                status,
                read_bounded_error_text(resp).await
            )));
        }
        read_bounded_json(resp, path).await
    }

    async fn post_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> BackupResult<T> {
        let resp = self
            .http
            .post(format!("{}{path}", self.base_url))
            .bearer_auth(self.token.as_str())
            .json(body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(crate::BackupError::Verification(format!(
                "POST {path} failed: HTTP {} {}",
                status,
                read_bounded_error_text(resp).await
            )));
        }
        read_bounded_json(resp, path).await
    }

    pub async fn capabilities(&self) -> BackupResult<CapabilitiesResponse> {
        self.get_json("/v1/retention/capabilities").await
    }

    pub async fn create_challenge(
        &self,
        req: &ChallengeRequest,
    ) -> BackupResult<ChallengeResponse> {
        self.post_json("/v1/retention/challenges", req).await
    }

    pub async fn qualify(&self, req: &QualifyRequest) -> BackupResult<QualifyAck> {
        self.post_json("/v1/retention/qualify", req).await
    }

    pub async fn anchors(&self) -> BackupResult<AnchorsResponse> {
        self.get_json("/v1/retention/anchors").await
    }

    /// GET /v1/retention/candidates (Stage06 B2b1, verifier-only route).
    pub async fn candidates(&self) -> BackupResult<CandidatesResponse> {
        self.get_json("/v1/retention/candidates").await
    }

    /// Checked production constructor variant with a PINNED admin
    /// trust-root CA file: full certificate AND hostname validation stay
    /// ON — a protected offline custom trust root, never trust-all.
    /// Since Stage06 R2 the pinned CA is the ONLY trust root
    /// (platform/system roots are NOT merged): see the
    /// `build_with_root` sandbox-TLS note.
    pub fn production_with_trust_root(
        base_url: impl Into<String>,
        token: impl Into<String>,
        role: ClientRole,
        ca_pem: &Path,
    ) -> BackupResult<Self> {
        let pem = std::fs::read(ca_pem)
            .map_err(|e| crate::BackupError::Setup(format!("trust root {e}")))?;
        let cert = reqwest::Certificate::from_pem(&pem)
            .map_err(|e| crate::BackupError::Setup(format!("trust root pem: {e}")))?;
        let _ = role;
        Self::build_with_root(
            base_url,
            token,
            TransportPolicy::ProductionHttpsOnly,
            Some(cert),
        )
    }

    pub async fn cancel_challenge(&self, challenge_id: &str) -> BackupResult<()> {
        validate_challenge_id(challenge_id)?;
        let resp = self
            .http
            .post(format!(
                "{}/v1/retention/challenges/{challenge_id}/cancel",
                self.base_url
            ))
            .bearer_auth(self.token.as_str())
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(crate::BackupError::Verification(format!(
                "cancel failed: HTTP {} {}",
                status,
                read_bounded_error_text(resp).await
            )));
        }
        Ok(())
    }
}

/// True when `parsed` targets a loopback host (`localhost`, `127.0.0.0/8`,
/// or IPv6 `::1`). Uses `parsed.host()` / bracket-unwrapped `host_str()`
/// so IPv6 loopback URLs such as `http://[::1]:port` work cleanly.
fn is_loopback_host(parsed: &reqwest::Url) -> bool {
    if parsed.host().is_none() {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

async fn read_bounded_bytes(
    resp: reqwest::Response,
    max_bytes: usize,
    label: &str,
) -> BackupResult<Vec<u8>> {
    use futures_util::StreamExt;
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(crate::BackupError::Verification(format!(
            "{label} response declares {len} bytes — over the {max_bytes}-byte cap"
        )));
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            crate::BackupError::Verification(format!("{label} response read aborted: {e}"))
        })?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(crate::BackupError::Verification(format!(
                "{label} response exceeded {max_bytes}-byte cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_bounded_error_text(resp: reqwest::Response) -> String {
    use futures_util::StreamExt;
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn read_bounded_json<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
    label: &str,
) -> BackupResult<T> {
    let bytes = read_bounded_bytes(resp, MAX_JSON_BODY_BYTES, label).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| crate::BackupError::Verification(format!("{label} json parse: {e}")))
}

/// Challenge IDs interpolated into `/v1/retention/challenges/{id}/cancel`
/// must be plain ASCII `[A-Za-z0-9_-]` (no `/`, `..`, `?`, `#`, or `%`).
fn validate_challenge_id(id: &str) -> BackupResult<()> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(crate::BackupError::Format(
            "challenge_id must be plain ASCII alphanumeric, '-' or '_'".into(),
        ))
    }
}

/// Wire-supplied names (snapshot ids, manifest `opaque_name`s) must be
/// boring single-component filenames before they are joined into local
/// paths or interpolated into request URLs. Restricting to
/// `[A-Za-z0-9._-]` simultaneously kills path traversal (`..`, `/`,
/// `\`), absolute paths, and URL metacharacters (`?`, `#`, `&`, spaces).
/// The name itself is deliberately NOT echoed into the error — a hostile
/// value can be arbitrarily large.
fn validate_plain_name(kind: &str, name: &str) -> BackupResult<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(crate::BackupError::Format(format!(
            "{kind} is not a plain single-component filename"
        )))
    }
}

/// v3 (CAS) blob names ARE their content hashes — enforce the 64-hex
/// shape before the value is interpolated into `/v1/blobs/{hash}` and
/// used as a dedup key.
fn validate_cas_hash(hash: &str) -> BackupResult<()> {
    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(crate::BackupError::Format(
            "v3 entry sha256 must be 64 hex characters".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_name_accepts_boring_filenames() {
        assert!(validate_plain_name("id", "snap-20260827-1a2b3c").is_ok());
        assert!(validate_plain_name("name", "f000042.bin").is_ok());
        assert!(
            validate_plain_name(
                "name",
                "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b6c7d8e9f0a1b2"
            )
            .is_ok()
        );
    }

    #[test]
    fn plain_name_rejects_traversal_and_url_metacharacters() {
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "/absolute",
            "a?query",
            "a#frag",
            "a&b",
            "a b",
            "a%20b",
            &"x".repeat(129),
        ] {
            assert!(
                validate_plain_name("test", bad).is_err(),
                "must reject {bad:?}"
            );
        }
    }

    #[test]
    fn cas_hash_requires_64_hex() {
        let good = "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4a5b6c7d8e9f0a1b2";
        assert!(validate_cas_hash(good).is_ok());
        assert!(validate_cas_hash(&good.to_uppercase()).is_ok());
        assert!(validate_cas_hash("../etc/passwd").is_err());
        assert!(validate_cas_hash("abc").is_err());
        assert!(validate_cas_hash(&format!("{good}!")).is_err());
        assert!(validate_cas_hash(&good[..63]).is_err());
    }

    #[test]
    fn loopback_host_accepts_ipv6_and_rejects_remote() {
        assert!(BackupClient::qualified_loopback_test("http://[::1]:8080", "tok").is_ok());
        assert!(BackupClient::qualified_loopback_test("http://127.0.0.1:8080", "tok").is_ok());
        assert!(BackupClient::qualified_loopback_test("http://localhost:8080", "tok").is_ok());
        assert!(BackupClient::qualified_loopback_test("http://example.com:8080", "tok").is_err());
        assert!(
            RemoteRetentionClient::loopback_test("http://[::1]:8080", "tok", ClientRole::Append)
                .is_ok()
        );
        assert!(
            RemoteRetentionClient::loopback_test(
                "http://192.168.1.5:8080",
                "tok",
                ClientRole::Append
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn cancel_challenge_rejects_traversal_and_metacharacters() {
        let client =
            RemoteRetentionClient::loopback_test("http://127.0.0.1:1", "tok", ClientRole::Verifier)
                .unwrap();
        for bad in ["", ".", "..", "../other", "a/b", "id?x=1", "id#frag", "a.b"] {
            let err = client
                .cancel_challenge(bad)
                .await
                .expect_err("must reject invalid challenge_id before network");
            assert!(
                matches!(err, crate::BackupError::Format(_)),
                "expected Format error for {bad:?}, got {err:?}"
            );
        }
        assert!(validate_challenge_id("0f0e0d0c-0b0a-4901-8201-030405060708").is_ok());
        assert!(validate_challenge_id("chal_123-ABC").is_ok());
    }

    #[tokio::test]
    async fn legacy_client_does_not_follow_redirects() {
        use axum::routing::get;
        let app = axum::Router::new()
            .route(
                "/v1/snapshots",
                get(|| async {
                    (
                        axum::http::StatusCode::FOUND,
                        [(axum::http::header::LOCATION, "/redirected")],
                    )
                }),
            )
            .route(
                "/redirected",
                get(|| async { axum::Json(Vec::<SnapshotReceipt>::new()) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = BackupClient::new(format!("http://{addr}"), "append-token");
        let res = client.list_snapshots().await;
        assert!(
            res.is_err(),
            "BackupClient::new must not follow 302 redirects"
        );
        server.abort();
    }

    #[tokio::test]
    async fn get_blob_unlinks_partial_file_on_stream_abort() {
        use axum::routing::get;
        let app = axum::Router::new().route(
            "/v1/blobs/{hash}",
            get(|| async {
                // Declare 1024 bytes but only send 10 bytes and close — hyper
                // surfaces an unexpected EOF stream error to the client.
                let body = axum::body::Body::from_stream(futures_util::stream::iter(vec![Ok::<
                    _,
                    std::io::Error,
                >(
                    axum::body::Bytes::from_static(b"0123456789"),
                )]));
                (
                    axum::http::StatusCode::OK,
                    [(axum::http::header::CONTENT_LENGTH, "1024")],
                    body,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("partial.blob");
        let client = BackupClient::new(format!("http://{addr}"), "append-token");
        let hash = "a".repeat(64);
        let err = client.get_blob(&hash, &dest).await;
        assert!(err.is_err(), "truncated blob stream must fail");
        assert!(
            !dest.exists(),
            "partial blob file must be unlinked on stream error"
        );
        server.abort();
    }

    #[test]
    fn backup_client_and_retention_client_store_tokens_in_zeroizing_buffers() {
        let client =
            BackupClient::qualified_production("https://backup.example.test", "secret-tok")
                .expect("client builds");
        let token_ref: &Zeroizing<String> = &client.token;
        assert_eq!(token_ref.as_str(), "secret-tok");

        let retention = RemoteRetentionClient::production(
            "https://backup.example.test",
            "retention-tok",
            ClientRole::Append,
        )
        .expect("retention client builds");
        let ret_token_ref: &Zeroizing<String> = &retention.token;
        assert_eq!(ret_token_ref.as_str(), "retention-tok");
    }

    #[tokio::test]
    async fn p1_8_pull_snapshot_stages_atomically_and_cleans_up_on_failure() {
        let root = tempfile::tempdir().unwrap();
        let app = crate::agent::router(crate::agent::AgentConfig {
            root: root.path().to_path_buf(),
            append_token: "append-tok".into(),
            admin_token: "admin-tok".into(),
            max_bytes: crate::agent::DEFAULT_MAX_BYTES,
            max_snapshots: crate::agent::DEFAULT_MAX_SNAPSHOTS,
            keep_n: None,
            qualification: None,
        })
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Build and push a valid snapshot to the agent.
        let src = tempfile::tempdir().unwrap();
        let db_key = [0x31u8; 32];
        let wrapping = [0x42u8; 32];
        let db_path = src.path().join("medical.db");
        let recordings = src.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let _db = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
        drop(_db);
        let built = tempfile::tempdir().unwrap();
        let lease = medical_db::ownership::try_acquire_shared(src.path()).unwrap();
        let receipt = snapshot::build_snapshot(
            &snapshot::BuildOptions {
                db_path,
                recordings_dir: recordings,
                keystore_path: None,
                dest_dir: built.path().to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging: snapshot::StagingMode::PrivateCopy,
                scope: crate::coverage::BackupScope::DbOnly,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .unwrap();

        let client = BackupClient::new(format!("http://{addr}"), "append-tok");
        client
            .push_snapshot(&built.path().join(&receipt.snapshot_id), None, &wrapping)
            .await
            .unwrap();

        // Pull with WRONG wrapping key must fail AND leave dest_dir completely empty.
        let dest = tempfile::tempdir().unwrap();
        let wrong_key = [0x99u8; 32];
        let err = client
            .pull_snapshot(Some(&receipt.snapshot_id), dest.path(), &wrong_key)
            .await;
        assert!(err.is_err(), "pull with wrong key must fail");
        assert!(
            std::fs::read_dir(dest.path()).unwrap().next().is_none(),
            "failed pull must leave no partial snapshot or .tmp-pull-* dir in dest_dir"
        );

        // Immediate retry into the same dest_dir with the right key must succeed cleanly.
        let pulled = client
            .pull_snapshot(Some(&receipt.snapshot_id), dest.path(), &wrapping)
            .await
            .expect("retry pull into clean dest_dir must succeed");
        assert_eq!(pulled, dest.path().join(&receipt.snapshot_id));
        assert!(pulled.is_dir());

        server.abort();
    }
}

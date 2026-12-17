//! Encrypted off-machine backup for FerriScribe.
//!
//! Design contract (see `.zcode/plans/plan-ferriscribe-off-machine-backup.md`):
//!
//! - **R1 Key escrow** — snapshots are encrypted under a *backup wrapping
//!   key* whose off-machine copies are two independent, individually
//!   verifiable escrow artifacts: a printable recovery sheet and an
//!   offline USB file ([`escrow`]). The SQLCipher DB key itself travels
//!   inside every snapshot, wrapped under the snapshot key, so ciphertext
//!   + escrow = recoverable.
//! - **R3 Append-only** — the target-side agent ([`agent`], added in a
//!   follow-up commit) exposes no delete/overwrite route to the push
//!   credential, so a compromised source cannot erase its own history.
//! - **R4 Tested restore** — [`drill`] restores the latest snapshot into a
//!   temp directory, opens the restored SQLCipher DB with the recovered
//!   key, decrypts a sample recording, and diffs record counts.
//! - **R5 Integrity + authenticity** — every snapshot carries an HMAC-SHA256
//!   tag over the receipt's canonical fields plus every payload hash;
//!   verification fails closed ([`snapshot::verify_snapshot`]).
//!
//! # PHI rules
//!
//! Snapshot filenames are opaque (`snap-<timestamp>-<rand>`, `fNNNNNN.bin`).
//! The plaintext receipt carries only counts, sizes, and the HMAC tag — no
//! paths, no patient data. Original relative paths (which may embed patient
//! names in recording filenames) live only inside the *encrypted* manifest.

pub mod agent;
pub mod client;
pub mod coverage;
pub mod drill;
pub mod escrow;
pub mod job;
pub mod keys;
pub mod launcher;
pub mod remote_retention;
pub mod restore_flow;
pub mod retention;
pub mod schedule;
pub mod snapshot;
pub mod source_remote;
pub mod status;
pub mod store;
#[cfg(all(unix, feature = "synthetic-native"))]
pub mod synthetic_native;
pub mod verifier;

/// Test-only: pin the process-level rustls `CryptoProvider` before any
/// `ServerConfig::builder()` call in the TLS fixtures. `cargo test --workspace`
/// unifies features across every member, so `tauri-plugin-updater` (through
/// src-tauri) adds rustls' `ring` on top of the `aws-lc-rs` that
/// reqwest/tokio-rustls enable, and rustls then refuses to pick a default
/// provider. Per-crate runs never see this (medical-backup alone enables only
/// `aws-lc-rs`). The production client goes through reqwest, which selects
/// its provider explicitly and is unaffected.
#[cfg(test)]
pub(crate) fn install_test_crypto_provider() {
    let _ = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// Errors surfaced by the backup tooling.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("keychain error: {0}")]
    Keychain(#[from] medical_security::keychain::KeychainError),
    #[error("crypto error: {0}")]
    Crypto(#[from] medical_security::file_crypto::FileCryptoError),
    #[error("database error: {0}")]
    Db(#[from] medical_db::DbError),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("transport error: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("snapshot verification failed: {0}")]
    Verification(String),
    /// Installation/deployment failures (sidecar staging, scheduling,
    /// task join errors) — nothing to do with key escrow.
    #[error("setup error: {0}")]
    Setup(String),
    #[error("escrow error: {0}")]
    Escrow(String),
    #[error("missing key material: {0}")]
    MissingKey(String),
    #[error("snapshot format error: {0}")]
    Format(String),
    /// The target agent root is owned by another live cooperating
    /// process (Stage05 B2a typed Busy — a bounded, retryable state,
    /// never a failed-backup state).
    #[error("agent root busy: {0}")]
    Busy(String),
}

impl BackupError {
    /// Bounded static error category safe to emit into logs or verifier output
    /// without formatting untrusted database or filesystem content.
    pub fn phi_safe_category(&self) -> &'static str {
        match self {
            BackupError::Io(_) => "io_error",
            BackupError::Keychain(_) => "keychain_error",
            BackupError::Crypto(_) => "crypto_error",
            BackupError::Db(d) => d.phi_safe_category(),
            BackupError::Json(_) => "json_error",
            BackupError::Transport(_) => "transport_error",
            BackupError::Verification(_) => "verification_error",
            BackupError::Setup(_) => "setup_error",
            BackupError::Escrow(_) => "escrow_error",
            BackupError::MissingKey(_) => "missing_key",
            BackupError::Format(_) => "format_error",
            BackupError::Busy(_) => "busy",
        }
    }
}

/// Result alias for the backup crate.
pub type BackupResult<T> = Result<T, BackupError>;

/// Raw rusqlite errors (backup opens its own connections alongside the
/// pooled ones from `medical_db`).
impl From<rusqlite::Error> for BackupError {
    fn from(e: rusqlite::Error) -> Self {
        BackupError::Db(medical_db::DbError::Sqlite(e))
    }
}

/// End-to-end transport tests: real agent (in-process, random port) +
/// real HTTP client, against real snapshots built from a SQLCipher
/// fixture. These encode the R3 contract — the source-side credential
/// physically cannot delete or overwrite history.
#[cfg(test)]
mod transport_tests {
    use super::*;
    use agent::{AgentConfig, router};
    use client::BackupClient;
    use snapshot::{BuildOptions, SnapshotReceipt, build_snapshot, verify_snapshot};
    use std::path::Path;

    use medical_core::types::recording::Recording;
    use medical_db::recordings::RecordingsRepo;
    use uuid::Uuid;

    struct Env {
        base_url: String,
        append: String,
        admin: String,
        _root: tempfile::TempDir,
    }

    async fn spawn_agent_with(max_bytes: u64, max_snapshots: usize, keep_n: Option<usize>) -> Env {
        let root = tempfile::tempdir().expect("root");
        std::fs::create_dir_all(root.path()).unwrap();
        let append = format!("append-{}", Uuid::new_v4());
        let admin = format!("admin-{}", Uuid::new_v4());
        let app = router(AgentConfig {
            root: root.path().to_path_buf(),
            append_token: append.clone(),
            admin_token: admin.clone(),
            max_bytes,
            max_snapshots,
            keep_n,
            qualification: None,
        })
        .expect("checked router builds for a free root");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        Env {
            base_url: format!("http://{addr}"),
            append,
            admin,
            _root: root,
        }
    }

    async fn spawn_agent() -> Env {
        spawn_agent_with(agent::DEFAULT_MAX_BYTES, agent::DEFAULT_MAX_SNAPSHOTS, None).await
    }

    fn build_fixture_snapshot(dest: &Path, salt: u8) -> SnapshotReceipt {
        build_fixture_snapshot_staged(dest, salt, snapshot::StagingMode::Hardlink, None).0
    }

    /// Stream-staged fixture build that also returns the recordings dir
    /// (kept alive via a leaked TempDir — test-scoped, disposable) so
    /// incremental tests can add recordings between builds and pass the
    /// dir to push for source streaming.
    fn build_fixture_snapshot_staged(
        dest: &Path,
        salt: u8,
        staging: snapshot::StagingMode,
        existing_recordings: Option<&Path>,
    ) -> (SnapshotReceipt, std::path::PathBuf) {
        let db_key = [salt; 32];
        let wrapping = [salt ^ 0xFF; 32];
        let src: &'static tempfile::TempDir =
            Box::leak(Box::new(tempfile::tempdir().expect("src")));
        let db_path = src.path().join("medical.db");
        let database = medical_db::Database::open(&db_path, Some(db_key)).expect("db");
        {
            let conn = database.conn().expect("conn");
            RecordingsRepo::insert(
                &conn,
                &Recording::new(
                    format!("r{salt}.enc"),
                    src.path().join(format!("r{salt}.enc")),
                ),
            )
            .expect("insert");
        }
        drop(database);
        // Real incremental semantics need the recordings dir to be STABLE
        // across builds (immutable ciphertext ⇒ stable hash). A fresh
        // GCM nonce per call would otherwise make every build look like a
        // new recording.
        let recordings: std::path::PathBuf = match existing_recordings {
            Some(dir) => dir.to_path_buf(),
            None => {
                let recordings = src.path().join("recordings");
                std::fs::create_dir_all(&recordings).unwrap();
                let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
                let blob = medical_security::file_crypto::encrypt_bytes_with_key(
                    &wav_key,
                    format!("RIFF patient audio {salt}").as_bytes(),
                )
                .unwrap();
                std::fs::write(recordings.join("r0.enc"), blob).unwrap();
                recordings
            }
        };

        let recordings = recordings.clone();
        let lease =
            medical_db::ownership::try_acquire_shared(src.path()).expect("fixture source lease");
        let receipt = build_snapshot(
            &BuildOptions {
                db_path,
                recordings_dir: recordings.clone(),
                keystore_path: None,
                dest_dir: dest.to_path_buf(),
                db_key,
                wrapping_key: wrapping,
                staging,
                scope: coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .expect("build snapshot");
        drop(lease);
        (receipt, recordings)
    }

    fn client(env: &Env) -> BackupClient {
        BackupClient::new(&env.base_url, &env.append)
    }

    fn wrapping_for(salt: u8) -> [u8; 32] {
        [salt ^ 0xFF; 32]
    }

    #[tokio::test]
    async fn push_list_pull_roundtrip_verifies_end_to_end() {
        let env = spawn_agent().await;
        let built = tempfile::tempdir().expect("built");
        let receipt = build_fixture_snapshot(built.path(), 0x11);

        let (pushed, _stats) = client(&env)
            .push_snapshot(
                &built.path().join(&receipt.snapshot_id),
                None,
                &wrapping_for(0x11),
            )
            .await
            .expect("push");
        assert_eq!(pushed.snapshot_id, receipt.snapshot_id);

        let listed = client(&env).list_snapshots().await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].snapshot_id, receipt.snapshot_id);

        let pulled_dir = tempfile::tempdir().expect("pulled");
        let local = client(&env)
            .pull_snapshot(None, pulled_dir.path(), &wrapping_for(0x11))
            .await
            .expect("pull");
        assert!(local.ends_with(&receipt.snapshot_id));
        // The pulled copy must pass full verification — this is the path
        // a clean-machine restore would use.
        assert!(verify_snapshot(&local, &wrapping_for(0x11)).is_ok());
    }

    /// Acceptance criterion 2, restated as code: a client holding ONLY
    /// the append token cannot delete or overwrite a committed snapshot,
    /// no matter what it sends.
    #[tokio::test]
    async fn append_only_holds_against_source_credential() {
        let env = spawn_agent().await;
        let c = client(&env);

        // Push two snapshots (same salt is fine — separate builds).
        let built = tempfile::tempdir().expect("built");
        let r1 = build_fixture_snapshot(built.path(), 0x22);
        c.push_snapshot(
            &built.path().join(&r1.snapshot_id),
            None,
            &wrapping_for(0x22),
        )
        .await
        .expect("push 1");

        let id = r1.snapshot_id.clone();

        // 1. Re-committing the EXACT same commit body (receipt + blob
        // list) is an idempotent retry: the target returns the EXISTING
        // durable result (200) — Stage05 B2a replaced the old blanket
        // 409 so a lost ACK can be retried bound to the exact
        // id/envelope. Committed bytes are never overwritten.
        let mut replay = serde_json::to_value(&r1).unwrap();
        let mut blobs: Vec<String> = std::fs::read_dir(built.path().join(&id).join("payload"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        blobs.sort();
        replay["blobs"] = serde_json::json!(blobs);
        let resp = reqwest::Client::new()
            .post(format!("{}/v1/snapshots/{id}/commit", env.base_url))
            .bearer_auth(&env.append)
            .json(&replay)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "exact re-commit is an idempotent retry");
        // A CONFLICTING re-commit (different receipt facts) → 409.
        let mut conflicting = replay.clone();
        conflicting["total_bytes"] = serde_json::json!(u64::MAX);
        let resp = reqwest::Client::new()
            .post(format!("{}/v1/snapshots/{id}/commit", env.base_url))
            .bearer_auth(&env.append)
            .json(&conflicting)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 409, "conflicting re-commit must conflict");
        // The stored receipt is unchanged by either attempt (read back
        // through the file route — the source never re-uploads).
        let resp = reqwest::Client::new()
            .get(format!(
                "{}/v1/snapshots/{id}/file?path=receipt.json",
                env.base_url
            ))
            .bearer_auth(&env.append)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        let stored: serde_json::Value =
            serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        assert_eq!(stored["total_bytes"], serde_json::json!(r1.total_bytes));

        // 2. Uploading a file into a committed snapshot → 409.
        let resp = reqwest::Client::new()
            .put(format!(
                "{}/v1/snapshots/{id}/file?path=payload/x.bin",
                env.base_url
            ))
            .bearer_auth(&env.append)
            .body(Vec::from(b"overwrite attempt".as_slice()))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            409,
            "write into committed snapshot must conflict"
        );

        // 3. No DELETE route exists at all.
        for path in [
            format!("/v1/snapshots/{id}"),
            format!("/v1/snapshots/{id}/file?path=payload/f000000.bin"),
            "/v1/snapshots".to_string(),
        ] {
            let resp = reqwest::Client::new()
                .delete(format!("{}{path}", env.base_url))
                .bearer_auth(&env.append)
                .send()
                .await
                .unwrap();
            assert!(
                resp.status() == 404 || resp.status() == 405,
                "DELETE {path} must not exist, got {}",
                resp.status()
            );
        }

        // 4. Pruning with the append token → 403, snapshot survives.
        let resp = reqwest::Client::new()
            .post(format!("{}/v1/admin/prune?keep=0", env.base_url))
            .bearer_auth(&env.append)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "append token must not reach prune");
        let listed = c.list_snapshots().await.expect("list");
        assert_eq!(listed.len(), 1, "snapshot must still exist");

        // 5. Bad token → 401.
        let resp = reqwest::Client::new()
            .get(format!("{}/v1/snapshots", env.base_url))
            .bearer_auth("wrong-token")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
    }

    /// The admin token (target-side only) CAN prune — retention is the
    /// one sanctioned deletion path, keeping the newest N.
    #[tokio::test]
    async fn admin_prune_keeps_newest_snapshots() {
        let env = spawn_agent().await;
        let c = client(&env);
        let built = tempfile::tempdir().expect("built");
        let r1 = build_fixture_snapshot(built.path(), 0x33);
        c.push_snapshot(
            &built.path().join(&r1.snapshot_id),
            None,
            &wrapping_for(0x33),
        )
        .await
        .unwrap();
        // Second snapshot with a distinct id (new timestamp/rand suffix).
        let r2 = build_fixture_snapshot(built.path(), 0x33);
        c.push_snapshot(
            &built.path().join(&r2.snapshot_id),
            None,
            &wrapping_for(0x33),
        )
        .await
        .unwrap();
        assert_eq!(c.list_snapshots().await.unwrap().len(), 2);

        let resp = reqwest::Client::new()
            .post(format!("{}/v1/admin/prune?keep=1", env.base_url))
            .bearer_auth(&env.admin)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let listed = c.list_snapshots().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].snapshot_id, r2.snapshot_id, "newest survives");
    }

    /// Finding 2 (bounded growth): uploads past the byte cap are rejected
    /// with 507 while already-committed snapshots survive.
    #[tokio::test]
    async fn quota_rejects_uploads_over_byte_cap() {
        let env = spawn_agent_with(1024 * 1024, agent::DEFAULT_MAX_SNAPSHOTS, None).await;
        let c = client(&env);

        // A normal (small) fixture snapshot fits under the 1 MiB cap.
        let built = tempfile::tempdir().expect("built");
        let r1 = build_fixture_snapshot(built.path(), 0x44);
        c.push_snapshot(
            &built.path().join(&r1.snapshot_id),
            None,
            &wrapping_for(0x44),
        )
        .await
        .expect("first push fits");
        assert_eq!(c.list_snapshots().await.unwrap().len(), 1);

        // A 2 MiB upload must be rejected at PUT time (507), even though
        // it never commits — an attacker must not fill the disk with
        // in-flight garbage either.
        let resp = reqwest::Client::new()
            .put(format!(
                "{}/v1/snapshots/snap-flood-0001/file?path=payload/f000000.bin",
                env.base_url
            ))
            .bearer_auth(&env.append)
            .body(vec![0u8; 2 * 1024 * 1024])
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 507, "over-cap upload rejected");

        // The committed snapshot is untouched.
        let listed = c.list_snapshots().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].snapshot_id, r1.snapshot_id);
    }

    /// Finding 2: the (N+1)-th COMMIT is rejected when the snapshot-count
    /// cap is reached; existing history survives.
    #[tokio::test]
    async fn quota_rejects_commit_over_count_cap() {
        let env = spawn_agent_with(agent::DEFAULT_MAX_BYTES, 1, None).await;
        let c = client(&env);
        let built = tempfile::tempdir().expect("built");
        let r1 = build_fixture_snapshot(built.path(), 0x55);
        c.push_snapshot(
            &built.path().join(&r1.snapshot_id),
            None,
            &wrapping_for(0x55),
        )
        .await
        .expect("first push commits");

        // Second snapshot: uploads fine, commit must fail with 507.
        let r2 = build_fixture_snapshot(built.path(), 0x55);
        let err = c
            .push_snapshot(
                &built.path().join(&r2.snapshot_id),
                None,
                &wrapping_for(0x55),
            )
            .await
            .expect_err("count cap must reject the second commit");
        assert!(
            err.to_string().contains("507"),
            "expected 507 in error, got: {err}"
        );
        assert_eq!(c.list_snapshots().await.unwrap().len(), 1);
    }

    /// Finding 3a: the target validates the receipt envelope (file count
    /// + byte total) against the files it ACTUALLY received — a truncated
    /// or corrupt push, or a lying receipt, commits to nothing.
    #[tokio::test]
    async fn commit_rejects_receipt_not_matching_uploaded_files() {
        let env = spawn_agent().await;
        let built = tempfile::tempdir().expect("built");
        let receipt = build_fixture_snapshot(built.path(), 0x66);
        let dir = built.path().join(&receipt.snapshot_id);
        let http = reqwest::Client::new();

        // Upload only SOME of the real files (the fixture has more)…
        let first_payload = {
            let mut names: Vec<String> = std::fs::read_dir(dir.join("payload"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names[0].clone()
        };
        for rel in ["manifest.json.enc", &format!("payload/{first_payload}")] {
            let bytes = std::fs::read(dir.join(rel)).expect("file");
            let resp = http
                .put(format!(
                    "{}/v1/snapshots/{}/file?path={rel}",
                    env.base_url, receipt.snapshot_id
                ))
                .bearer_auth(&env.append)
                .body(bytes)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 201, "upload {rel}");
        }
        // …so the HONEST receipt must be rejected: its totals describe
        // files the target never received (count/bytes mismatch).
        let resp = http
            .post(format!(
                "{}/v1/snapshots/{}/commit",
                env.base_url, receipt.snapshot_id
            ))
            .bearer_auth(&env.append)
            .json(&receipt)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            400,
            "under-uploaded payload must not commit: {}",
            resp.text().await.unwrap_or_default()
        );

        // A doctored receipt (inflated byte total) is rejected too.
        let mut lying = receipt.clone();
        lying.total_bytes += 1;
        let resp = http
            .post(format!(
                "{}/v1/snapshots/{}/commit",
                env.base_url, receipt.snapshot_id
            ))
            .bearer_auth(&env.append)
            .json(&lying)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400, "lying receipt rejected");

        // Nothing committed; the target stays clean for a retry.
        assert!(client(&env).list_snapshots().await.unwrap().is_empty());
    }
    /// Per-snapshot locking smoke test (review round 2): many concurrent
    /// PUTs to the same snapshot + a racing commit must either all land
    /// before the freeze or be rejected — the committed tree can never
    /// contain bytes that bypassed the envelope check.
    #[tokio::test]
    async fn concurrent_puts_and_commit_are_serialized() {
        let env = spawn_agent().await;
        let built = tempfile::tempdir().expect("built");
        let receipt = build_fixture_snapshot(built.path(), 0x97);
        let dir = built.path().join(&receipt.snapshot_id);

        // Upload the CAS pieces concurrently: the manifest via the
        // per-snapshot file route, every payload file as a blob (payload
        // files are hash-named in v3, so the name IS the blob key).
        let http = reqwest::Client::new();
        let mut handles = Vec::new();
        let mut blob_hashes = Vec::new();
        for name in std::fs::read_dir(dir.join("payload"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        {
            blob_hashes.push(name.clone());
            let url = format!("{}/v1/blobs/{name}", env.base_url);
            let token = env.append.clone();
            let bytes = std::fs::read(dir.join("payload").join(&name)).unwrap();
            handles.push(tokio::spawn(async move {
                reqwest::Client::new()
                    .put(&url)
                    .bearer_auth(&token)
                    .body(bytes)
                    .send()
                    .await
                    .unwrap()
                    .status()
            }));
        }
        {
            let url = format!(
                "{}/v1/snapshots/{}/file?path=manifest.json.enc",
                env.base_url, receipt.snapshot_id
            );
            let token = env.append.clone();
            let bytes = std::fs::read(dir.join("manifest.json.enc")).unwrap();
            handles.push(tokio::spawn(async move {
                reqwest::Client::new()
                    .put(&url)
                    .bearer_auth(&token)
                    .body(bytes)
                    .send()
                    .await
                    .unwrap()
                    .status()
            }));
        }
        for h in handles {
            assert_eq!(h.await.unwrap(), 201, "every upload lands");
        }

        // Commit after the storm: CAS envelope must be complete.
        let mut body = serde_json::to_value(&receipt).unwrap();
        blob_hashes.sort();
        body["blobs"] = serde_json::json!(blob_hashes);
        let resp = http
            .post(format!(
                "{}/v1/snapshots/{}/commit",
                env.base_url, receipt.snapshot_id
            ))
            .bearer_auth(&env.append)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 201, "commit succeeds after concurrent puts");

        // And the committed snapshot pulls + verifies end-to-end.
        let pulled = tempfile::tempdir().expect("pulled");
        let local = client(&env)
            .pull_snapshot(None, pulled.path(), &wrapping_for(0x97))
            .await
            .expect("pull verifies");
        assert!(local.ends_with(&receipt.snapshot_id));
    }
    /// Stage05 B2a: the historical KEEP_N auto-prune-on-commit is
    /// REMOVED. Without a qualification config the agent runs in
    /// explicit conservative mode (protocol 0) and NEVER prunes —
    /// a new binary must not retain old prune-on-commit behavior merely
    /// because KEEP_N is configured. Pruning authority belongs to the
    /// qualified anchor protocol / admin prune (covered by the
    /// qualified_transport_tests I-matrix).
    #[tokio::test]
    async fn conservative_mode_never_auto_prunes_without_qualification() {
        let env = spawn_agent_with(
            agent::DEFAULT_MAX_BYTES,
            agent::DEFAULT_MAX_SNAPSHOTS,
            Some(2),
        )
        .await;
        let c = client(&env);
        let built = tempfile::tempdir().expect("built");

        for salt in [0xA1u8, 0xA2, 0xA3] {
            let r = build_fixture_snapshot(built.path(), salt);
            c.push_snapshot(
                &built.path().join(&r.snapshot_id),
                None,
                &wrapping_for(salt),
            )
            .await
            .expect("push");
        }
        // KEEP_N=2 is configured but NO qualification exists: all three
        // commits must survive — nothing was ever qualified, so nothing
        // may be ranked or evicted.
        let listed = c.list_snapshots().await.unwrap();
        assert_eq!(listed.len(), 3, "conservative mode never auto-prunes");
        // Capability discovery confirms protocol 0 conservative mode.
        let caps: serde_json::Value = reqwest::Client::new()
            .get(format!("{}/v1/retention/capabilities", env.base_url))
            .bearer_auth(&env.append)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(caps["protocol_version"], 0);
        assert_eq!(caps["mode"], "CONSERVATIVE_NO_PRUNE");
    }

    // ── content-addressed blob store (CAS / snapshot format v3) ──────────

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(bytes);
        hex::encode(h.finalize())
    }

    async fn put_blob(env: &Env, hash: &str, body: Vec<u8>) -> reqwest::StatusCode {
        reqwest::Client::new()
            .put(format!("{}/v1/blobs/{hash}", env.base_url))
            .bearer_auth(&env.append)
            .body(body)
            .send()
            .await
            .unwrap()
            .status()
    }

    async fn head_blob(env: &Env, hash: &str) -> reqwest::StatusCode {
        reqwest::Client::new()
            .head(format!("{}/v1/blobs/{hash}", env.base_url))
            .bearer_auth(&env.append)
            .send()
            .await
            .unwrap()
            .status()
    }

    fn blob_on_disk(env: &Env, hash: &str) -> bool {
        env._root
            .path()
            .join(agent::BLOBS_DIR)
            .join(&hash[..2])
            .join(hash)
            .is_file()
    }

    /// A fabricated v3 receipt for CAS commit tests — the agent validates
    /// id match + caps only (it is key-free by design).
    fn cas_receipt(id: &str, blobs: &[String]) -> serde_json::Value {
        serde_json::json!({
            "snapshot_id": id,
            "version": 3,
            "created_at": chrono::Utc::now().to_rfc3339(),
            "file_count": blobs.len() as u64,
            "total_bytes": 42u64 * blobs.len() as u64,
            "recording_count": 0u64,
            "hmac_tag": "00".repeat(32),
            "blobs": blobs,
        })
    }

    async fn put_manifest_file(env: &Env, id: &str) {
        let status = reqwest::Client::new()
            .put(format!(
                "{}/v1/snapshots/{id}/file?path=manifest.json.enc",
                env.base_url
            ))
            .bearer_auth(&env.append)
            .body(b"opaque-encrypted-manifest-bytes".to_vec())
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 201, "manifest upload");
    }

    async fn commit_cas(env: &Env, body: &serde_json::Value) -> reqwest::StatusCode {
        reqwest::Client::new()
            .post(format!(
                "{}/v1/snapshots/{}/commit",
                env.base_url,
                body["snapshot_id"].as_str().unwrap()
            ))
            .bearer_auth(&env.append)
            .json(body)
            .send()
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn blob_put_head_get_roundtrip_is_write_once() {
        let env = spawn_agent().await;
        let content = b"ciphertext-bytes-of-a-recording".to_vec();
        let hash = sha256_hex(&content);

        // Unknown before upload.
        assert_eq!(head_blob(&env, &hash).await, 404);
        // Upload: streamed, hash-validated, created.
        assert_eq!(put_blob(&env, &hash, content.clone()).await, 201);
        assert_eq!(head_blob(&env, &hash).await, 204);
        // Write-once: the same blob PUTs as a no-op (200), never a rewrite.
        assert_eq!(put_blob(&env, &hash, content.clone()).await, 200);
        // "Overwriting" an existing blob with DIFFERENT bytes is a no-op
        // too — the stored bytes win, the body is never even hashed.
        assert_eq!(
            put_blob(&env, &hash, b"tampered-different-bytes".to_vec()).await,
            200,
            "existing blob is never rewritten"
        );
        // The anti-poisoning guard applies to NEW keys: bytes that don't
        // hash to the claimed key are rejected and nothing is stored.
        let fresh = sha256_hex(b"a-fresh-blob-key");
        assert_eq!(
            put_blob(&env, &fresh, b"bytes-that-do-not-match".to_vec()).await,
            400,
            "hash mismatch must be rejected for a new blob"
        );
        assert!(!blob_on_disk(&env, &fresh), "rejected blob leaves no file");
        // GET returns exactly the stored bytes.
        let bytes = reqwest::Client::new()
            .get(format!("{}/v1/blobs/{hash}", env.base_url))
            .bearer_auth(&env.append)
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(&bytes[..], &content[..]);
        // A malformed key is rejected outright.
        assert_eq!(put_blob(&env, "not-a-hash", content.clone()).await, 400);
    }

    #[tokio::test]
    async fn cas_commit_requires_every_referenced_blob() {
        let env = spawn_agent().await;
        let content = b"some-blob".to_vec();
        let present = sha256_hex(&content);
        let missing = sha256_hex(b"never-uploaded");
        assert_eq!(put_blob(&env, &present, content).await, 201);
        put_manifest_file(&env, "snap-cas-1").await;

        // A referenced-but-absent blob fails the commit; nothing lands.
        let body = cas_receipt("snap-cas-1", &[present.clone(), missing.clone()]);
        assert_eq!(commit_cas(&env, &body).await, 400);
        assert!(!env._root.path().join("snap-cas-1/.committed").exists());

        // With every blob present the commit succeeds and lays down the
        // plaintext reference index.
        let body = cas_receipt("snap-cas-1", std::slice::from_ref(&present));
        assert_eq!(commit_cas(&env, &body).await, 201);
        let idx: Vec<String> = serde_json::from_str(
            &std::fs::read_to_string(
                env._root
                    .path()
                    .join("snap-cas-1")
                    .join(agent::BLOBS_IDX_FILE),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(idx, vec![present]);
    }

    #[tokio::test]
    async fn blob_gc_keeps_referenced_blobs_and_removes_orphans() {
        // Two CAS snapshots sharing one blob; prune to the newest — the
        // shared blob survives (still referenced), the oldest snapshot's
        // private blob is garbage-collected.
        let env = spawn_agent().await;
        let shared = sha256_hex(b"shared-blob");
        let old_private = sha256_hex(b"old-private-blob");
        let new_private = sha256_hex(b"new-private-blob");
        for (hash, body) in [
            (&shared, b"shared-blob".to_vec()),
            (&old_private, b"old-private-blob".to_vec()),
            (&new_private, b"new-private-blob".to_vec()),
        ] {
            assert_eq!(put_blob(&env, hash, body).await, 201);
        }

        put_manifest_file(&env, "snap-old").await;
        let old_receipt = cas_receipt("snap-old", &[shared.clone(), old_private.clone()]);
        assert_eq!(commit_cas(&env, &old_receipt).await, 201);
        // Age the first snapshot so prune's newest-first ordering is
        // unambiguous even within the same second.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        put_manifest_file(&env, "snap-new").await;
        let new_receipt = cas_receipt("snap-new", &[shared.clone(), new_private.clone()]);
        assert_eq!(commit_cas(&env, &new_receipt).await, 201);

        // Age the to-be-orphaned blob past the GC grace window (fresh
        // orphans are in-flight-push protection).
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            let p = env
                ._root
                .path()
                .join(agent::BLOBS_DIR)
                .join(&old_private[..2])
                .join(&old_private);
            #[cfg(unix)]
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            let f = std::fs::File::open(&p).unwrap();
            f.set_modified(
                std::time::SystemTime::now()
                    - agent::BLOB_GC_GRACE
                    - std::time::Duration::from_secs(60),
            )
            .unwrap();
        }

        // Admin prune to the newest 1 → oldest snapshot + its (aged)
        // orphan blob go; the shared blob stays.
        let status = reqwest::Client::new()
            .post(format!("{}/v1/admin/prune?keep=1", env.base_url))
            .bearer_auth(&env.admin)
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(status, 200);
        assert!(
            !env._root.path().join("snap-old").exists(),
            "old snapshot pruned"
        );
        assert!(blob_on_disk(&env, &shared), "shared blob survives GC");
        assert!(
            !blob_on_disk(&env, &old_private),
            "orphaned blob removed by GC"
        );
        assert!(blob_on_disk(&env, &new_private));
    }

    /// Acceptance criterion 2: a second backup with no new recordings
    /// re-uploads ZERO recording blobs — every recording HEAD says
    /// present; only the always-new DB + wrapped-key blobs transfer.
    #[tokio::test]
    async fn second_cas_push_uploads_no_recording_blobs() {
        let env = spawn_agent().await;
        let c = client(&env);
        let built = tempfile::tempdir().expect("built");

        let (r1, recordings) =
            build_fixture_snapshot_staged(built.path(), 0xB1, snapshot::StagingMode::Stream, None);
        let (s1, stats1) = c
            .push_snapshot(
                &built.path().join(&r1.snapshot_id),
                Some(&recordings),
                &wrapping_for(0xB1),
            )
            .await
            .expect("push 1");
        assert_eq!(s1.snapshot_id, r1.snapshot_id);
        // First push carries everything: recording blob + DB + wrapped key.
        assert_eq!(stats1.uploaded, 3, "initial full: all blobs new");
        assert_eq!(stats1.skipped, 0);

        // Same sources, second build: the recording blob is byte-identical
        // (immutable ciphertext) so its hash — and the HEAD — match.
        let (r2, _) = build_fixture_snapshot_staged(
            built.path(),
            0xB1,
            snapshot::StagingMode::Stream,
            Some(&recordings),
        );
        let (_, stats2) = c
            .push_snapshot(
                &built.path().join(&r2.snapshot_id),
                Some(&recordings),
                &wrapping_for(0xB1),
            )
            .await
            .expect("push 2");
        assert_eq!(
            stats2.skipped, 1,
            "the recording blob is already on the target"
        );
        assert_eq!(
            stats2.uploaded, 2,
            "only the always-new DB + wrapped-key blobs transfer"
        );

        // And the pulled copy verifies end-to-end (R5).
        let pulled = tempfile::tempdir().expect("pulled");
        let local = c
            .pull_snapshot(Some(&r2.snapshot_id), pulled.path(), &wrapping_for(0xB1))
            .await
            .expect("pull verifies");
        assert!(local.ends_with(&r2.snapshot_id));
    }

    /// Acceptance criterion 3: one new recording → exactly that
    /// recording's blob uploads, plus the always-new small blobs.
    #[tokio::test]
    async fn cas_push_with_one_new_recording_uploads_only_its_blob() {
        let env = spawn_agent().await;
        let c = client(&env);
        let built = tempfile::tempdir().expect("built");

        let (r1, recordings) =
            build_fixture_snapshot_staged(built.path(), 0xB2, snapshot::StagingMode::Stream, None);
        c.push_snapshot(
            &built.path().join(&r1.snapshot_id),
            Some(&recordings),
            &wrapping_for(0xB2),
        )
        .await
        .expect("push 1");

        // A new recording lands between backups.
        let wav_key = medical_security::file_crypto::derive_file_key(&[0xB2u8; 32]);
        let blob = medical_security::file_crypto::encrypt_bytes_with_key(
            &wav_key,
            b"RIFF a brand new patient recording",
        )
        .unwrap();
        std::fs::write(recordings.join("r1.enc"), blob).unwrap();

        let (r2, _) = build_fixture_snapshot_staged(
            built.path(),
            0xB2,
            snapshot::StagingMode::Stream,
            Some(&recordings),
        );
        let (_, stats2) = c
            .push_snapshot(
                &built.path().join(&r2.snapshot_id),
                Some(&recordings),
                &wrapping_for(0xB2),
            )
            .await
            .expect("push 2");
        // New: the new recording + fresh DB + fresh wrapped key.
        assert_eq!(stats2.uploaded, 3, "one new recording blob + DB + key");
        // Old recording: skipped.
        assert_eq!(stats2.skipped, 1);
    }

    /// Regression: legacy v2 snapshots must still pull — including a
    /// snapshot whose two recordings are byte-identical under DIFFERENT
    /// opaque names. The sha-keyed dedup used to skip the second entry's
    /// fetch, making every pull of such a snapshot fail.
    #[tokio::test]
    async fn legacy_v2_snapshot_with_identical_files_pulls_and_restores() {
        let env = spawn_agent().await;
        let c = client(&env);
        let built = tempfile::tempdir().expect("built");

        let receipt =
            snapshot::tests::build_v2_layout_snapshot(built.path(), [0xD1u8; 32], [0xD2u8; 32]);
        let (pushed, stats) = c
            .push_snapshot(
                &built.path().join(&receipt.snapshot_id),
                None,
                &[0xD2u8; 32],
            )
            .await
            .expect("legacy push");
        assert_eq!(pushed.version, 2);
        assert_eq!(stats.uploaded, 4, "db + two recording copies + wrapped key");

        // THE regression: pull must fetch EVERY opaque file, not dedup by
        // content hash.
        let pulled = tempfile::tempdir().expect("pulled");
        let local = c
            .pull_snapshot(Some(&receipt.snapshot_id), pulled.path(), &[0xD2u8; 32])
            .await
            .expect("v2 pull with identical-byte entries");
        assert!(local.ends_with(&receipt.snapshot_id));

        // And it restores both recording paths.
        let restore_dest = tempfile::tempdir().expect("restore");
        let _restore_lease = medical_db::ownership::try_acquire_exclusive(
            restore_dest.path(),
            medical_db::ownership::LeaseMode::ExclusiveMaintenance,
        )
        .expect("restore dest lease");
        let report = snapshot::restore_snapshot(
            &local,
            &[0xD2u8; 32],
            restore_dest.path(),
            snapshot::KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("v2 restore");
        assert_eq!(report.recording_files, 2);
    }

    /// Stage03 B1b1 intermediate contract (G9): the v4 job REFUSES an
    /// Agent target BEFORE any upload/commit — the trusted verifier
    /// capability protocol (B2) is not implemented, and no snapshot may
    /// reach the target from the job until it is. The legacy transport
    /// itself remains covered by the push/pull tests above (labelled
    /// legacy-unqualified for qualification purposes).
    #[tokio::test]
    async fn job_with_agent_target_without_expectations_refuses_before_upload() {
        use job::{BackupTarget, JobConfig};

        let env = spawn_agent().await;
        let data = tempfile::tempdir().expect("data");
        let db_key = [0xC4u8; 32];
        let wrapping = [0xC5u8; 32];

        // Fixture DB + one encrypted recording (mirrors job.rs's fixture).
        let db_path = data.path().join("medical.db");
        {
            let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
            let conn = database.conn().unwrap();
            medical_db::recordings::RecordingsRepo::insert(
                &conn,
                &Recording::new(
                    "a.enc".to_string(),
                    data.path().join("recordings").join("a.enc"),
                ),
            )
            .unwrap();
        }
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        std::fs::write(
            recordings.join("a.enc"),
            medical_security::file_crypto::encrypt_bytes_with_key(&wav_key, b"RIFF audio").unwrap(),
        )
        .unwrap();

        let cfg = JobConfig {
            data_dir: data.path().to_path_buf(),
            db_path: db_path.clone(),
            recordings_dir: recordings.clone(),
            keystore_path: None,
            target: Some(BackupTarget::Agent {
                url: env.base_url.clone(),
                token: env.append.clone(),
            }),
            keep_local: 1,
            staging_root: None,
            source_expectation: None,
            transport_loopback_test: false,
        };
        let lease =
            medical_db::ownership::try_acquire_shared(data.path()).expect("test source lease");
        let outcome = tokio::task::spawn_blocking(move || {
            job::run_backup_job(&cfg, db_key, wrapping, &lease)
        })
        .await
        .expect("job task");

        assert!(
            !outcome.success(),
            "the agent job must refuse without imported source expectations"
        );
        let failure = outcome.status.failure.expect("failure line");
        assert!(
            failure.contains("requires imported source qualification expectations")
                && failure.contains("before any upload"),
            "the refusal must be explicit and actionable (Stage07 B2b2 contract): {failure}"
        );
        // NOTHING reached the target — refusal happened pre-upload.
        assert!(
            client(&env).list_snapshots().await.unwrap().is_empty(),
            "no snapshot may be uploaded by a refused v4 agent job"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────
// Stage05 B2a qualified-transport tests (real checked router + real HTTP
// loopback client, synthetic encrypted fixtures only).
// ─────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod qualified_transport_tests {
    use super::*;
    use agent::{AgentConfig, router};
    use client::{BackupClient, ClientRole, RemoteRetentionClient};
    use medical_core::types::recording::Recording;
    use medical_db::audio_artifacts::{
        AudioArtifactsRepo, AudioObligation as Obl, AudioPlacement as Pl, EvidenceCategory as Ev,
        VerifiedAeadEvidence,
    };
    use medical_db::recordings::RecordingsRepo;
    use remote_retention::HexDigest64;
    use remote_retention::{
        AgentQualificationConfig, CHECK_POLICY_VERSION, ChallengeRequest, PROTOCOL_VERSION,
        QualificationContext, QualifyRequest, REMOTE_STATE_FILE,
    };
    use sha2::Digest;
    use snapshot::{BuildOptions, SnapshotReceipt, build_snapshot, restore_snapshot};
    use std::path::Path;
    use uuid::Uuid;

    const WRAPPING: [u8; 32] = [0xB7u8; 32];

    /// Synthetic v4-qualifying source: an encrypted SQLCipher DB plus
    /// >= 2 AEAD-finalized audio recordings (KNOWN PLAINTEXTS).
    struct Source {
        data: tempfile::TempDir,
        db_path: std::path::PathBuf,
        recordings: std::path::PathBuf,
        db_key: [u8; 32],
        plaintexts: Vec<&'static str>,
    }

    impl Source {
        /// The KNOWN PLAINTEXTS embedded in the source audio — the I1
        /// drill contract requires >= 2 AEAD-finalized recordings whose
        /// plaintext a restored copy must reproduce.
        fn known_plaintexts(&self) -> &[&'static str] {
            &self.plaintexts
        }
    }

    fn qualified_source(n_audio: usize) -> Source {
        let data = tempfile::tempdir().expect("data");
        let db_key = [0x5Au8; 32];
        let db_path = data.path().join("medical.db");
        let recordings = data.path().join("recordings");
        std::fs::create_dir_all(&recordings).unwrap();
        let wav_key = medical_security::file_crypto::derive_file_key(&db_key);
        let database = medical_db::Database::open(&db_path, Some(db_key)).unwrap();
        let plaintexts: Vec<&'static str> = (0..n_audio)
            .map(|i| {
                Box::leak(
                    format!("RIFF synthetic patient audio {i} — KNOWN PLAINTEXT",).into_boxed_str(),
                ) as &'static str
            })
            .collect();
        {
            let conn = database.conn().unwrap();
            for (i, plain) in plaintexts.iter().enumerate() {
                let name = format!("final{i}.enc");
                let blob = medical_security::file_crypto::encrypt_bytes_with_key(
                    &wav_key,
                    plain.as_bytes(),
                )
                .unwrap();
                std::fs::write(recordings.join(&name), &blob).unwrap();
                let rec = Recording::new("{}".to_string(), recordings.join(&name));
                RecordingsRepo::insert(&conn, &rec).unwrap();
                let res = AudioArtifactsRepo::reserve(
                    &conn,
                    &rec.id,
                    Obl::Required,
                    Pl::RequiredHere,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                let binding_gen = AudioArtifactsRepo::publish_binding(
                    &conn,
                    &rec.id,
                    &recordings.join(&name),
                    Some(blob.len() as u64),
                    &res.generation,
                    Ev::LocalCapture,
                    None,
                )
                .unwrap();
                AudioArtifactsRepo::finalize(
                    &conn,
                    &rec.id,
                    &binding_gen,
                    &VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&blob),
                    Ev::LocalCapture,
                )
                .unwrap();
            }
        }
        drop(database);
        Source {
            data,
            db_path,
            recordings,
            db_key,
            plaintexts,
        }
    }

    fn v4_opts(src: &Source, dest: &Path) -> BuildOptions {
        BuildOptions {
            db_path: src.db_path.clone(),
            recordings_dir: src.recordings.clone(),
            keystore_path: None,
            dest_dir: dest.to_path_buf(),
            db_key: src.db_key,
            wrapping_key: WRAPPING,
            staging: snapshot::StagingMode::PrivateCopy,
            scope: coverage::BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        }
    }

    /// Build one v4 snapshot into `dest`; returns its receipt. The
    /// PrivateCopy build makes the snapshot independent of the live
    /// source (dropping the source afterwards proves it).
    fn build_v4(src: &Source, dest: &Path) -> SnapshotReceipt {
        std::fs::create_dir_all(dest).unwrap();
        let lease = medical_db::ownership::try_acquire_shared(src.data.path()).unwrap();
        let receipt = build_snapshot(&v4_opts(src, dest), &lease).expect("v4 build");
        drop(lease);
        receipt
    }

    fn config_fixture() -> AgentQualificationConfig {
        AgentQualificationConfig {
            version: 1,
            target_id: "0f0e0d0c-0b0a-4901-8201-030405060708".to_string(),
            recovery_domain: retention::recovery_domain(&WRAPPING),
            key_epoch: 1,
            state_key: [0x33; 32],
            verifier_id: "1f0e0d0c-0b0a-4901-8201-030405060709".to_string(),
            verifier_epoch: 1,
            verifier_token: format!("verifier-{}", Uuid::new_v4()),
            allowed_scopes: vec!["DEVICE".to_string(), "LIBRARY".to_string()],
        }
    }

    fn context_for(cfg: &AgentQualificationConfig) -> QualificationContext {
        QualificationContext {
            protocol_version: PROTOCOL_VERSION,
            target_id: cfg.target_id.clone(),
            recovery_domain: cfg.recovery_domain.clone(),
            key_epoch: cfg.key_epoch,
        }
    }

    struct Env {
        base_url: String,
        append: String,
        admin: String,
        verifier: String,
        cfg: AgentQualificationConfig,
        root: std::path::PathBuf,
        root_keep: Option<tempfile::TempDir>,
        handle: Option<tokio::task::JoinHandle<Result<(), std::io::Error>>>,
    }

    impl Env {
        /// Abort the serve task and WAIT for the lifetime root owner to
        /// be released (a deterministic "process restart" for reopen
        /// tests).
        async fn shutdown(&mut self) {
            if let Some(h) = self.handle.take() {
                h.abort();
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), h).await;
            }
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            // Drop cannot await; abort the serve task and synchronously wait
            // (bounded) for the abort to land so the lifetime root owner lock
            // is released before any same-test reopen.
            if let Some(h) = self.handle.take() {
                h.abort();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while !h.is_finished() && std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    async fn spawn_qualified(
        keep_n: Option<usize>,
        cfg: AgentQualificationConfig,
        root: tempfile::TempDir,
    ) -> Env {
        std::fs::create_dir_all(root.path()).unwrap();
        let append = format!("append-{}", Uuid::new_v4());
        let admin = format!("admin-{}", Uuid::new_v4());
        let verifier = cfg.verifier_token.clone();
        let app = router(AgentConfig {
            root: root.path().to_path_buf(),
            append_token: append.clone(),
            admin_token: admin.clone(),
            max_bytes: agent::DEFAULT_MAX_BYTES,
            max_snapshots: agent::DEFAULT_MAX_SNAPSHOTS,
            keep_n,
            qualification: Some(cfg.clone()),
        })
        .expect("qualified router builds");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, app).await });
        Env {
            base_url: format!("http://{addr}"),
            append,
            admin,
            verifier,
            cfg,
            root: root.path().to_path_buf(),
            root_keep: Some(root),
            handle: Some(handle),
        }
    }

    async fn spawn_qualified_default(keep_n: Option<usize>) -> Env {
        spawn_qualified(keep_n, config_fixture(), tempfile::tempdir().unwrap()).await
    }

    fn append_client(env: &Env) -> BackupClient {
        // B2b1: qualified pushes now require a checked constructor; the
        // explicit loopback test seam is the in-test stand-in for the
        // production HTTPS constructor.
        BackupClient::qualified_loopback_test(&env.base_url, &env.append).unwrap()
    }

    fn verifier_client(env: &Env) -> RemoteRetentionClient {
        RemoteRetentionClient::loopback_test(&env.base_url, &env.verifier, ClientRole::Verifier)
            .unwrap()
    }

    /// Push a built v4 snapshot under the qualified protocol; returns
    /// (receipt, commit record, local snapshot dir).
    async fn push_qualified(
        env: &Env,
        receipt: &SnapshotReceipt,
        built_root: &Path,
    ) -> remote_retention::QualifiedCommitReceipt {
        let dir = built_root.join(&receipt.snapshot_id);
        let (_r, _s, commit) = append_client(env)
            .push_snapshot_qualified(&dir, None, &WRAPPING, &context_for(&env.cfg))
            .await
            .expect("qualified push");
        assert_eq!(
            commit.status,
            remote_retention::STATUS_TRANSPORT_COMMITTED_UNQUALIFIED
        );
        commit
    }

    fn challenge_req(
        env: &Env,
        commit: &remote_retention::QualifiedCommitReceipt,
        scope: &str,
    ) -> ChallengeRequest {
        ChallengeRequest {
            protocol_version: PROTOCOL_VERSION,
            target_id: env.cfg.target_id.clone(),
            recovery_domain: env.cfg.recovery_domain.clone(),
            key_epoch: env.cfg.key_epoch,
            snapshot_id: commit.snapshot_id.clone(),
            envelope_sha256: HexDigest64(commit.envelope_sha256.clone()),
            scope: scope.to_string(),
            expected_anchor_generation: 0,
        }
    }

    fn challenge_req_gen(
        env: &Env,
        commit: &remote_retention::QualifiedCommitReceipt,
        scope: &str,
        current_gen: u64,
    ) -> ChallengeRequest {
        ChallengeRequest {
            protocol_version: PROTOCOL_VERSION,
            target_id: env.cfg.target_id.clone(),
            recovery_domain: env.cfg.recovery_domain.clone(),
            key_epoch: env.cfg.key_epoch,
            snapshot_id: commit.snapshot_id.clone(),
            envelope_sha256: HexDigest64(commit.envelope_sha256.clone()),
            scope: scope.to_string(),
            expected_anchor_generation: current_gen,
        }
    }

    fn qualify_req(
        env: &Env,
        commit: &remote_retention::QualifiedCommitReceipt,
        challenge_id: &str,
        scope: &str,
        coverage: &coverage::CoverageSummary,
        expected_gen: u64,
    ) -> QualifyRequest {
        QualifyRequest {
            challenge_id: challenge_id.to_string(),
            protocol_version: PROTOCOL_VERSION,
            target_id: env.cfg.target_id.clone(),
            recovery_domain: env.cfg.recovery_domain.clone(),
            key_epoch: env.cfg.key_epoch,
            verifier_epoch: env.cfg.verifier_epoch,
            snapshot_id: commit.snapshot_id.clone(),
            envelope_sha256: HexDigest64(commit.envelope_sha256.clone()),
            scope: scope.to_string(),
            expected_anchor_generation: expected_gen,
            commit_sequence: commit.commit_sequence,
            check_policy_version: CHECK_POLICY_VERSION,
            // B2a transport fixture: SYNTHETIC evidence digest, explicitly
            // attributed — B2b's protected verifier must attach the real
            // drill evidence digest.
            evidence_sha256: HexDigest64(format!("{:0>64}", "e1")),
            coverage: coverage.clone(),
        }
    }

    async fn qualify_ok(
        env: &Env,
        receipt: &SnapshotReceipt,
        commit: &remote_retention::QualifiedCommitReceipt,
        expected_gen: u64,
    ) -> remote_retention::QualifyAck {
        let ch = verifier_client(env)
            .create_challenge(&challenge_req_gen(env, commit, "DEVICE", expected_gen))
            .await
            .expect("challenge");
        let cov = receipt
            .coverage_summary
            .clone()
            .expect("v4 coverage summary");
        verifier_client(env)
            .qualify(&qualify_req(
                env,
                commit,
                &ch.challenge_id,
                "DEVICE",
                &cov,
                expected_gen,
            ))
            .await
            .expect("qualify")
    }

    // ── I1 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn i1_trusted_state_machine_positive_flow() {
        let mut env = spawn_qualified_default(Some(1)).await;
        let src = qualified_source(2);
        // I1 contract: the synthetic source carries an encrypted DB plus
        // >= 2 AEAD-finalized audio recordings with KNOWN PLAINTEXTS the
        // target-side pull + exhaustive drill must reproduce.
        assert!(src.known_plaintexts().len() >= 2);
        let built = tempfile::tempdir().unwrap();
        let a = build_v4(&src, built.path());
        let commit_a = push_qualified(&env, &a, built.path()).await;
        assert_eq!(commit_a.commit_sequence, 1);

        // No anchor yet: transport-committed, qualification pending.
        let caps = append_client(&env).discover_capabilities().await.unwrap();
        assert_eq!(caps.mode, "QUALIFIED_V1");
        assert_eq!(caps.protocol_version, PROTOCOL_VERSION);
        assert!(caps.anchors.is_empty());

        let ack_a = qualify_ok(&env, &a, &commit_a, 0).await;
        assert_eq!(ack_a.generation, 1);
        assert!(ack_a.pruned.is_empty(), "nothing to prune yet");

        let anchors = verifier_client(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors.len(), 1);
        assert_eq!(anchors.anchors[0].snapshot_id, a.snapshot_id);
        assert_eq!(anchors.anchors[0].generation, 1);

        // Second qualified point at KEEP_N=1: after durable qualification
        // the OLDER point is pruned; the new anchor always survives.
        let b = build_v4(&src, built.path());
        let commit_b = push_qualified(&env, &b, built.path()).await;
        assert_eq!(commit_b.commit_sequence, 2);
        let ack_b = qualify_ok(&env, &b, &commit_b, 1).await;
        assert_eq!(ack_b.generation, 2);
        assert!(ack_b.pruned.contains(&a.snapshot_id), "keep-1 prunes A");
        assert!(!env.root.join(&a.snapshot_id).exists(), "A dir pruned");
        assert!(env.root.join(&b.snapshot_id).exists(), "B dir kept");
        let anchors = verifier_client(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].snapshot_id, b.snapshot_id);

        // Fresh target pull + exhaustive drill + restore of KNOWN
        // plaintext, with the source data dir REMOVED.
        let pulled = tempfile::tempdir().unwrap();
        let local = append_client(&env)
            .pull_snapshot(Some(&b.snapshot_id), pulled.path(), &WRAPPING)
            .await
            .expect("pull B");
        let drill = drill::run_drill(&local, &WRAPPING);
        assert!(drill.passed, "drill failures: {:?}", drill.failures);
        drop(src.data); // source removed
        let dest = tempfile::tempdir().unwrap();
        let _restore_lease = medical_db::ownership::try_acquire_exclusive(
            dest.path(),
            medical_db::ownership::LeaseMode::ExclusiveMaintenance,
        )
        .expect("restore dest lease");
        restore_snapshot(
            &local,
            &WRAPPING,
            dest.path(),
            snapshot::KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("restore");
        // KNOWN PLAINTEXT audio recovery from the restored copy.
        let wav_key = medical_security::file_crypto::derive_file_key(&[0x5Au8; 32]);
        let mut restored_audio = 0usize;
        for entry in std::fs::read_dir(dest.path().join("recordings"))
            .unwrap()
            .flatten()
        {
            let bytes = std::fs::read(entry.path()).unwrap();
            let plain =
                medical_security::file_crypto::decrypt_bytes_with_key(&wav_key, &bytes).unwrap();
            let text = String::from_utf8_lossy(&plain).into_owned();
            assert!(
                text.contains("KNOWN PLAINTEXT"),
                "restored audio is not the known plaintext"
            );
            restored_audio += 1;
        }
        assert!(restored_audio >= 2, "expected >=2 restored audio files");

        // Reopen (new router over the same root) and the next valid
        // action works — same-process durability already proven, this is
        // the durable-state-across-restart leg.
        env.shutdown().await;
        let root = env.root_keep.take().expect("root kept");
        let mut env2 = spawn_qualified(Some(1), env.cfg.clone(), root).await;
        let anchors = verifier_client(&env2).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].snapshot_id, b.snapshot_id);
        assert_eq!(anchors.anchors[0].generation, 2);
        // Next valid action after reopen: a third commit+qualification.
        let src2 = qualified_source(2);
        let built2 = tempfile::tempdir().unwrap();
        let c = build_v4(&src2, built2.path());
        let commit_c = push_qualified(&env2, &c, built2.path()).await;
        assert_eq!(commit_c.commit_sequence, 3, "sequence survives restart");
        let ack_c = qualify_ok(&env2, &c, &commit_c, 2).await;
        assert_eq!(ack_c.generation, 3);
        env2.shutdown().await;
    }

    // ── I2 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn i2_roles_transport_and_config_refusals() {
        let env = spawn_qualified_default(None).await;
        let src = qualified_source(2);
        let built = tempfile::tempdir().unwrap();
        let a = build_v4(&src, built.path());
        let commit = push_qualified(&env, &a, built.path()).await;
        let req = challenge_req(&env, &commit, "DEVICE");

        // Append cannot challenge/qualify/cancel.
        for token in [&env.append, &env.admin] {
            let c = RemoteRetentionClient::loopback_test(
                &env.base_url,
                token.clone(),
                ClientRole::Verifier,
            )
            .unwrap();
            let r = c.create_challenge(&req).await;
            assert!(r.is_err(), "non-verifier token must not challenge");
            assert!(format!("{r:?}").contains("403"));
        }
        // Verifier cannot upload/commit/prune.
        let vc = RemoteRetentionClient::loopback_test(
            &env.base_url,
            &env.verifier,
            ClientRole::Verifier,
        )
        .unwrap();
        assert!(vc.capabilities().await.is_ok());
        assert!(vc.anchors().await.is_ok());
        {
            use reqwest::Client;
            let http = Client::new();
            // verifier PUT blob → 403
            let r = http
                .put(format!("{}/v1/blobs/{}", env.base_url, "a".repeat(64)))
                .bearer_auth(&env.verifier)
                .body(b"x".to_vec())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 403);
            // verifier commit → 403
            let r = http
                .post(format!(
                    "{}/v1/snapshots/{}/commit",
                    env.base_url, a.snapshot_id
                ))
                .bearer_auth(&env.verifier)
                .json(&serde_json::json!({"snapshot_id": a.snapshot_id, "version": 4}))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 403);
            // verifier admin prune → 403
            let r = http
                .post(format!("{}/v1/admin/prune?keep=1", env.base_url))
                .bearer_auth(&env.verifier)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 403);
            // unauthenticated → 401
            let r = http
                .get(format!("{}/v1/retention/capabilities", env.base_url))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 401);
            // append cannot cancel
            let r = http
                .post(format!(
                    "{}/v1/retention/challenges/{}/cancel",
                    env.base_url,
                    Uuid::new_v4()
                ))
                .bearer_auth(&env.append)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 403);
        }

        // Token validity is checked BEFORE relevant IO (root never
        // created): equal tokens, verifier==append.
        let nowhere = tempfile::tempdir().unwrap().path().join("never-created");
        let mut cfg = config_fixture();
        cfg.verifier_token = "same".to_string();
        let build = |append: &str, admin: &str, verifier: Option<String>| AgentConfig {
            root: nowhere.clone(),
            append_token: append.to_string(),
            admin_token: admin.to_string(),
            max_bytes: 1024,
            max_snapshots: 5,
            keep_n: None,
            qualification: verifier.map(|v| {
                let mut c = cfg.clone();
                c.verifier_token = v;
                c
            }),
        };
        assert!(
            router(build("t1", "t1", None)).is_err(),
            "equal append/admin refuse"
        );
        assert!(
            router(build("t1", "t2", Some("t1".into()))).is_err(),
            "verifier == append refuses"
        );
        assert!(!nowhere.exists(), "refusal happened before root IO");

        // Malformed/unsafe transport policy refuses at the constructor.
        assert!(
            RemoteRetentionClient::production("http://127.0.0.1:9", "t", ClientRole::Verifier)
                .is_err()
        );
        assert!(
            RemoteRetentionClient::loopback_test("http://10.1.2.3:9", "t", ClientRole::Verifier)
                .is_err()
        );
        assert!(
            RemoteRetentionClient::production("https://backup.example", "t", ClientRole::Verifier)
                .is_ok()
        );

        // Zero secrets in public responses.
        let caps = append_client(&env).discover_capabilities().await.unwrap();
        let caps_text = serde_json::to_string(&caps).unwrap();
        for secret in [&env.append, &env.admin, &env.verifier] {
            assert!(
                !caps_text.contains(secret.as_str()),
                "secret leaked in capabilities"
            );
        }
        let anchors_text =
            serde_json::to_string(&verifier_client(&env).anchors().await.unwrap()).unwrap();
        assert!(!anchors_text.contains(&env.verifier));

        // snake_case codec: exact public keys.
        assert!(caps_text.contains("\"protocol_version\""));
        assert!(caps_text.contains("\"recovery_domain\""));
        assert!(caps_text.contains("\"allowed_scopes\""));
        let ch_text = serde_json::to_string(&req).unwrap();
        assert!(ch_text.contains("\"expected_anchor_generation\""));
        assert!(ch_text.contains("\"envelope_sha256\""));
    }

    // ── I3 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn i3_failed_successor_at_keep1_preserves_prior_point() {
        let mut env = spawn_qualified_default(Some(1)).await;
        let src = qualified_source(2);
        let built = tempfile::tempdir().unwrap();
        let a = build_v4(&src, built.path());
        let commit_a = push_qualified(&env, &a, built.path()).await;
        qualify_ok(&env, &a, &commit_a, 0).await;

        // Newer UNQUALIFIED commit (no context — legacy-style v4 push).
        let b = build_v4(&src, built.path());
        let dir_b = built.path().join(&b.snapshot_id);
        append_client(&env)
            .push_snapshot(&dir_b, None, &WRAPPING)
            .await
            .expect("unqualified push");
        // It can never receive a v1 challenge (no committed envelope).
        let fake_commit = remote_retention::QualifiedCommitReceipt {
            status: "TRANSPORT_COMMITTED_UNQUALIFIED".into(),
            snapshot_id: b.snapshot_id.clone(),
            envelope_sha256: "0".repeat(64),
            commit_sequence: 99,
        };
        let r = verifier_client(&env)
            .create_challenge(&challenge_req(&env, &fake_commit, "DEVICE"))
            .await;
        assert!(r.is_err(), "unqualified commit cannot be challenged");

        // Corrupt successor: qualified-protocol commit whose blob is
        // deleted on the target → challenge refuses (stored envelope
        // revalidation), anchor untouched. Built from a DIFFERENT source
        // (3 audio files): CAS blobs are content-addressed and shared,
        // so deleting a blob of a same-content successor would also
        // destroy the prior anchor's blob.
        let src_c = qualified_source(3);
        let c = build_v4(&src_c, built.path());
        let commit_c = push_qualified(&env, &c, built.path()).await;
        {
            let idx_bytes =
                std::fs::read(env.root.join(&c.snapshot_id).join(agent::BLOBS_IDX_FILE)).unwrap();
            let hashes: Vec<String> = serde_json::from_slice(&idx_bytes).unwrap();
            let victim = agent::blob_path(&env.root, &hashes[0]);
            agent::make_writable_file(&victim);
            std::fs::remove_file(&victim).unwrap();
        }
        let r = verifier_client(&env)
            .create_challenge(&challenge_req(&env, &commit_c, "DEVICE"))
            .await;
        assert!(r.is_err(), "corrupt target point must refuse challenge");

        // Wrong-domain context commit refuses.
        {
            let d = build_v4(&src, built.path());
            let dir_d = built.path().join(&d.snapshot_id);
            let mut wrong = context_for(&env.cfg);
            wrong.recovery_domain = "ff".repeat(32);
            let r = append_client(&env)
                .push_snapshot_qualified(&dir_d, None, &WRAPPING, &wrong)
                .await;
            assert!(
                r.is_err(),
                "wrong-domain context must refuse before/at commit"
            );
        }

        // Anchor A still current; prior point + audio restore works.
        let anchors = verifier_client(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors.len(), 1);
        assert_eq!(anchors.anchors[0].snapshot_id, a.snapshot_id);
        let pulled = tempfile::tempdir().unwrap();
        let local = append_client(&env)
            .pull_snapshot(Some(&a.snapshot_id), pulled.path(), &WRAPPING)
            .await
            .expect("pull prior anchor");
        let drill = drill::run_drill(&local, &WRAPPING);
        assert!(drill.passed, "prior point drill: {:?}", drill.failures);
        let dest = tempfile::tempdir().unwrap();
        let _restore_lease = medical_db::ownership::try_acquire_exclusive(
            dest.path(),
            medical_db::ownership::LeaseMode::ExclusiveMaintenance,
        )
        .expect("restore dest lease");
        restore_snapshot(
            &local,
            &WRAPPING,
            dest.path(),
            snapshot::KeyInstall::Skip,
            false,
            &_restore_lease,
        )
        .expect("restore prior point");
        assert!(dest.path().join("medical.db").is_file());

        // Next valid target copy + qualification succeeds (anchor moves
        // to gen 2, keep-1 prunes the old qualified point).
        let e = build_v4(&src, built.path());
        let commit_e = push_qualified(&env, &e, built.path()).await;
        let ack = qualify_ok(&env, &e, &commit_e, 1).await;
        assert_eq!(ack.generation, 2);
        assert!(ack.pruned.contains(&a.snapshot_id));
        env.shutdown().await;
    }

    // ── I4 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn i4_replay_identity_and_regression_matrix() {
        let mut env = spawn_qualified_default(Some(5)).await;
        let src = qualified_source(2);
        let built = tempfile::tempdir().unwrap();
        let a = build_v4(&src, built.path());
        let commit_a = push_qualified(&env, &a, built.path()).await;
        let cov = a.coverage_summary.clone().unwrap();

        // Wrong identities / stale generation / wrong policy / bad scope.
        let mut bad = challenge_req(&env, &commit_a, "DEVICE");
        bad.target_id = Uuid::new_v4().to_string();
        assert!(verifier_client(&env).create_challenge(&bad).await.is_err());
        let mut bad = challenge_req(&env, &commit_a, "DEVICE");
        bad.recovery_domain = "ee".repeat(32);
        assert!(verifier_client(&env).create_challenge(&bad).await.is_err());
        let mut bad = challenge_req(&env, &commit_a, "DEVICE");
        bad.key_epoch = 9;
        assert!(verifier_client(&env).create_challenge(&bad).await.is_err());
        let mut bad = challenge_req(&env, &commit_a, "DEVICE");
        bad.envelope_sha256 = HexDigest64("1".repeat(64));
        assert!(verifier_client(&env).create_challenge(&bad).await.is_err());
        let mut bad = challenge_req(&env, &commit_a, "DEVICE");
        bad.expected_anchor_generation = 7;
        assert!(verifier_client(&env).create_challenge(&bad).await.is_err());
        let bad = challenge_req(&env, &commit_a, "DB_ONLY");
        assert!(verifier_client(&env).create_challenge(&bad).await.is_err());

        // Valid challenge; then qualify against a matrix of mismatches.
        let ch = verifier_client(&env)
            .create_challenge(&challenge_req(&env, &commit_a, "DEVICE"))
            .await
            .unwrap();
        let mut q = qualify_req(&env, &commit_a, &ch.challenge_id, "DEVICE", &cov, 0);
        q.check_policy_version = 2;
        assert!(verifier_client(&env).qualify(&q).await.is_err());
        let mut q = qualify_req(&env, &commit_a, &ch.challenge_id, "DEVICE", &cov, 0);
        q.commit_sequence = 42;
        assert!(verifier_client(&env).qualify(&q).await.is_err());
        let mut q = qualify_req(&env, &commit_a, &ch.challenge_id, "DEVICE", &cov, 0);
        q.scope = "LIBRARY".into();
        assert!(verifier_client(&env).qualify(&q).await.is_err());
        let mut q = qualify_req(&env, &commit_a, &ch.challenge_id, "DEVICE", &cov, 0);
        q.verifier_epoch = 77;
        assert!(verifier_client(&env).qualify(&q).await.is_err());
        // Incomplete coverage (identity violation) refuses.
        let mut broken = cov.clone();
        broken.recording_count += 1;
        let q = qualify_req(&env, &commit_a, &ch.challenge_id, "DEVICE", &broken, 0);
        assert!(verifier_client(&env).qualify(&q).await.is_err());
        // Coverage disagreeing with the stored receipt refuses.
        let mut lying = cov.clone();
        lying.captured += 0;
        lying.unknown = 1;
        lying.recording_count += 1;
        lying.required += 1;
        let q = qualify_req(&env, &commit_a, &ch.challenge_id, "DEVICE", &lying, 0);
        assert!(verifier_client(&env).qualify(&q).await.is_err());

        // No anchor change from any refusal above.
        let anchors = verifier_client(&env).anchors().await.unwrap();
        assert!(anchors.anchors.is_empty(), "refusals changed nothing");

        // Successful qualification.
        let ack1 = qualify_ok(&env, &a, &commit_a, 0).await;
        assert_eq!(ack1.generation, 1);
        // A challenge for the already-anchored point with a STALE
        // expected generation (0 vs current 1) refuses.
        assert!(
            verifier_client(&env)
                .create_challenge(&challenge_req(&env, &commit_a, "DEVICE"))
                .await
                .is_err()
        );
        // Unknown challenge id at /qualify → refused.
        let ghost = qualify_req(
            &env,
            &commit_a,
            Uuid::new_v4().to_string().as_str(),
            "DEVICE",
            &cov,
            1,
        );
        assert!(verifier_client(&env).qualify(&ghost).await.is_err());

        // DEVICE/LIBRARY slots separate; lower/equal commitseq cannot
        // regress; created_at inversion loses to commit_sequence.
        let b = build_v4(&src, built.path());
        let commit_b = push_qualified(&env, &b, built.path()).await;
        // LIBRARY qualification of the same point shape (coverage scope
        // DEVICE — LIBRARY scope with DEVICE coverage refuses).
        let mut lib_req = challenge_req(&env, &commit_b, "LIBRARY");
        let r = verifier_client(&env).create_challenge(&lib_req).await;
        assert!(r.is_err(), "scope must match the commit declaration");
        lib_req.scope = "DEVICE".into();
        let _ = lib_req;
        // A second DEVICE point with an OLDER created_at but higher
        // commit_sequence still wins (monotonic seq, never uploader time).
        let older = {
            let s2 = qualified_source(2);
            let receipt = build_v4(&s2, built.path());
            // Forge an older created_at in the receipt BEFORE push: the
            // target ranks by commit_sequence, not created_at.
            let dir = built.path().join(&receipt.snapshot_id);
            let rb = std::fs::read(dir.join(snapshot::RECEIPT_FILE)).unwrap();
            let mut v: serde_json::Value = serde_json::from_slice(&rb).unwrap();
            v["created_at"] = serde_json::json!("2020-01-01T00:00:00Z");
            std::fs::write(
                dir.join(snapshot::RECEIPT_FILE),
                serde_json::to_vec(&v).unwrap(),
            )
            .unwrap();
            receipt
        };
        // Re-verify the edited receipt still pushes (its hmac covers
        // payload entries, and the agent is key-free: it accepts the
        // declared created_at — ranking must ignore it).
        let dir = built.path().join(&older.snapshot_id);
        let (_r, _s, commit_o) = append_client(&env)
            .push_snapshot_qualified(&dir, None, &WRAPPING, &context_for(&env.cfg))
            .await
            .expect("push older-created_at point");
        assert!(commit_o.commit_sequence > commit_b.commit_sequence);
        // Qualify the older-created_at point keeping the EXACT request:
        // it is replayed below for the lost-ACK idempotency matrix.
        let ch_o = verifier_client(&env)
            .create_challenge(&challenge_req_gen(&env, &commit_o, "DEVICE", 1))
            .await
            .expect("challenge at expected generation 1");
        let cov_o = older.coverage_summary.clone().unwrap();
        let replay_req = qualify_req(&env, &commit_o, &ch_o.challenge_id, "DEVICE", &cov_o, 1);
        let ack_orig = verifier_client(&env).qualify(&replay_req).await.unwrap();
        assert_eq!(
            ack_orig.generation, 2,
            "later commitseq wins despite older created_at"
        );
        // Same-process exact lost-ACK retry: byte-identical request →
        // SAME generation/timestamp/commitseq, no increment, no prune.
        let ack_retry_same = verifier_client(&env).qualify(&replay_req).await.unwrap();
        assert_eq!(ack_retry_same.generation, ack_orig.generation);
        assert_eq!(ack_retry_same.verified_at, ack_orig.verified_at);
        assert_eq!(ack_retry_same.commit_sequence, ack_orig.commit_sequence);
        assert!(ack_retry_same.pruned.is_empty(), "retry never prunes");
        let anchors = verifier_client(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].generation, 2, "no second bump");

        // Stale challenge (issued at gen 1, slot now gen 2) can never
        // regress the anchor.
        let stale = verifier_client(&env)
            .create_challenge(&challenge_req(&env, &commit_b, "DEVICE"))
            .await; // current gen is 2 → expected 0 refuses
        assert!(stale.is_err());

        // Lost-ACK replay after process restart: reopen the router and
        // re-qualify the consumed point with the byte-identical request →
        // same generation/timestamp, never increments or prunes again.
        env.shutdown().await;
        let root = env.root_keep.take().expect("root kept");
        let mut env2 = spawn_qualified(Some(5), env.cfg.clone(), root).await;
        let ack_retry = verifier_client(&env2)
            .qualify(&replay_req)
            .await
            .expect("exact lost-ACK retry after restart must be idempotent");
        assert_eq!(ack_retry.generation, ack_orig.generation);
        assert_eq!(ack_retry.verified_at, ack_orig.verified_at);
        assert_eq!(ack_retry.commit_sequence, ack_orig.commit_sequence);
        assert_eq!(ack_retry.snapshot_id, ack_orig.snapshot_id);
        assert!(ack_retry.pruned.is_empty(), "retry never prunes again");
        // Conflicting replays of the consumed qualification → 409.
        // (1) differing evidence digest;
        let mut differing = replay_req.clone();
        differing.evidence_sha256 = HexDigest64(format!("{:0>64}", "d2"));
        assert!(
            verifier_client(&env2).qualify(&differing).await.is_err(),
            "differing evidence digest must conflict, not re-ack"
        );
        // (2) differing coverage (same digest, lying aggregates);
        let mut lying_cov = replay_req.clone();
        lying_cov.coverage.recording_count += 1;
        assert!(
            verifier_client(&env2).qualify(&lying_cov).await.is_err(),
            "differing coverage must conflict, not re-ack"
        );
        // (3) doctored expected_anchor_generation bumped to the ACKED
        // generation — the pre-bump expectation the challenge bound is
        // the only exact value (regression guard for the r1 inverted
        // predicate that admitted exactly this doctored replay).
        let mut doctored = replay_req.clone();
        doctored.expected_anchor_generation = ack_orig.generation;
        assert!(
            verifier_client(&env2).qualify(&doctored).await.is_err(),
            "doctored post-bump expectation must conflict, not re-ack"
        );
        // No anchor change from any retry or conflict above.
        let anchors = verifier_client(&env2).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].generation, 2);
        assert_eq!(anchors.anchors[0].verified_at, ack_orig.verified_at);
        // Revoked verifier epoch: new config with higher epoch adopts;
        // the OLD verifier token no longer authenticates.
        env2.shutdown().await;
        let mut rotated = env2.cfg.clone();
        rotated.verifier_epoch = 2;
        rotated.verifier_token = format!("verifier2-{}", Uuid::new_v4());
        let root = env2.root_keep.take().expect("root kept");
        let mut env3 = spawn_qualified(Some(5), rotated, root).await;
        let old = RemoteRetentionClient::loopback_test(
            &env3.base_url,
            env2.verifier.clone(),
            ClientRole::Verifier,
        )
        .unwrap();
        assert!(
            old.anchors().await.is_err(),
            "revoked verifier token must 401"
        );
        let fresh = RemoteRetentionClient::loopback_test(
            &env3.base_url,
            &env3.verifier,
            ClientRole::Verifier,
        )
        .unwrap();
        assert!(fresh.anchors().await.is_ok());
        env3.shutdown().await;
    }

    // ── I5 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn i5_two_sources_interleavings_and_generation_monotonicity() {
        let mut env = spawn_qualified_default(Some(3)).await;
        let src = qualified_source(2);
        let built = tempfile::tempdir().unwrap();
        let a = build_v4(&src, built.path());
        let b = build_v4(&src, built.path());
        let commit_a = push_qualified(&env, &a, built.path()).await;
        let commit_b = push_qualified(&env, &b, built.path()).await;

        // Both candidates pinned by simultaneous challenges.
        let ch_a = verifier_client(&env)
            .create_challenge(&challenge_req(&env, &commit_a, "DEVICE"))
            .await
            .unwrap();
        let ch_b = verifier_client(&env)
            .create_challenge(&challenge_req(&env, &commit_b, "DEVICE"))
            .await
            .unwrap();

        // Later candidate qualifies first.
        let cov_b = b.coverage_summary.clone().unwrap();
        let ack_b = verifier_client(&env)
            .qualify(&qualify_req(
                &env,
                &commit_b,
                &ch_b.challenge_id,
                "DEVICE",
                &cov_b,
                0,
            ))
            .await
            .unwrap();
        assert_eq!(ack_b.generation, 1);

        // The stale A challenge (expected gen 0, current gen 1) can never
        // regress the slot.
        let cov_a = a.coverage_summary.clone().unwrap();
        let r = verifier_client(&env)
            .qualify(&qualify_req(
                &env,
                &commit_a,
                &ch_a.challenge_id,
                "DEVICE",
                &cov_a,
                0,
            ))
            .await;
        assert!(r.is_err(), "stale challenge cannot regress");

        // Pins/anchors survive KEEP pruning: A is still pinned? Its
        // challenge failed to qualify and remains outstanding → pinned.
        let anchors = verifier_client(&env).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].snapshot_id, b.snapshot_id);
        assert!(
            env.root.join(&a.snapshot_id).exists(),
            "pinned candidate survives"
        );

        // Cancelling A's challenge releases only the candidate pin.
        verifier_client(&env)
            .cancel_challenge(&ch_a.challenge_id)
            .await
            .unwrap();
        // Idempotent exact cancellation.
        verifier_client(&env)
            .cancel_challenge(&ch_a.challenge_id)
            .await
            .unwrap();
        // Now a new qualification of a third point prunes the unpinned A
        // under keep-3 rules (anchors always kept).
        let c = build_v4(&src, built.path());
        let commit_c = push_qualified(&env, &c, built.path()).await;
        let ack_c = qualify_ok(&env, &c, &commit_c, 1).await;
        assert_eq!(ack_c.generation, 2);
        let _ = ack_c;
        env.shutdown().await;
    }

    /// Child-process helper for the cross-process Busy check. Runs only
    /// when CHILD_HOLD_LOCK_ROOT names a directory; acquires the
    /// lifetime owner and holds it ~4s.
    #[test]
    fn child_hold_agent_lock() {
        let Ok(root) = std::env::var("CHILD_HOLD_LOCK_ROOT") else {
            return;
        };
        // Retry: the parent may still hold the lock briefly between its
        // own poll attempts.
        let mut owner = None;
        for _ in 0..60 {
            match remote_retention::acquire_lifetime_owner(std::path::Path::new(&root)) {
                Ok(o) => {
                    owner = Some(o);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
        assert!(owner.is_some(), "child could not acquire the lock");
        std::thread::sleep(std::time::Duration::from_secs(3));
        owner.unwrap().unlock();
    }

    #[tokio::test]
    async fn i5b_cross_process_second_owner_busy_release_retry() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path()).unwrap();
        // Child holds the lifetime owner.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "qualified_transport_tests::child_hold_agent_lock",
                "--nocapture",
            ])
            .env("CHILD_HOLD_LOCK_ROOT", root.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Wait for the child to take the lock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_busy = false;
        while std::time::Instant::now() < deadline {
            match router(AgentConfig {
                root: root.path().to_path_buf(),
                append_token: "a".into(),
                admin_token: "b".into(),
                max_bytes: 1024,
                max_snapshots: 2,
                keep_n: None,
                qualification: None,
            }) {
                Ok(_) => {} // child not yet holding — keep polling
                Err(crate::BackupError::Busy(_)) => {
                    saw_busy = true;
                    break;
                }
                Err(other) => panic!("unexpected router error: {other}"),
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(saw_busy, "second process owner must see typed Busy");
        child.wait().unwrap();
        // Retry after release succeeds.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let r = router(AgentConfig {
            root: root.path().to_path_buf(),
            append_token: "a".into(),
            admin_token: "b".into(),
            max_bytes: 1024,
            max_snapshots: 2,
            keep_n: None,
            qualification: None,
        });
        assert!(r.is_ok(), "retry after release must succeed: {:?}", r.err());
    }

    // ── I6 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn i6_fault_restart_and_state_integrity() {
        let mut env = spawn_qualified_default(None).await;
        let src = qualified_source(2);
        let built = tempfile::tempdir().unwrap();
        let a = build_v4(&src, built.path());

        // (a) state-write failure at the commit transition: commit is
        // 500, snapshot bytes committed, state untouched, retry records.
        remote_retention::arm_state_write_failures(&env.root.canonicalize().unwrap(), 1);
        {
            let dir = built.path().join(&a.snapshot_id);
            let r = append_client(&env)
                .push_snapshot_qualified(&dir, None, &WRAPPING, &context_for(&env.cfg))
                .await;
            assert!(
                r.is_err(),
                "commit must fail when durable state write fails"
            );
        }
        assert!(env.root.join(&a.snapshot_id).join(".committed").exists());
        // Exact retry (idempotent commit) records the envelope.
        let commit_a = push_qualified(&env, &a, built.path()).await;
        assert_eq!(commit_a.commit_sequence, 1);

        // (b) state-write failure at the challenge transition refuses
        // and preserves state bytes.
        let state_path = env.root.join(REMOTE_STATE_FILE);
        let before = std::fs::read(&state_path).unwrap();
        remote_retention::arm_state_write_failures(&env.root.canonicalize().unwrap(), 1);
        let r = verifier_client(&env)
            .create_challenge(&challenge_req(&env, &commit_a, "DEVICE"))
            .await;
        assert!(r.is_err(), "challenge persist failure must refuse");
        assert_eq!(
            std::fs::read(&state_path).unwrap(),
            before,
            "bytes preserved"
        );

        // (c) corrupt / truncated / future-version state suspends
        // destructive actions and green acknowledgments.
        let good = std::fs::read(&state_path).unwrap();
        for corrupt in [b"garbage".to_vec(), good[..good.len() / 2].to_vec()] {
            std::fs::write(&state_path, &corrupt).unwrap();
            let r = verifier_client(&env)
                .create_challenge(&challenge_req(&env, &commit_a, "DEVICE"))
                .await;
            assert!(r.is_err(), "corrupt state must refuse challenges");
            // Admin prune (destructive) refuses on corrupt state.
            {
                use reqwest::Client;
                let http = Client::new();
                let r = http
                    .post(format!("{}/v1/admin/prune?keep=1", env.base_url))
                    .bearer_auth(&env.admin)
                    .send()
                    .await
                    .unwrap();
                assert!(
                    r.status().is_server_error() || r.status() == 409,
                    "prune must refuse"
                );
            }
            // Raw bytes preserved by the refusals.
            assert_eq!(std::fs::read(&state_path).unwrap(), corrupt);
        }
        // Future-version state: the version digit lives INSIDE the
        // hex-encoded, HMAC-tagged payload — mutating the outer JSON
        // text would be a no-op. Mint a properly AUTHENTICATED v9 state
        // so the refusal exercises the version branch specifically (a
        // re-tagged v9 state cannot hit the HMAC branch).
        let future = {
            let outer: serde_json::Value = serde_json::from_slice(&good).expect("outer state json");
            let payload = hex::decode(outer["payload"].as_str().expect("payload hex"))
                .expect("payload decodes");
            let mutated = String::from_utf8(payload.clone())
                .expect("payload utf8")
                .replace("\"version\":1", "\"version\":9")
                .into_bytes();
            assert_ne!(
                mutated, payload,
                "future-version fixture must actually change payload bytes"
            );
            let tag = remote_retention::remote_state_tag(&env.cfg.state_key, &mutated);
            serde_json::to_vec(&serde_json::json!({
                "payload": hex::encode(&mutated),
                "tag": tag,
            }))
            .unwrap()
        };
        std::fs::write(&state_path, &future).unwrap();
        {
            let r = verifier_client(&env)
                .create_challenge(&challenge_req(&env, &commit_a, "DEVICE"))
                .await;
            let err = format!("{:?}", r.err());
            assert!(
                err.contains("unsupported remote state version"),
                "authenticated v9 state must refuse on the VERSION branch, got: {err}"
            );
            assert_eq!(std::fs::read(&state_path).unwrap(), future);
        }
        // Missing managed state (marker without state) also suspends.
        std::fs::remove_file(&state_path).unwrap();
        let r = verifier_client(&env)
            .create_challenge(&challenge_req(&env, &commit_a, "DEVICE"))
            .await;
        assert!(r.is_err());

        // (d) restore the good bytes → reopen router → old point
        // recovers and the next valid action works.
        std::fs::write(&state_path, &good).unwrap();
        env.shutdown().await;
        let root = env.root_keep.take().expect("root kept");
        let mut env2 = spawn_qualified(None, env.cfg.clone(), root).await;
        let commit_a2 = remote_retention::QualifiedCommitReceipt {
            status: commit_a.status.clone(),
            snapshot_id: commit_a.snapshot_id.clone(),
            envelope_sha256: commit_a.envelope_sha256.clone(),
            commit_sequence: commit_a.commit_sequence,
        };
        let ack = qualify_ok(&env2, &a, &commit_a2, 0).await;
        assert_eq!(ack.generation, 1, "recovered point qualifies after restart");
        env2.shutdown().await;
    }

    // ── I7 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn i7_gc_quota_pins_and_orphan_reclaim() {
        let mut env = spawn_qualified_default(None).await;
        let src = qualified_source(2);
        let built = tempfile::tempdir().unwrap();
        let a = build_v4(&src, built.path());
        let commit_a = push_qualified(&env, &a, built.path()).await;
        qualify_ok(&env, &a, &commit_a, 0).await;

        // Qualified-mode orphan blob PUT with no admitted incoming → 409.
        {
            use reqwest::Client;
            let http = Client::new();
            let orphan = sha2::Sha256::digest(b"orphan-bytes");
            let r = http
                .put(format!("{}/v1/blobs/{}", env.base_url, hex::encode(orphan)))
                .bearer_auth(&env.append)
                .body(b"orphan-bytes".to_vec())
                .send()
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                409,
                "orphan blob PUT without incoming must refuse"
            );
        }

        // Active (uncommitted) incoming upload is never removed by the
        // startup sweep on a managed root.
        let incoming = env.root.join("snap-incoming-live");
        std::fs::create_dir_all(incoming.join("payload")).unwrap();
        std::fs::write(incoming.join("payload/f1.bin"), b"bytes").unwrap();
        env.shutdown().await;
        let root = env.root_keep.take().expect("root kept");
        let mut env2 = spawn_qualified(None, env2_cfg(&env), root).await;
        assert!(
            incoming.exists(),
            "managed startup never sweeps incoming by age"
        );

        // The live incoming dir has served its purpose; while ANY
        // uncommitted dir exists the managed blob GC conservatively
        // defers by design. Remove it through the documented explicit
        // maintenance path so the reclamation check below exercises GC
        // with genuinely no admitted incoming.
        std::fs::remove_dir_all(&incoming).unwrap();

        // Age the anchor-only orphan past grace, ensure no incoming, and
        // verify positive orphan reclamation + reference preservation.
        let orphan_hash = {
            // Create a real admitted incoming, upload a blob that is
            // never committed, then remove the incoming dir (abandoned).
            let manifest_dir = env2.root.join("snap-abandoned");
            std::fs::create_dir_all(&manifest_dir).unwrap();
            let blob = b"abandoned-blob-never-committed";
            let hash = hex::encode(sha2::Sha256::digest(blob));
            use reqwest::Client;
            let http = Client::new();
            // Admit the incoming upload: PUT the manifest first.
            let r = http
                .put(format!(
                    "{}/v1/snapshots/snap-abandoned/file?path=manifest.json.enc",
                    env2.base_url
                ))
                .bearer_auth(&env2.append)
                .body(b"x".to_vec())
                .send()
                .await
                .unwrap();
            assert!(r.status().is_success());
            let r = http
                .put(format!("{}/v1/blobs/{hash}", env2.base_url))
                .bearer_auth(&env2.append)
                .body(blob.to_vec())
                .send()
                .await
                .unwrap();
            assert!(r.status().is_success(), "admitted incoming allows the blob");
            agent::unfreeze_and_remove(&manifest_dir).unwrap();
            hash
        };
        let blob_path = agent::blob_path(&env2.root, &orphan_hash);
        assert!(blob_path.is_file());
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            #[cfg(unix)]
            std::fs::set_permissions(&blob_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let f = std::fs::File::open(&blob_path).unwrap();
            f.set_modified(
                std::time::SystemTime::now()
                    - agent::BLOB_GC_GRACE
                    - std::time::Duration::from_secs(60),
            )
            .unwrap();
        }
        // Age every referenced anchor blob past grace TOO: the startup
        // GC below must reclaim the identically-aged orphan yet keep
        // these purely by REFERENCE — age cannot be the protector.
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            let idx =
                std::fs::read(env2.root.join(&a.snapshot_id).join(agent::BLOBS_IDX_FILE)).unwrap();
            for h in serde_json::from_slice::<Vec<String>>(&idx).unwrap() {
                let p = agent::blob_path(&env2.root, &h);
                #[cfg(unix)]
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
                let f = std::fs::File::open(&p).unwrap();
                f.set_modified(
                    std::time::SystemTime::now()
                        - agent::BLOB_GC_GRACE
                        - std::time::Duration::from_secs(60),
                )
                .unwrap();
            }
        }
        env2.shutdown().await;
        // Fresh startup through the REAL serve() path: startup managed
        // GC runs there — aged orphan reclaimed, referenced anchor blobs
        // survive.
        let root = env2.root_keep.take().expect("root kept");
        let mut env3 = spawn_qualified_served(None, env2_cfg(&env2), root).await;
        assert!(
            !blob_path.is_file(),
            "aged orphan must be reclaimed when safe"
        );
        let idx_bytes =
            std::fs::read(env3.root.join(&a.snapshot_id).join(agent::BLOBS_IDX_FILE)).unwrap();
        for h in serde_json::from_slice::<Vec<String>>(&idx_bytes).unwrap() {
            assert!(
                agent::blob_path(&env3.root, &h).is_file(),
                "referenced blob survives GC"
            );
        }

        // Malformed survivor index → GC refuses wholly (admin prune 409),
        // nothing deleted.
        let idx_path = env3.root.join(&a.snapshot_id).join(agent::BLOBS_IDX_FILE);
        {
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;
            #[cfg(unix)]
            std::fs::set_permissions(&idx_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::write(&idx_path, b"not-json").unwrap();
        }
        {
            use reqwest::Client;
            let http = Client::new();
            let r = http
                .post(format!("{}/v1/admin/prune?keep=1", env3.base_url))
                .bearer_auth(&env3.admin)
                .send()
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                409,
                "malformed survivor index must refuse wholly"
            );
        }
        assert!(
            env3.root.join(&a.snapshot_id).exists(),
            "anchor survives refused GC"
        );

        // Caps refuse new work without anchor loss.
        env3.shutdown().await;
        let root = env3.root_keep.take().expect("root kept");
        let mut env4 =
            spawn_qualified_with_caps(None, env3.cfg.clone(), root, 1024 * 1024 * 64, 1).await;
        let b = build_v4(&src, built.path());
        let dir_b = built.path().join(&b.snapshot_id);
        let r = append_client(&env4)
            .push_snapshot_qualified(&dir_b, None, &WRAPPING, &context_for(&env4.cfg))
            .await;
        assert!(r.is_err(), "snapshot-count cap must refuse the new commit");
        assert!(
            env4.root.join(&a.snapshot_id).exists(),
            "anchor survives cap refusal"
        );
        let anchors = verifier_client(&env4).anchors().await.unwrap();
        assert_eq!(anchors.anchors[0].snapshot_id, a.snapshot_id);
        env4.shutdown().await;
    }

    fn env2_cfg(env: &Env) -> AgentQualificationConfig {
        env.cfg.clone()
    }

    /// Spawn a qualified env through the REAL `agent::serve` path so
    /// startup housekeeping (lifetime owner → stale sweeps → managed
    /// blob GC → bind) runs exactly where production runs it — the bare
    /// `router()` used by `spawn_qualified` performs no startup GC.
    async fn spawn_qualified_served(
        keep_n: Option<usize>,
        cfg: AgentQualificationConfig,
        root: tempfile::TempDir,
    ) -> Env {
        std::fs::create_dir_all(root.path()).unwrap();
        let append = format!("append-{}", Uuid::new_v4());
        let admin = format!("admin-{}", Uuid::new_v4());
        let verifier = cfg.verifier_token.clone();
        let acfg = AgentConfig {
            root: root.path().to_path_buf(),
            append_token: append.clone(),
            admin_token: admin.clone(),
            max_bytes: agent::DEFAULT_MAX_BYTES,
            max_snapshots: agent::DEFAULT_MAX_SNAPSHOTS,
            keep_n,
            qualification: Some(cfg.clone()),
        };
        // Reserve an ephemeral port, then hand it to serve().
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);
        let root_path = root.path().to_path_buf();
        let handle = tokio::spawn(async move { agent::serve(acfg, addr).await });
        let env = Env {
            base_url: format!("http://{addr}"),
            append,
            admin,
            verifier,
            cfg,
            root: root_path,
            root_keep: Some(root),
            handle: Some(handle),
        };
        // Wait for the listener to come up (bounded).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Ok(r) = reqwest::Client::new()
                .get(format!("{}/v1/retention/capabilities", env.base_url))
                .bearer_auth(&env.append)
                .send()
                .await
                && r.status().is_success()
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "served env did not come up"
            );
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        env
    }

    async fn spawn_qualified_with_caps(
        keep_n: Option<usize>,
        cfg: AgentQualificationConfig,
        root: tempfile::TempDir,
        max_bytes: u64,
        max_snapshots: usize,
    ) -> Env {
        std::fs::create_dir_all(root.path()).unwrap();
        let append = format!("append-{}", Uuid::new_v4());
        let admin = format!("admin-{}", Uuid::new_v4());
        let verifier = cfg.verifier_token.clone();
        let app = router(AgentConfig {
            root: root.path().to_path_buf(),
            append_token: append.clone(),
            admin_token: admin.clone(),
            max_bytes,
            max_snapshots,
            keep_n,
            qualification: Some(cfg.clone()),
        })
        .expect("qualified router builds");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, app).await });
        Env {
            base_url: format!("http://{addr}"),
            append,
            admin,
            verifier,
            cfg,
            root: root.path().to_path_buf(),
            root_keep: Some(root),
            handle: Some(handle),
        }
    }

    // ── I8 ─────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn i8_compatibility_legacy_transport_and_capability_gates() {
        // cfg-None agent: conservative capabilities, no auto-prune even
        // with keep_n set, context commits refuse.
        let mut legacy_env = {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(root.path()).unwrap();
            let append = format!("append-{}", Uuid::new_v4());
            let admin = format!("admin-{}", Uuid::new_v4());
            let app = router(AgentConfig {
                root: root.path().to_path_buf(),
                append_token: append.clone(),
                admin_token: admin.clone(),
                max_bytes: agent::DEFAULT_MAX_BYTES,
                max_snapshots: agent::DEFAULT_MAX_SNAPSHOTS,
                keep_n: Some(1),
                qualification: None,
            })
            .unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handle = tokio::spawn(async move { axum::serve(listener, app).await });
            Env {
                base_url: format!("http://{addr}"),
                append,
                admin,
                verifier: String::new(),
                cfg: config_fixture(),
                root: root.path().to_path_buf(),
                root_keep: Some(root),
                handle: Some(handle),
            }
        };
        let caps = BackupClient::new(&legacy_env.base_url, &legacy_env.append)
            .discover_capabilities()
            .await
            .unwrap();
        assert_eq!(caps.protocol_version, 0);
        assert_eq!(caps.mode, "CONSERVATIVE_NO_PRUNE");

        // Legacy v3 push readable UNQUALIFIED, and keep_n NEVER
        // auto-prunes on commit (new binary semantics).
        let src = qualified_source(2);
        let v3_root = tempfile::tempdir().unwrap();
        let lease = medical_db::ownership::try_acquire_shared(src.data.path()).unwrap();
        let v3 = build_snapshot(
            &BuildOptions {
                db_path: src.db_path.clone(),
                recordings_dir: src.recordings.clone(),
                keystore_path: None,
                dest_dir: v3_root.path().to_path_buf(),
                db_key: src.db_key,
                wrapping_key: WRAPPING,
                staging: snapshot::StagingMode::Hardlink,
                scope: coverage::BackupScope::Device,
                staging_root: None,
                capacity_probe: None,
                capture_observer: None,
            },
            &lease,
        )
        .unwrap();
        drop(lease);
        assert!(v3.version < 4);
        let lc = BackupClient::new(&legacy_env.base_url, &legacy_env.append);
        for _ in 0..3 {
            let d = v3_root.path().join(&v3.snapshot_id);
            let r = lc.push_snapshot(&d, None, &WRAPPING).await;
            match r {
                Ok(_) => break,
                Err(_) => continue, // re-push attempts of the SAME id: 200 exact-retry
            }
        }
        // Three DISTINCT legacy commits: build two more v3 snapshots.
        let mut ids = vec![v3.snapshot_id.clone()];
        for _ in 0..2 {
            let lease = medical_db::ownership::try_acquire_shared(src.data.path()).unwrap();
            let another = build_snapshot(
                &BuildOptions {
                    db_path: src.db_path.clone(),
                    recordings_dir: src.recordings.clone(),
                    keystore_path: None,
                    dest_dir: v3_root.path().to_path_buf(),
                    db_key: src.db_key,
                    wrapping_key: WRAPPING,
                    staging: snapshot::StagingMode::Hardlink,
                    scope: coverage::BackupScope::Device,
                    staging_root: None,
                    capacity_probe: None,
                    capture_observer: None,
                },
                &lease,
            )
            .unwrap();
            drop(lease);
            let d = v3_root.path().join(&another.snapshot_id);
            lc.push_snapshot(&d, None, &WRAPPING).await.unwrap();
            ids.push(another.snapshot_id);
        }
        assert_eq!(ids.len(), 3);
        for id in &ids {
            assert!(
                legacy_env.root.join(id).exists(),
                "keep_n must never auto-prune on commit (all 3 remain)"
            );
        }
        // Readable: pull the newest legacy snapshot + verify.
        let pulled = tempfile::tempdir().unwrap();
        let local = lc
            .pull_snapshot(Some(&ids[2]), pulled.path(), &WRAPPING)
            .await
            .expect("legacy pull");
        assert!(snapshot::verify_snapshot(&local, &WRAPPING).is_ok());
        // Context commit to a cfg-None agent refuses.
        {
            use reqwest::Client;
            let http = Client::new();
            let body = serde_json::json!({
                "snapshot_id": "snap-ctx-1",
                "version": 4,
                "created_at": "2026-01-01T00:00:00Z",
                "file_count": 1, "total_bytes": 1, "recording_count": 1,
                "hmac_tag": "00",
                "blobs": ["a".repeat(64)],
                "qualification_context": {
                    "protocol_version": 1,
                    "target_id": Uuid::new_v4().to_string(),
                    "recovery_domain": "ab".repeat(32),
                    "key_epoch": 1
                }
            });
            let r = http
                .post(format!(
                    "{}/v1/snapshots/snap-ctx-1/commit",
                    legacy_env.base_url
                ))
                .bearer_auth(&legacy_env.append)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 409, "context commit on cfg-None agent refuses");
        }
        legacy_env.shutdown().await;

        // Qualified agent: context mismatch refuses; old/future/404
        // capability targets are checked BEFORE qualification traffic.
        let mut env = spawn_qualified_default(None).await;
        {
            let src2 = qualified_source(2);
            let built = tempfile::tempdir().unwrap();
            let snap = build_v4(&src2, built.path());
            let d = built.path().join(&snap.snapshot_id);
            let mut wrong = context_for(&env.cfg);
            wrong.target_id = Uuid::new_v4().to_string();
            let r = append_client(&env)
                .push_snapshot_qualified(&d, None, &WRAPPING, &wrong)
                .await;
            assert!(r.is_err(), "context mismatch must refuse");
        }
        // Stub target advertising a FUTURE protocol: refused without upload.
        {
            let stub = stub_capability_server(2, "QUALIFIED_V1").await;
            let c = BackupClient::qualified_loopback_test(&stub.0, "tok").unwrap();
            let ctx = context_for(&env.cfg);
            let r = c
                .push_snapshot_qualified(Path::new("/nonexistent"), None, &WRAPPING, &ctx)
                .await;
            assert!(r.is_err());
            let err = format!("{r:?}");
            assert!(
                err.contains("not supported"),
                "future protocol refused: {err}"
            );
            stub.1.abort();
        }
        // Stub target with 404 capabilities: refused before upload.
        {
            let stub = stub_404_server().await;
            let c = BackupClient::qualified_loopback_test(&stub.0, "tok").unwrap();
            let ctx = context_for(&env.cfg);
            let r = c
                .push_snapshot_qualified(Path::new("/nonexistent"), None, &WRAPPING, &ctx)
                .await;
            assert!(r.is_err());
            stub.1.abort();
        }
        env.shutdown().await;
    }

    /// Minimal stub capabilities server (future/old protocol gate tests).
    async fn stub_capability_server(
        protocol_version: u32,
        mode: &'static str,
    ) -> (String, tokio::task::JoinHandle<Result<(), std::io::Error>>) {
        let app = axum::Router::new().route(
            "/v1/retention/capabilities",
            axum::routing::get(move || async move {
                axum::Json(serde_json::json!({
                    "protocol_version": protocol_version,
                    "target_id": "0f0e0d0c-0b0a-4901-8201-030405060708",
                    "recovery_domain": "ab".repeat(32),
                    "key_epoch": 1,
                    "verifier_epoch": 1,
                    "allowed_scopes": ["DEVICE"],
                    "mode": mode,
                    "anchors": []
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, app).await });
        (format!("http://{addr}"), handle)
    }

    async fn stub_404_server() -> (String, tokio::task::JoinHandle<Result<(), std::io::Error>>) {
        let app = axum::Router::new().route(
            "/v1/retention/capabilities",
            axum::routing::get(|| async { axum::http::StatusCode::NOT_FOUND }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move { axum::serve(listener, app).await });
        (format!("http://{addr}"), handle)
    }
}

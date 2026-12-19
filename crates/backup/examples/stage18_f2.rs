//! Bounded, synthetic, encrypted file-backed F2 benchmark. No services or keys
//! outside this fixture. Usage: cargo run --example stage18_f2 -p medical-backup -- <NEW_DIR>
use medical_backup::{
    coverage::BackupScope,
    snapshot::{BuildOptions, StagingMode, build_snapshot, extract_payloads, verify_restored_tree},
};
use medical_core::types::recording::Recording;
use medical_db::{
    Connection, ContentSyncRepo, DbPool,
    audio_artifacts::{AudioArtifactsRepo, AudioObligation},
    cleanup_intent::{CleanupIntent, CleanupTarget},
    content_edit::{EditOperation, EditReceipt, EditReceiptRepo, ReceiptOutcome},
    content_identity::{ContentField, ContentIdentityRepo},
    durability::DurabilityPolicy,
    generated_drafts::{ConflictReason, GeneratedDraftsRepo, NewGeneratedDraft},
    migrations::MigrationEngine,
    pool::create_pool_with_durability,
    recordings::RecordingsRepo,
};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Barrier},
    time::Instant,
};
use uuid::Uuid;
const KEY: [u8; 32] = [0x18; 32];
const WRAP: [u8; 32] = [0x81; 32];
const SEED: u64 = 1803014;
const CLOCK: &str = "2026-01-01T00:00:00Z";
fn id(n: u128) -> Uuid {
    Uuid::from_u128(0x18000000000040008000000000000000 | n)
}
fn observe(conn: &Connection) -> Value {
    json!({"journal_mode":conn.query_row("PRAGMA journal_mode",[],|r|r.get::<_,String>(0)).unwrap(),
      "synchronous":conn.query_row("PRAGMA synchronous",[],|r|r.get::<_,i64>(0)).unwrap(),
      "foreign_keys":conn.query_row("PRAGMA foreign_keys",[],|r|r.get::<_,i64>(0)).unwrap(),
      "busy_timeout":conn.query_row("PRAGMA busy_timeout",[],|r|r.get::<_,i64>(0)).unwrap(),
      "cipher_version":conn.query_row("PRAGMA cipher_version",[],|r|r.get::<_,String>(0)).unwrap()})
}
fn fixture(root: &Path, policy: DurabilityPolicy) -> DbPool {
    std::fs::create_dir(root).unwrap();
    std::fs::create_dir(root.join("recordings")).unwrap();
    let pool = create_pool_with_durability(&root.join("medical.db"), Some(KEY), policy).unwrap();
    let conn = pool.get().unwrap();
    MigrationEngine::migrate(&conn).unwrap();
    for n in 1..=10 {
        let mut rec = Recording::new("SYNTHETIC_E18.wav", root.join("recordings/absent.wav"));
        rec.id = id(n);
        rec.metadata = json!({});
        rec.created_at = CLOCK.parse().unwrap();
        rec.updated_at = Some(rec.created_at);
        RecordingsRepo::insert(&conn, &rec).unwrap();
        AudioArtifactsRepo::apply_remote_declaration(
            &conn,
            &rec.id,
            AudioObligation::ExplicitNone,
            None,
        )
        .unwrap();
    }
    assert_ne!(
        &std::fs::read(root.join("medical.db")).unwrap()[..16],
        b"SQLite format 3\0"
    );
    drop(conn);
    pool
}
fn edit(conn: &Connection, n: u128) -> medical_db::DbResult<()> {
    let tx = medical_db::unchecked_transaction_immediate(conn)?;
    let rec = id(1);
    let identity = ContentIdentityRepo::advance_in_tx(&tx, &rec, ContentField::SoapNote)?;
    let value = format!("SYNTHETIC_E18_SEED_{SEED}_VALUE_{n}");
    assert_eq!(
        tx.execute(
            "UPDATE recordings SET soap_note=?1 WHERE id=?2",
            rusqlite::params![value, rec.to_string()]
        )?,
        1
    );
    ContentSyncRepo::upsert_revision(&tx, &rec, "soap_note", CLOCK, Some("synthetic"))?;
    EditReceiptRepo::insert_in_tx(
        &tx,
        &EditReceipt {
            operation: EditOperation {
                operation_id: id(1000 + n),
                app_epoch: id(800),
                session_id: id(801),
                recording_id: rec,
                incarnation: identity.incarnation,
                field: ContentField::SoapNote,
                sequence: n as i64 + 1,
                expected_generation: identity.generation - 1,
            },
            value_digest: EditOperation::value_digest(&value),
            result_generation: identity.generation,
            outcome: ReceiptOutcome::Applied,
        },
    )?;
    tx.commit()?;
    Ok(())
}
fn ten_rows(conn: &Connection, n: u128) -> medical_db::DbResult<()> {
    let tx = medical_db::unchecked_transaction_immediate(conn)?;
    for rec in 1..=9 {
        assert_eq!(tx.execute("UPDATE recordings SET metadata=json_set(metadata,'$.synthetic_counter',?1) WHERE id=?2",rusqlite::params![n as i64,id(rec).to_string()])?,1);
    }
    let s = ContentIdentityRepo::snapshot(&tx, &id(10))?;
    GeneratedDraftsRepo::insert_in_tx(
        &tx,
        &NewGeneratedDraft {
            job_id: id(2000 + n),
            recording_id: id(10),
            incarnation: s.incarnation,
            field: ContentField::SoapNote,
            doc_type: "soap".into(),
            body: format!("SYNTHETIC_E18_DRAFT_{SEED}_{n}"),
            bound_metadata_json: "{}".into(),
            captured_target_generation: 0,
            captured_inputs_json: "{}".into(),
            observed_target_generation: 0,
            provider_name: "synthetic".into(),
            model_name: "synthetic".into(),
            conflict_reason: ConflictReason::FrontierDirtyOrUncertain,
            created_at: CLOCK.parse().unwrap(),
        },
    )?;
    tx.commit()?;
    Ok(())
}
fn outbox(conn: &Connection, n: u128) -> medical_db::DbResult<()> {
    let tx = medical_db::unchecked_transaction_immediate(conn)?;
    let mut queue = ContentSyncRepo::get_pending_file_removals(&tx)?;
    queue.push(CleanupIntent {
        intent_id: format!("intent:{}", id(3000 + n)),
        recording_id: Some(id(1)),
        path: format!("/SYNTHETIC_E18_MISSING/{n}.wav"),
        generation: None,
        target: CleanupTarget::Unbound,
        authorized_evidence: None,
    });
    ContentSyncRepo::set_pending_file_removals(&tx, &queue)?;
    tx.commit()?;
    Ok(())
}
fn operation(conn: &Connection, profile: &str, n: u128) -> medical_db::DbResult<()> {
    match profile {
        "recording_edit_receipt" | "two_competing_writers" => edit(conn, n),
        "ten_row_draft_metadata" => ten_rows(conn, n),
        "cleanup_outbox" => outbox(conn, n),
        _ => unreachable!(),
    }
}
fn samples(conn: &Connection, profile: &str, start: u128, count: usize) -> Vec<Value> {
    (0..count).map(|i| {let n=start+i as u128;let clock=Instant::now();let result=operation(conn,profile,n);let ns=clock.elapsed().as_nanos() as u64;
        // Keep failures as samples, never retry/drop tails from the distribution.
        json!({"operation":n,"latency_ns":ns,"committed":result.is_ok(),"error_category":if result.is_ok(){None}else{Some("transaction_refused")}})
    }).collect()
}
fn verify(conn: &Connection, profile: &str) {
    assert_eq!(
        MigrationEngine::current_version(conn).unwrap(),
        medical_db::migrations::all_migrations()
            .last()
            .unwrap()
            .version
    );
    assert_eq!(
        conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert!(
        !conn
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert_eq!(RecordingsRepo::count(conn).unwrap(), 10);
    match profile {
        "recording_edit_receipt" | "two_competing_writers" => {
            assert_eq!(EditReceiptRepo::find_all(conn).unwrap().len(), 120);
            let generation:i64=conn.query_row("SELECT generation FROM recording_field_mutations WHERE recording_id=?1 AND field='soap_note'",[id(1).to_string()],|r|r.get(0)).unwrap();
            assert_eq!(generation, 120);
            let text = RecordingsRepo::get_by_id(conn, &id(1))
                .unwrap()
                .soap_note
                .unwrap();
            assert!(text.starts_with("SYNTHETIC_E18_SEED_"));
        }
        "ten_row_draft_metadata" => {
            assert_eq!(
                GeneratedDraftsRepo::count_unapplied(conn, &id(10)).unwrap(),
                120
            );
            let bodies:i64=conn.query_row("SELECT count(*) FROM recording_generated_drafts WHERE body LIKE 'SYNTHETIC_E18_DRAFT_%'",[],|r|r.get(0)).unwrap();
            assert_eq!(bodies, 120);
            let n:i64=conn.query_row("SELECT count(*) FROM recordings WHERE json_extract(metadata,'$.synthetic_counter')=119",[],|r|r.get(0)).unwrap();
            assert_eq!(n, 9);
        }
        "cleanup_outbox" => assert_eq!(
            ContentSyncRepo::get_pending_file_removals(conn)
                .unwrap()
                .len(),
            120
        ),
        _ => unreachable!(),
    }
}
fn bench(root: &Path, profile: &str, policy: DurabilityPolicy, repeat: usize) -> Value {
    let pool = fixture(root, policy);
    let conn = pool.get().unwrap();
    let observation = observe(&conn);
    assert_eq!(observation["synchronous"], policy.synchronous());
    assert_eq!(observation["journal_mode"], "wal");
    let warmup = samples(&conn, profile, 0, 20);
    std::fs::write(
        root.join("warmup-samples.json"),
        serde_json::to_vec(&warmup).unwrap(),
    )
    .unwrap();
    assert!(warmup.iter().all(|s| s["committed"] == true));
    drop(conn);
    let begin = Instant::now();
    let (raw, connections) = if profile == "two_competing_writers" {
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|writer| {
                let pool = pool.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let conn = pool.get().unwrap();
                    let observed = observe(&conn);
                    barrier.wait();
                    (
                        samples(&conn, "two_competing_writers", 20 + writer * 50, 50),
                        observed,
                    )
                })
            })
            .collect();
        let mut rows = Vec::new();
        let mut observed = Vec::new();
        for h in handles {
            let (mut r, o) = h.join().unwrap();
            rows.append(&mut r);
            observed.push(o);
        }
        (rows, observed)
    } else {
        let conn = pool.get().unwrap();
        (samples(&conn, profile, 20, 100), vec![observe(&conn)])
    };
    let elapsed = begin.elapsed().as_nanos() as u64;
    std::fs::write(
        root.join("measured-samples.json"),
        serde_json::to_vec(&raw).unwrap(),
    )
    .unwrap();
    assert_eq!(raw.len(), 100);
    assert!(raw.iter().all(|s| s["committed"] == true));
    let conn = pool.get().unwrap();
    verify(&conn, profile);
    let cipher = observe(&conn)["cipher_version"].clone();
    drop(conn);
    drop(pool);
    let mut latencies: Vec<u64> = raw
        .iter()
        .map(|s| s["latency_ns"].as_u64().unwrap())
        .collect();
    latencies.sort_unstable();
    json!({"workload":profile,"policy":policy,"connection_role":"writer_pool","repeat":repeat,"seed":SEED,"warmup_operations":20,"warmup_samples":warmup,"measured_successful_commits":100,"transaction_count":120,"samples":raw,"unit":"nanoseconds","elapsed_ns":elapsed,"throughput_commits_per_second":100.0/(elapsed as f64/1e9),"p50_ns":latencies[49],"p95_ns":latencies[94],"p99_ns":latencies[98],"percentile_method":"nearest_rank","errors":0,"refusals":0,"pragma_before":observation,"writer_connections":connections,"cipher_version":cipher,"correctness_verified":true})
}
fn backup(root: &Path, policy: DurabilityPolicy) -> Value {
    let pool = fixture(&root.join("source"), policy);
    let source = root.join("source");
    {
        let conn = pool.get().unwrap();
        for n in 0..20 {
            ten_rows(&conn, n).unwrap();
        }
    }
    let writer = observe(&pool.get().unwrap());
    drop(pool);
    let readonly = Connection::open_with_flags(
        source.join("medical.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    medical_db::encryption::apply_pragma_key(&readonly, &KEY).unwrap();
    let reader = observe(&readonly);
    assert!(
        readonly
            .execute("UPDATE recordings SET filename='SYNTHETIC'", [])
            .is_err()
    );
    drop(readonly);
    let lease = medical_db::ownership::try_acquire_shared(&source).unwrap();
    let dest = root.join("snapshots");
    std::fs::create_dir(&dest).unwrap();
    let clock = Instant::now();
    let receipt = build_snapshot(
        &BuildOptions {
            db_path: source.join("medical.db"),
            recordings_dir: source.join("recordings"),
            keystore_path: None,
            dest_dir: dest.clone(),
            db_key: KEY,
            wrapping_key: WRAP,
            staging: StagingMode::PrivateCopy,
            scope: BackupScope::Device,
            staging_root: None,
            capacity_probe: None,
            capture_observer: None,
        },
        &lease,
    )
    .unwrap();
    let capture_ns = clock.elapsed().as_nanos();
    assert!(receipt.coverage_summary.as_ref().unwrap().qualifies());
    let restore = root.join("restored");
    std::fs::create_dir(&restore).unwrap();
    let clock = Instant::now();
    let extracted = extract_payloads(&dest.join(receipt.snapshot_id), &WRAP, &restore).unwrap();
    let verified = verify_restored_tree(
        &restore,
        &WRAP,
        KEY,
        &extracted.manifest,
        &extracted.summary,
    );
    assert!(verified.passed, "synthetic verifier failure");
    assert_eq!(verified.rows_fully_read, 10);
    let verify_ns = clock.elapsed().as_nanos();
    // Observe the same keyed raw-open constructor used by the existing
    // noninitializing restored verifier, on its disposable output only.
    let verifier_probe = Connection::open(restore.join("medical.db")).unwrap();
    medical_db::encryption::apply_pragma_key(&verifier_probe, &KEY).unwrap();
    let verifier_pragmas = observe(&verifier_probe);
    drop(verifier_probe);
    let conn = Connection::open_with_flags(
        restore.join("medical.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    medical_db::encryption::apply_pragma_key(&conn, &KEY).unwrap();
    let drafts:i64=conn.query_row("SELECT count(*) FROM recording_generated_drafts WHERE body LIKE 'SYNTHETIC_E18_DRAFT_%'",[],|r|r.get(0)).unwrap();
    assert_eq!(drafts, 20);
    json!({"source_writer_policy":policy,"writer_pragmas":writer,"source_reader_pragmas":reader,"restored_verifier_constructor_probe":verifier_pragmas,"source_reader_write_refused":true,"capture_count":1,"capture_ns":capture_ns,"verify_count":1,"verify_ns":verify_ns,"fully_read_recordings":verified.rows_fully_read,"drafts_read_back":drafts,"passed":verified.passed,"limitation":"reader synchronous is not source write durability; verifier opens disposable restored copies using existing nonmigrating path; constructor probe is not per-helper instrumentation"})
}
fn main() {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .expect("new synthetic output directory required"),
    );
    assert!(!root.exists(), "destination must not exist");
    std::fs::create_dir_all(&root).unwrap();
    let mut results = Vec::new();
    let mut backups = Vec::new();
    let mut partial = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("raw-workloads.jsonl"))
        .unwrap();
    for (p, policy) in [
        ("normal", DurabilityPolicy::WalNormal),
        ("full", DurabilityPolicy::WalFull),
    ] {
        for profile in [
            "recording_edit_receipt",
            "ten_row_draft_metadata",
            "cleanup_outbox",
            "two_competing_writers",
        ] {
            for repeat in 0..3 {
                let result = bench(
                    &root.join(format!("{p}-{profile}-{repeat}")),
                    profile,
                    policy,
                    repeat,
                );
                writeln!(partial, "{result}").unwrap();
                partial.sync_all().unwrap();
                results.push(result);
            }
        }
        let dir = root.join(format!("backup-{p}"));
        std::fs::create_dir(&dir).unwrap();
        backups.push(backup(&dir, policy));
    }
    println!(
        "{}",
        json!({"schema_version":"stage18_benchmark/v1","seed":SEED,"workloads":results,"backup_verifier":backups,"measured_successful_commits":2400,"warmup_commits":480,"unit":"nanoseconds","limitations":["synthetic fixed-key fixture only","logical fixture values deterministic; repository incarnation/draft UUIDs are random identifiers","filesystem elapsed time is NOT process-crash or power-loss or hardware durability proof","no latency/default policy accepted"]})
    );
}

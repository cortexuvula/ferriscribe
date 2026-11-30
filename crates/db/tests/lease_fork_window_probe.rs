#![cfg(unix)]
//! DB-07 fork-window reproducer for the transient `lease after release:
//! AlreadyHeld` (t_a5d5f356, round 2 — retained per review3502).
//!
//! Mechanism under test: `DataDirLease` is an `fs2` `flock` on the open
//! file DESCRIPTION with a deliberately close-only `Drop`. A `fork` that
//! lands while a lease is held duplicates the locked description into
//! the child; FD_CLOEXEC only closes the inherited fd at EXEC, so the
//! parent's close-only drop cannot release the flock until the child
//! execs. An immediate reacquire inside that fork→exec window is
//! refused with `AlreadyHeld` — the transient observed in
//! `ownership::tests::exclusive_excludes_exclusive` (parent run3482 at
//! exact head 63431242; codie review3490 run4 at base 4e136cd2).
//!
//! This probe is deliberately standalone: it builds against the
//! UNMODIFIED `medical-db` lease implementation, so the same file runs
//! at any pinned revision. The round-2 matched rate evidence ran
//! byte-identical copies (sha256 recorded in the receipts) in clean
//! checkouts of both `63431242` and `1487d49e`. Round 1 used a
//! temporary, unretained copy of this fixture (flagged by review3502);
//! this tracked file is the reconstruction — round-2 receipts supersede
//! the round-1 numbers.
//!
//! The probes serialize on one mutex: the serial control must not
//! observe fork windows opened by the sustained-race probe in the same
//! process, and the deterministic probe needs a quiescent process.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use medical_db::ownership::{DataDirLease, LeaseMode, OwnershipError, try_acquire_exclusive};

/// Probes fork, park and race; serialize them within this binary.
static PROBE_SERIAL: Mutex<()> = Mutex::new(());

fn lock_probes() -> MutexGuard<'static, ()> {
    PROBE_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Bounded reacquire with the suite helper's policy (t_a5d5f356): retry
/// only `AlreadyHeld`, 10 ms cadence, 5 s deadline — a genuinely stuck
/// lease surfaces the real error instead of hanging.
fn reacquire_bounded(dir: &Path) -> Result<DataDirLease, OwnershipError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match try_acquire_exclusive(dir, LeaseMode::AppOwner) {
            Err(OwnershipError::AlreadyHeld) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            outcome => return outcome,
        }
    }
}

/// Deterministic mechanism proof: while a forked, PARKED pre-exec child
/// holds the inherited description, the parent's close-only drop leaves
/// the flock held (an immediate reacquire is REFUSED); after the child
/// is released and execs (FD_CLOEXEC closes the inherited reference),
/// the reacquire succeeds.
#[test]
fn probe_fork_park_window_blocks_close_only_release() {
    use std::os::unix::process::CommandExt;

    let _serial = lock_probes();
    let dir = tempfile::tempdir().expect("probe dir");
    let first = try_acquire_exclusive(dir.path(), LeaseMode::AppOwner).expect("first lease");

    // `go`: child → parent "forked, pre-exec" byte.
    // `park`: parent → child release byte.
    let mut fds = [0i32; 4]; // go_rd, go_wr, park_rd, park_wr
    unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0, "go pipe");
        assert_eq!(libc::pipe(fds.as_mut_ptr().add(2)), 0, "park pipe");
    }
    let (go_rd, go_wr, park_rd, park_wr) = (fds[0], fds[1], fds[2], fds[3]);

    // RAII: idempotently release the child, join and reap the spawner,
    // then close every parent endpoint — on every path.
    struct ProbeFixture {
        go_rd: i32,
        go_wr: i32,
        park_rd: i32,
        park_wr: i32,
        spawner: Option<std::thread::JoinHandle<std::process::Child>>,
    }
    impl ProbeFixture {
        fn release_child(&self) {
            unsafe {
                let _ = libc::write(self.park_wr, b"x".as_ptr().cast(), 1);
            }
        }
    }
    impl Drop for ProbeFixture {
        fn drop(&mut self) {
            // Panic-safe: un-park BEFORE closing — a still-parked child
            // would hold every description it inherited hostage.
            self.release_child();
            if let Some(spawner) = self.spawner.take()
                && let Ok(mut child) = spawner.join()
            {
                let _ = child.kill();
                let _ = child.wait();
            }
            unsafe {
                libc::close(self.go_rd);
                libc::close(self.go_wr);
                libc::close(self.park_rd);
                libc::close(self.park_wr);
            }
        }
    }

    // The child parks pre-exec (read on the park pipe) after signaling
    // the fork. It closes its OWN park write end before parking, so
    // parent death ⇒ EOF ⇒ the child exits through the pre_exec error
    // path, never an immortal child. The spawn runs on a helper thread
    // because Command::spawn blocks its calling thread until exec.
    let spawner = std::thread::spawn(move || {
        let mut cmd = std::process::Command::new("/usr/bin/true");
        unsafe {
            cmd.pre_exec(move || {
                // Async-signal-safe: write, close, read only.
                if libc::write(go_wr, b"f".as_ptr().cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::close(park_wr) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut byte = [0u8; 1];
                if libc::read(park_rd, byte.as_mut_ptr().cast(), 1) != 1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn().expect("spawn parked probe child")
    });
    let mut fixture = ProbeFixture {
        go_rd,
        go_wr,
        park_rd,
        park_wr,
        spawner: Some(spawner),
    };

    // Fork provably happened and the child is parked (poll, bounded).
    let mut pfd = libc::pollfd {
        fd: go_rd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pfd, 1, 30_000) };
    assert_eq!(ready, 1, "probe fork signal within 30s (poll)");
    let mut signal = [0u8; 1];
    unsafe {
        assert_eq!(
            libc::read(go_rd, signal.as_mut_ptr().cast(), 1),
            1,
            "go byte"
        );
    }

    // Close-only drop with the child parked pre-exec.
    drop(first);
    let blocked = try_acquire_exclusive(dir.path(), LeaseMode::AppOwner);
    assert!(
        matches!(blocked, Err(OwnershipError::AlreadyHeld)),
        "MECHANISM: close-only drop must keep the flock held while a parked, \
         pre-exec child holds the inherited description: {blocked:?}"
    );

    // Release the child: it execs, FD_CLOEXEC closes the inherited
    // reference, and the bounded reacquire must succeed.
    fixture.release_child();
    reacquire_bounded(dir.path()).expect("MECHANISM: reacquire after child exec");
    let mut child = fixture
        .spawner
        .take()
        .expect("spawner thread")
        .join()
        .expect("spawner must not panic");
    let status = child.wait().expect("probe child exit");
    assert!(status.success(), "probe child exit: {status:?}");
}

/// Control (falsification): without any fork source in the process, the
/// serial acquire / close-only drop / immediate reacquire sequence NEVER
/// fails — the transient needs the fork→exec window, not close-release
/// semantics alone.
#[test]
fn probe_serial_reacquire_never_fails_without_forks() {
    let _serial = lock_probes();
    let dir = tempfile::tempdir().expect("probe dir");
    for i in 0..500u32 {
        let lease = try_acquire_exclusive(dir.path(), LeaseMode::AppOwner)
            .unwrap_or_else(|e| panic!("iteration {i}: first acquire failed: {e:?}"));
        drop(lease);
        let reacquired = try_acquire_exclusive(dir.path(), LeaseMode::AppOwner)
            .unwrap_or_else(|e| panic!("iteration {i}: immediate reacquire failed: {e:?}"));
        drop(reacquired);
    }
}

/// Sustained race against a real spawn source (the suite's adjacency): a
/// helper thread continuously spawns short-lived children — each spawn
/// opens a natural fork→exec window that duplicates whatever lease the
/// main loop holds — while the loop repeats the failing test's exact
/// acquire / close-only drop / immediate-reacquire sequence. Every
/// immediate-reacquire refusal is the exact suite symptom.
///
/// This probe MEASURES: the rate is load- and scheduling-dependent by
/// design, so symptoms do not fail the test — the counters and the
/// per-symptom lines are the receipt.
#[test]
fn probe_concurrent_spawn_races_reacquire() {
    let _serial = lock_probes();
    let dir = tempfile::tempdir().expect("probe dir");

    let stop = Arc::new(AtomicBool::new(false));
    let spawns = Arc::new(AtomicU64::new(0));
    let spawn_failures = Arc::new(AtomicU64::new(0));
    let spawner = {
        let stop = Arc::clone(&stop);
        let spawns = Arc::clone(&spawns);
        let spawn_failures = Arc::clone(&spawn_failures);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match std::process::Command::new("/usr/bin/true").spawn() {
                    Ok(mut child) => {
                        let _ = child.wait();
                        spawns.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        // Fork pressure can transiently refuse; keep going.
                        spawn_failures.fetch_add(1, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            }
        })
    };

    // Panic-safe: stop and join the spawner on any unwind, or it would
    // fork forever and poison the process.
    struct StopSpawner(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
    impl Drop for StopSpawner {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            if let Some(handle) = self.1.take() {
                let _ = handle.join();
            }
        }
    }
    let mut stop_guard = StopSpawner(Arc::clone(&stop), Some(spawner));

    let duration = Duration::from_secs(20);
    let start = Instant::now();
    let mut iterations: u64 = 0;
    let mut reacquire_refusals: u64 = 0;
    let mut first_acquire_retries: u64 = 0;
    while start.elapsed() < duration {
        let lease = match try_acquire_exclusive(dir.path(), LeaseMode::AppOwner) {
            Ok(lease) => lease,
            Err(OwnershipError::AlreadyHeld) => {
                // A lingering window from the previous iteration refused
                // the first acquire too — bounded retry, then continue.
                first_acquire_retries += 1;
                reacquire_bounded(dir.path()).expect("first acquire after bounded retry")
            }
            Err(other) => panic!("unexpected first-acquire error: {other:?}"),
        };
        drop(lease); // close-only release
        match try_acquire_exclusive(dir.path(), LeaseMode::AppOwner) {
            Ok(_) => {}
            Err(OwnershipError::AlreadyHeld) => {
                reacquire_refusals += 1;
                eprintln!("SYMPTOM at iteration {iterations}: lease after release: AlreadyHeld");
            }
            Err(other) => panic!("unexpected reacquire error: {other:?}"),
        }
        iterations += 1;
    }
    stop_guard.0.store(true, Ordering::Relaxed);
    let handle = stop_guard.1.take();
    if let Some(handle) = handle {
        let _ = handle.join();
    }
    println!(
        "SUMMARY: iterations={iterations} reacquire_already_held={reacquire_refusals} \
         first_acquire_retries={first_acquire_retries} spawns={} spawn_failures={} \
         duration_ms={}",
        spawns.load(Ordering::Relaxed),
        spawn_failures.load(Ordering::Relaxed),
        start.elapsed().as_millis()
    );
}

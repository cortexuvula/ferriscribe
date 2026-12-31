//! Shared SSE reconnect-gate loop for office-server sync subscribers.
//!
//! Consolidates the reconnect-gate, cancellation, and exponential-backoff loop
//! shared by `commands::conditions`, `commands::user_dictionary`, and
//! `commands::content_sync`:
//!
//! - Re-evaluates the pairing + opt-in gate on EVERY reconnect so an unpair,
//!   revoked bearer token, or disabled sync setting exits cleanly instead of
//!   401-looping forever with stale subscribe-time credentials.
//! - Replaces any prior subscriber token atomically via
//!   [`crate::commands::swap_sse_cancel_token`] so repeated component mounts
//!   never leak eternal tasks.
//! - Interrupts both live streams and backoff sleeps immediately on
//!   cancellation.
//! - Logs only static labels and PHI-safe error discriminants.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tauri::Emitter;
use tokio_util::sync::CancellationToken;

use medical_core::error::AppResult;

use crate::commands::sharing::PairedConnection;
use crate::office_api_client::SseEventStream;

const INITIAL_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Pure reconnect-gate outcome for vocab-port SSE subscribers.
///
/// Continue with the re-resolved `(PairedConnection, bearer)` only while every
/// gate holds; exit cleanly the moment any fails.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SseReconnectDecision {
    Continue(PairedConnection, String),
    Stop,
}

/// Evaluate whether a vocab-port SSE subscriber (condition chips or user
/// dictionary) should continue connecting or exit cleanly.
pub(crate) fn vocab_port_sse_gate(
    sync_enabled: bool,
    paired: Option<PairedConnection>,
    bearer: Option<String>,
) -> SseReconnectDecision {
    if !sync_enabled {
        return SseReconnectDecision::Stop;
    }
    let Some(conn) = paired else {
        return SseReconnectDecision::Stop;
    };
    if conn.ports.vocab.is_none() {
        return SseReconnectDecision::Stop;
    }
    match bearer {
        Some(bearer) => SseReconnectDecision::Continue(conn, bearer),
        None => SseReconnectDecision::Stop,
    }
}

/// Static configuration for [`start_sse_subscriber`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct SseSubscriberConfig {
    /// Human/log label for tracing messages (e.g. `"condition chip"`, `"dict"`, `"content"`).
    pub label: &'static str,
    /// Tauri event name emitted on each `data: changed` notification.
    pub event_name: &'static str,
    /// Mutex label for [`crate::commands::swap_sse_cancel_token`].
    pub cancel_slot_label: &'static str,
}

/// Start (or replace / cancel) a long-lived SSE subscriber task.
///
/// 1. Evaluates `resolve_target` once up front: if `None`, cancels any
///    existing subscriber in `cancel_slot` and returns `Ok(())` without
///    spawning a task.
/// 2. Installs a fresh [`CancellationToken`] in `cancel_slot`, cancelling any
///    previous subscriber task.
/// 3. Spawns [`run_sse_loop`] emitting `config.event_name` on each change
///    notification.
pub(crate) async fn start_sse_subscriber<
    R: tauri::Runtime,
    ResolveFn,
    ResolveFut,
    ConnectFn,
    ConnectFut,
>(
    app: tauri::AppHandle<R>,
    cancel_slot: &Arc<Mutex<Option<CancellationToken>>>,
    config: SseSubscriberConfig,
    resolve_target: ResolveFn,
    connect: ConnectFn,
) -> AppResult<()>
where
    ResolveFn: Fn() -> ResolveFut + Send + Sync + 'static,
    ResolveFut: Future<Output = Option<(PairedConnection, String)>> + Send + 'static,
    ConnectFn: Fn(PairedConnection, String) -> ConnectFut + Send + Sync + 'static,
    ConnectFut: Future<Output = Option<AppResult<SseEventStream>>> + Send + 'static,
{
    // Pair/unpair holds this boundary while clearing credentials and cancelling
    // subscriber slots. A concurrent mount must not install a fresh live token
    // using the old pairing after unpair has already cancelled the prior one.
    let _mutation = medical_stt_providers::models::cohere_settings_lock().await;
    if resolve_target().await.is_none() {
        return crate::commands::swap_sse_cancel_token(cancel_slot, config.cancel_slot_label, None);
    }

    let cancel_token = CancellationToken::new();
    crate::commands::swap_sse_cancel_token(
        cancel_slot,
        config.cancel_slot_label,
        Some(cancel_token.clone()),
    )?;

    let event_name = config.event_name;
    tokio::spawn(run_sse_loop(
        cancel_token,
        config.label,
        INITIAL_BACKOFF,
        MAX_BACKOFF,
        resolve_target,
        connect,
        move || {
            let _ = app.emit(event_name, ());
        },
    ));
    Ok(())
}

/// Core reconnect-gate loop, factored out of [`start_sse_subscriber`] so its
/// gate exit, cancellation, and backoff semantics can be unit-tested without a
/// Tauri runtime.
async fn run_sse_loop<ResolveFn, ResolveFut, ConnectFn, ConnectFut, OnChange>(
    cancel_token: CancellationToken,
    label: &'static str,
    initial_backoff: Duration,
    max_backoff: Duration,
    resolve_target: ResolveFn,
    connect: ConnectFn,
    on_change: OnChange,
) where
    ResolveFn: Fn() -> ResolveFut + Send + Sync + 'static,
    ResolveFut: Future<Output = Option<(PairedConnection, String)>> + Send + 'static,
    ConnectFn: Fn(PairedConnection, String) -> ConnectFut + Send + Sync + 'static,
    ConnectFut: Future<Output = Option<AppResult<SseEventStream>>> + Send + 'static,
    OnChange: Fn() + Send + 'static,
{
    let mut backoff = initial_backoff;
    let mut needs_catchup = false;
    loop {
        if cancel_token.is_cancelled() {
            break;
        }
        // Re-evaluate pairing + opt-in on EVERY reconnect so an unpair,
        // revoked token, or disabled setting exits cleanly instead of
        // 401-looping forever with stale credentials. Race cancellation around
        // both resolve_target() and connect() so a stalled peer or blocking
        // lookup can never hang or leak the subscriber task.
        let target = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => break,
            res = resolve_target() => res,
        };
        let Some((conn, bearer)) = target else {
            tracing::info!(
                subscriber = label,
                "SSE: pairing gate no longer holds; subscriber exiting"
            );
            break;
        };
        let connect_opt = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => break,
            res = connect(conn, bearer) => res,
        };
        let connect_result = match connect_opt {
            Some(res) => res,
            None => {
                needs_catchup = true;
                tracing::warn!(
                    subscriber = label,
                    "SSE subscription target unavailable, retrying"
                );
                tokio::select! {
                    _ = cancel_token.cancelled() => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(max_backoff);
                continue;
            }
        };
        match connect_result {
            Ok(mut stream) => {
                tracing::info!(subscriber = label, "SSE subscription connected");
                backoff = initial_backoff;
                if needs_catchup {
                    // Catch up on any notifications missed while disconnected
                    // or during a failed connect/backoff window.
                    on_change();
                }
                needs_catchup = true;
                loop {
                    // Cancellation must interrupt a healthy stream too — an SSE
                    // connection stays open indefinitely via keep-alives.
                    tokio::select! {
                        _ = cancel_token.cancelled() => break,
                        item = stream.next() => match item {
                            Some(()) => on_change(),
                            None => break,
                        },
                    }
                }
                tracing::info!(subscriber = label, "SSE stream ended, reconnecting");
            }
            Err(e) => {
                needs_catchup = true;
                tracing::warn!(
                    subscriber = label,
                    error_kind = crate::phi_safe_log::app_error_kind(&e),
                    "SSE subscription failed, reconnecting"
                );
            }
        }
        tokio::select! {
            _ = cancel_token.cancelled() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(max_backoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn subscriber_start_waits_for_unpair_mutation_before_resolving() {
        let mutation = medical_stt_providers::models::cohere_settings_lock().await;
        let app = tauri::test::mock_app();
        let slot = Arc::new(Mutex::new(None));
        let slot_for_task = Arc::clone(&slot);
        let resolved = Arc::new(tokio::sync::Notify::new());
        let resolved_for_task = Arc::clone(&resolved);
        let handle = app.handle().clone();
        let start = tokio::spawn(async move {
            start_sse_subscriber(
                handle,
                &slot_for_task,
                SseSubscriberConfig {
                    label: "test",
                    event_name: "test",
                    cancel_slot_label: "test",
                },
                move || {
                    resolved_for_task.notify_one();
                    async { None }
                },
                |_, _| async { panic!("unpaired subscriber must not connect") },
            )
            .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), resolved.notified())
                .await
                .is_err(),
            "subscriber must not capture credentials while unpair is clearing them"
        );
        drop(mutation);
        tokio::time::timeout(Duration::from_secs(2), start)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(slot.lock().unwrap().is_none());
    }

    fn paired_fixture(vocab: Option<u16>) -> PairedConnection {
        PairedConnection {
            lan: Some("192.168.1.10".into()),
            tailscale: None,
            ports: medical_sharing::qr::PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: None,
                omlx: None,
                vocab,
            },
            label: "office".into(),
            tls_fingerprint: None,
        }
    }

    #[test]
    fn vocab_port_sse_gate_decision_matrix() {
        match vocab_port_sse_gate(
            true,
            Some(paired_fixture(Some(11437))),
            Some("bearer".into()),
        ) {
            SseReconnectDecision::Continue(_, bearer) => assert_eq!(bearer, "bearer"),
            SseReconnectDecision::Stop => panic!("a fully-paired client must continue"),
        }
        assert_eq!(
            vocab_port_sse_gate(false, Some(paired_fixture(Some(11437))), Some("b".into())),
            SseReconnectDecision::Stop
        );
        assert_eq!(
            vocab_port_sse_gate(true, None, Some("stale-bearer".into())),
            SseReconnectDecision::Stop
        );
        assert_eq!(
            vocab_port_sse_gate(true, Some(paired_fixture(None)), Some("b".into())),
            SseReconnectDecision::Stop
        );
        assert_eq!(
            vocab_port_sse_gate(true, Some(paired_fixture(Some(11437))), None),
            SseReconnectDecision::Stop
        );
    }

    #[tokio::test]
    async fn run_sse_loop_emits_events_reconnects_and_exits_when_gate_closes() {
        let resolve_calls = Arc::new(AtomicUsize::new(0));
        let emitted = Arc::new(AtomicUsize::new(0));

        let resolve_calls_for_fn = Arc::clone(&resolve_calls);
        let emitted_for_fn = Arc::clone(&emitted);

        let token = CancellationToken::new();
        run_sse_loop(
            token,
            "test",
            Duration::from_millis(5),
            Duration::from_millis(20),
            move || {
                let n = resolve_calls_for_fn.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Some((paired_fixture(Some(11437)), format!("tok-{n}")))
                    } else {
                        // Simulate unpair / sync disabled on 3rd reconnect.
                        None
                    }
                }
            },
            move |_conn, _bearer| async move {
                let stream: SseEventStream = Box::pin(futures_util::stream::iter(vec![(), ()]));
                Some(Ok(stream))
            },
            move || {
                emitted_for_fn.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;

        assert_eq!(
            resolve_calls.load(Ordering::SeqCst),
            3,
            "must re-evaluate target on every reconnect and exit when gate closes"
        );
        assert_eq!(
            emitted.load(Ordering::SeqCst),
            5,
            "must emit every event across both stream generations plus one reconnect catch-up"
        );
    }

    #[tokio::test]
    async fn run_sse_loop_exits_promptly_when_cancelled_during_open_stream() {
        let token = CancellationToken::new();
        let cancel_trigger = token.clone();
        let (connected_tx, connected_rx) = tokio::sync::oneshot::channel::<()>();
        let connected_tx = Arc::new(Mutex::new(Some(connected_tx)));

        let handle = tokio::spawn(run_sse_loop(
            token,
            "test-cancel",
            Duration::from_secs(60),
            Duration::from_secs(60),
            move || async move { Some((paired_fixture(Some(11437)), "tok".into())) },
            move |_conn, _bearer| {
                let connected_tx = Arc::clone(&connected_tx);
                async move {
                    if let Some(tx) = connected_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    // Stream that stays open forever (simulating keep-alive SSE).
                    let stream: SseEventStream = Box::pin(futures_util::stream::pending::<()>());
                    Some(Ok(stream))
                }
            },
            || {},
        ));

        connected_rx.await.expect("connected");
        cancel_trigger.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("cancel must interrupt open stream promptly")
            .expect("task exited cleanly");
    }

    #[tokio::test]
    async fn run_sse_loop_exits_promptly_when_cancelled_during_stalled_connect() {
        let token = CancellationToken::new();
        let cancel_trigger = token.clone();
        let (connecting_tx, connecting_rx) = tokio::sync::oneshot::channel::<()>();
        let connecting_tx = Arc::new(Mutex::new(Some(connecting_tx)));

        let handle = tokio::spawn(run_sse_loop(
            token,
            "test-cancel-connect",
            Duration::from_secs(60),
            Duration::from_secs(60),
            move || async move { Some((paired_fixture(Some(11437)), "tok".into())) },
            move |_conn, _bearer| {
                let connecting_tx = Arc::clone(&connecting_tx);
                async move {
                    if let Some(tx) = connecting_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    // Simulate a peer that accepts TCP and stalls forever before headers.
                    std::future::pending::<Option<AppResult<SseEventStream>>>().await
                }
            },
            || {},
        ));

        connecting_rx.await.expect("entered connect()");
        cancel_trigger.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("cancel must interrupt stalled connect() promptly")
            .expect("task exited cleanly");
    }

    #[tokio::test]
    async fn run_sse_loop_exits_promptly_when_cancelled_during_stalled_resolve_target() {
        let token = CancellationToken::new();
        let cancel_trigger = token.clone();
        let (resolving_tx, resolving_rx) = tokio::sync::oneshot::channel::<()>();
        let resolving_tx = Arc::new(Mutex::new(Some(resolving_tx)));

        let handle = tokio::spawn(run_sse_loop(
            token,
            "test-cancel-resolve",
            Duration::from_secs(60),
            Duration::from_secs(60),
            move || {
                let resolving_tx = Arc::clone(&resolving_tx);
                async move {
                    if let Some(tx) = resolving_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    std::future::pending::<Option<(PairedConnection, String)>>().await
                }
            },
            move |_conn, _bearer| async move { None },
            || {},
        ));

        resolving_rx.await.expect("entered resolve_target()");
        cancel_trigger.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("cancel must interrupt stalled resolve_target() promptly")
            .expect("task exited cleanly");
    }

    /// Regression test (#14): reconnecting after a dropped stream or an initial
    /// connect error must trigger a catch-up `on_change()` even when the newly
    /// opened stream yields zero events.
    #[tokio::test]
    async fn run_sse_loop_triggers_catchup_on_reconnect_and_after_connect_error() {
        // Case 1: clean initial connect (no extra catch-up), then reconnect (1 catch-up).
        let resolve_calls = Arc::new(AtomicUsize::new(0));
        let emitted = Arc::new(AtomicUsize::new(0));
        let resolve_c = Arc::clone(&resolve_calls);
        let emitted_c = Arc::clone(&emitted);
        run_sse_loop(
            CancellationToken::new(),
            "test-reconnect-catchup",
            Duration::from_millis(5),
            Duration::from_millis(20),
            move || {
                let n = resolve_c.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Some((paired_fixture(Some(11437)), "tok".into()))
                    } else {
                        None
                    }
                }
            },
            move |_conn, _bearer| async move {
                let empty: SseEventStream = Box::pin(futures_util::stream::empty());
                Some(Ok(empty))
            },
            move || {
                emitted_c.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(
            emitted.load(Ordering::SeqCst),
            1,
            "initial clean connect does not catch-up; reconnect fires one catch-up"
        );

        // Case 2: initial connect fails, recovery connect succeeds -> 1 catch-up.
        let attempts = Arc::new(AtomicUsize::new(0));
        let emitted2 = Arc::new(AtomicUsize::new(0));
        let attempts_r = Arc::clone(&attempts);
        let attempts_c = Arc::clone(&attempts);
        let emitted2_c = Arc::clone(&emitted2);
        run_sse_loop(
            CancellationToken::new(),
            "test-error-recovery-catchup",
            Duration::from_millis(5),
            Duration::from_millis(20),
            move || {
                let n = attempts_r.load(Ordering::SeqCst);
                async move {
                    if n < 2 {
                        Some((paired_fixture(Some(11437)), "tok".into()))
                    } else {
                        None
                    }
                }
            },
            move |_conn, _bearer| {
                let n = attempts_c.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Some(Err(medical_core::error::AppError::Other(
                            "transient disconnect".into(),
                        )))
                    } else {
                        let empty: SseEventStream = Box::pin(futures_util::stream::empty());
                        Some(Ok(empty))
                    }
                }
            },
            move || {
                emitted2_c.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert_eq!(
            emitted2.load(Ordering::SeqCst),
            1,
            "connecting after a prior connect error must fire one catch-up"
        );
    }
}

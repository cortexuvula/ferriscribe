//! Deterministic feature-only gates on the REAL edit worker boundaries.
//! No save/session/receipt implementation is replaced here.
use crate::edit_coordinator::{HookFn, HookPoint};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Point {
    PreTransaction,
    Admission,
    PostCommitPreAck,
}
impl Point {
    fn actual(self) -> HookPoint {
        match self {
            Self::PreTransaction => HookPoint::PreTransaction,
            Self::Admission => HookPoint::Admission,
            Self::PostCommitPreAck => HookPoint::PostCommitPreAck,
        }
    }
}
struct Gate {
    point: Point,
    operation: Option<Uuid>,
    entered: Mutex<Option<Uuid>>,
    notice: Notify,
    release: Semaphore,
}
#[derive(Default)]
pub(crate) struct Gates {
    gates: Mutex<HashMap<Uuid, Arc<Gate>>>,
}
impl Gates {
    fn arm(&self, token: Uuid, point: Point, operation: Option<Uuid>) -> Result<(), String> {
        let mut gates = self.gates.lock().map_err(|_| "STAGE19_GATE_LOCK")?;
        if token.is_nil() || gates.contains_key(&token) || gates.values().any(|g| g.point == point)
        {
            return Err("STAGE19_DUPLICATE_GATE".into());
        }
        gates.insert(
            token,
            Arc::new(Gate {
                point,
                operation,
                entered: Mutex::new(None),
                notice: Notify::new(),
                release: Semaphore::new(0),
            }),
        );
        Ok(())
    }
    fn hook(self: &Arc<Self>) -> HookFn {
        let bank = Arc::clone(self);
        Arc::new(move |point, operation| {
            let bank = Arc::clone(&bank);
            Box::pin(async move {
                // Clone gates before await; never retain a registry/map lock
                // across a paused worker or a frontend acknowledgment.
                let candidates: Vec<_> = bank
                    .gates
                    .lock()
                    .expect("synthetic gate map")
                    .values()
                    .cloned()
                    .collect();
                for gate in candidates {
                    if gate.point.actual() != point
                        || gate.operation.is_some_and(|id| id != operation)
                    {
                        continue;
                    }
                    let claimed = {
                        let mut entered = gate.entered.lock().expect("synthetic entered marker");
                        if entered.is_some() {
                            false
                        } else {
                            *entered = Some(operation);
                            true
                        }
                    };
                    if claimed {
                        gate.notice.notify_waiters();
                        let permit = gate
                            .release
                            .acquire()
                            .await
                            .expect("synthetic gate semaphore remains open");
                        permit.forget();
                    }
                }
            })
        })
    }
    async fn entered(&self, token: Uuid) -> Result<Uuid, String> {
        let gate = self
            .gates
            .lock()
            .map_err(|_| "STAGE19_GATE_LOCK")?
            .get(&token)
            .cloned()
            .ok_or("STAGE19_UNKNOWN_GATE")?;
        loop {
            let notified = gate.notice.notified();
            if let Some(id) = *gate.entered.lock().map_err(|_| "STAGE19_GATE_LOCK")? {
                return Ok(id);
            }
            notified.await;
        }
    }
    fn release(&self, token: Uuid) -> Result<(), String> {
        let gate = self
            .gates
            .lock()
            .map_err(|_| "STAGE19_GATE_LOCK")?
            .remove(&token)
            .ok_or("STAGE19_UNKNOWN_GATE")?;
        gate.release.add_permits(1);
        Ok(())
    }
}
static GATES: OnceLock<Arc<Gates>> = OnceLock::new();
fn gates() -> &'static Arc<Gates> {
    GATES.get_or_init(|| Arc::new(Gates::default()))
}
pub(crate) fn install(coordinator: &crate::edit_coordinator::EditCoordinator) {
    coordinator.add_hook(gates().hook());
}
pub(crate) fn configure_state(mut state: crate::state::AppState) -> crate::state::AppState {
    state.edit_coordinator = Arc::new(
        crate::edit_coordinator::EditCoordinator::with_clock_for_tests(
            Arc::clone(&state.db),
            Arc::new(|| "2026-01-01T00:00:00Z".into()),
        ),
    );
    install(&state.edit_coordinator);
    state
}
fn trusted(webview: &tauri::Webview) -> Result<(), String> {
    if webview.label() == "main" {
        Ok(())
    } else {
        Err("STAGE19_TRUSTED_WEBVIEW_REQUIRED".into())
    }
}
#[tauri::command]
pub(crate) fn stage19_arm_edit(
    webview: tauri::Webview,
    token: Uuid,
    point: Point,
    operation: Option<Uuid>,
) -> Result<(), String> {
    trusted(&webview)?;
    gates().arm(token, point, operation)
}
#[tauri::command]
pub(crate) async fn stage19_edit_entered(
    webview: tauri::Webview,
    token: Uuid,
) -> Result<Uuid, String> {
    trusted(&webview)?;
    tokio::time::timeout(std::time::Duration::from_secs(10), gates().entered(token))
        .await
        .map_err(|_| "STAGE19_EDIT_GATE_NOT_ENTERED")?
}
#[tauri::command]
pub(crate) fn stage19_release_edit(webview: tauri::Webview, token: Uuid) -> Result<(), String> {
    trusted(&webview)?;
    gates().release(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stage19_edit_gate_observes_real_operation_and_holds_until_explicit_release() {
        let gates = Arc::new(Gates::default());
        let token = Uuid::new_v4();
        let operation = Uuid::new_v4();
        gates
            .arm(token, Point::PostCommitPreAck, Some(operation))
            .unwrap();
        let hook = gates.hook();
        // A wrong boundary/operation must pass without taking the gate.
        hook(HookPoint::PreTransaction, operation).await;
        hook(HookPoint::PostCommitPreAck, Uuid::new_v4()).await;
        let worker = tokio::spawn(async move {
            hook(HookPoint::PostCommitPreAck, operation).await;
        });
        let entered =
            tokio::time::timeout(std::time::Duration::from_millis(100), gates.entered(token)).await;
        assert!(
            entered.is_ok(),
            "STAGE19_REAL_WORKER_GATE_MUST_OBSERVE_ENTERED"
        );
        assert_eq!(entered.unwrap().unwrap(), operation);
        assert!(
            !worker.is_finished(),
            "STAGE19_REAL_WORKER_MUST_REMAIN_BLOCKED"
        );
        gates.release(token).unwrap();
        worker.await.unwrap();
        assert!(gates.release(token).is_err());
    }
    #[tokio::test]
    async fn stage19_edit_gate_waiter_cancellation_does_not_release_worker() {
        let gates = Arc::new(Gates::default());
        let token = Uuid::new_v4();
        let operation = Uuid::new_v4();
        gates.arm(token, Point::Admission, None).unwrap();
        assert!(gates.arm(token, Point::Admission, None).is_err());
        let hook = gates.hook();
        let worker = tokio::spawn(async move {
            hook(HookPoint::Admission, operation).await;
        });
        let entered =
            tokio::time::timeout(std::time::Duration::from_millis(100), gates.entered(token)).await;
        assert!(
            entered.is_ok(),
            "STAGE19_CANCEL_CONTROL_REQUIRES_ACTUAL_ENTERED_WORKER"
        );
        let waiter = {
            let gates = gates.clone();
            tokio::spawn(async move { gates.entered(token).await })
        };
        waiter.abort();
        assert!(!worker.is_finished());
        gates.release(token).unwrap();
        worker.await.unwrap();
    }
}

//! Sealed Stage16 frontier. Shares the real operation registry mutex:
//! participant changes/ack and final registration acceptance are atomic.
//! No I/O/worker waits under that mutex; no DB/artifact -> frontier calls.
use super::*;
use std::collections::{BTreeMap, HashSet};

pub(super) fn refused(reason: &str) -> CoordinatorError {
    CoordinatorError::MalformedEnvelope(format!("EDIT_FRONTIER_REFUSED: {reason}"))
}

pub(super) struct ClosingFrontier {
    pub attempt: Uuid,
    pub invalidated: bool,
    pub committed: bool,
    pub sealed: HashSet<Uuid>,
    participants: HashSet<Uuid>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FrontierPhase {
    Waiting,
    Sealed,
    Invalidated,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityRead {
    pub app_epoch: String,
    pub session_id: String,
    pub recording_id: String,
    pub incarnation: String,
    pub generations: BTreeMap<String, String>,
}

fn has_unsettled(registry: &Registry) -> bool {
    registry.non_settled_ops.iter().any(|op_id| {
        let Some(e) = registry.ops.get(op_id) else {
            return false;
        };
        if matches!(e.state, OpState::Applied(_) | OpState::Stale { .. }) {
            return false;
        }
        // Only a NEWER DURABLE operation on this exact session+target can
        // account for a historical terminal failure/conflict. Never ignore
        // inflight/pending work or rewrite its immutable envelope/history.
        if matches!(e.state, OpState::Pending | OpState::InFlight) {
            return true;
        }
        let key = TargetKey {
            session_id: e.operation.session_id,
            recording_id: e.operation.recording_id,
            incarnation: e.operation.incarnation,
            field: e.operation.field,
        };
        !registry
            .max_applied_seq
            .get(&key)
            .is_some_and(|&max_seq| max_seq > e.operation.sequence)
    })
}

impl EditCoordinator {
    /// Enumerate actual live injected webviews at the native boundary. Any
    /// editor-capable webview without a ready session refuses the attempt.
    pub async fn check_frontier_webviews(&self, labels: &[String]) -> Result<(), CoordinatorError> {
        let registry = self.inner.registry.lock().await;
        if labels.is_empty()
            || labels.iter().any(|label| {
                !registry
                    .sessions
                    .values()
                    .any(|s| s.retired.is_none() && s.frontier_ready && s.webview_label == *label)
            })
        {
            return Err(refused("live webview lacks ready participant"));
        }
        Ok(())
    }

    /// Coordinator retains the flush task even if timeout/cancellation drops
    /// the receiver or the closing lease. Work/handles are never taken away.
    pub async fn start_frontier_flush(
        &self,
        attempt: Uuid,
    ) -> Result<tokio::sync::watch::Receiver<Option<bool>>, CoordinatorError> {
        let mut registry = self.inner.registry.lock().await;
        let f = registry
            .frontier
            .as_ref()
            .ok_or_else(|| refused("no closing attempt"))?;
        if f.attempt != attempt || f.invalidated || f.sealed != f.participants {
            return Err(refused("frontier not sealed"));
        }
        let work: Vec<_> = f
            .participants
            .iter()
            .map(|id| {
                (
                    *id,
                    TrustedContext {
                        webview_label: registry.sessions[id].webview_label.clone(),
                    },
                )
            })
            .collect();
        let (tx, rx) = tokio::sync::watch::channel(None);
        let coordinator = self.clone();
        let handle = tokio::spawn(async move {
            let mut settled = true;
            for (session, ctx) in work {
                settled &= coordinator
                    .flush(&ctx, Some(session))
                    .await
                    .refused
                    .is_none();
            }
            let registry = coordinator.inner.registry.lock().await;
            settled &= !has_unsettled(&registry);
            drop(registry);
            let _ = tx.send(Some(settled));
        });
        registry.frontier_flushes.retain(|h| !h.is_finished());
        registry.frontier_flushes.push(handle);
        Ok(rx)
    }

    /// Call ONLY after installing both event listeners, before accepting
    /// editor input. Re-readiness/new/reload during an attempt invalidates it.
    pub async fn ready_frontier(
        &self,
        ctx: &TrustedContext,
        session: Uuid,
    ) -> Result<(), CoordinatorError> {
        let mut registry = self.inner.registry.lock().await;
        self.authenticate(&registry, ctx, &session, None)?;
        if let Some(f) = registry.frontier.as_mut() {
            if f.committed {
                return Err(refused("closing admission committed"));
            }
            f.invalidated = true;
        }
        if registry.sessions.iter().any(|(id, s)| {
            *id != session && s.retired.is_none() && s.webview_label == ctx.webview_label
        }) {
            return Err(refused(
                "reload predecessor must be reconciled and explicitly retired before readiness",
            ));
        }
        registry.sessions.get_mut(&session).unwrap().frontier_ready = true;
        Ok(())
    }

    /// Shared by ALL three entrypoints. A concurrent request gets the SAME
    /// UUID but is not its owner; it cannot resume or run a second exit.
    pub async fn begin_frontier(&self) -> Result<(Uuid, bool), CoordinatorError> {
        let mut registry = self.inner.registry.lock().await;
        if let Some(f) = &registry.frontier {
            return Ok((f.attempt, false));
        }
        let participants: HashSet<_> = registry
            .sessions
            .iter()
            .filter(|(_, s)| s.retired.is_none())
            .map(|(id, _)| *id)
            .collect();
        if participants.is_empty()
            || participants
                .iter()
                .any(|id| !registry.sessions[id].frontier_ready)
        {
            return Err(refused(
                "missing/unready editor participant; restore editor readiness then retry",
            ));
        }
        let attempt = Uuid::new_v4();
        registry.frontier = Some(ClosingFrontier {
            attempt,
            invalidated: false,
            committed: false,
            sealed: HashSet::new(),
            participants,
        });
        Ok((attempt, true))
    }

    /// The wire intentionally carries only attempt. Resolve the unique ready
    /// participant from the INJECTED webview, never a caller owner/session.
    pub async fn acknowledge_frontier(
        &self,
        ctx: &TrustedContext,
        attempt: Uuid,
    ) -> Result<(), CoordinatorError> {
        let mut registry = self.inner.registry.lock().await;
        let matches: Vec<_> = registry
            .sessions
            .iter()
            .filter(|(_, s)| {
                s.retired.is_none() && s.frontier_ready && s.webview_label == ctx.webview_label
            })
            .map(|(id, _)| *id)
            .collect();
        if matches.len() != 1 {
            return Err(refused("unknown or ambiguous webview participant"));
        }
        let session = matches[0];
        self.authenticate(&registry, ctx, &session, None)?;
        let f = registry
            .frontier
            .as_mut()
            .ok_or_else(|| refused("no closing attempt"))?;
        if f.attempt != attempt
            || f.invalidated
            || f.committed
            || !f.participants.contains(&session)
        {
            return Err(refused("stale/invalid closing attempt or participant"));
        }
        f.sealed.insert(session);
        Ok(())
    }

    pub async fn frontier_phase(&self, attempt: Uuid) -> FrontierPhase {
        let registry = self.inner.registry.lock().await;
        match &registry.frontier {
            Some(f) if f.attempt == attempt && !f.invalidated => {
                if f.sealed == f.participants {
                    FrontierPhase::Sealed
                } else {
                    FrontierPhase::Waiting
                }
            }
            _ => FrontierPhase::Invalidated,
        }
    }

    /// Final no-gap admission fence AFTER the owned flush, before applying
    /// any recoverable pipeline timeout policy. New sessions are now refused
    /// BEFORE issuance; registrations are already sealed. A cancelled close
    /// must exact-resume this fence, not discard worker/value ownership.
    pub async fn commit_frontier(&self, attempt: Uuid) -> Result<(), CoordinatorError> {
        let mut registry = self.inner.registry.lock().await;
        let f = registry
            .frontier
            .as_ref()
            .ok_or_else(|| refused("no closing attempt"))?;
        if f.attempt != attempt || f.invalidated || f.sealed != f.participants {
            return Err(refused("missing/changed participant acknowledgment"));
        }
        if has_unsettled(&registry) {
            return Err(refused(
                "pending/failed/conflicting/uncertain edits retained; save/reconcile then retry",
            ));
        }
        registry.frontier.as_mut().unwrap().committed = true;
        Ok(())
    }

    pub async fn resume_frontier(&self, attempt: Uuid) -> bool {
        let resumed = {
            let mut registry = self.inner.registry.lock().await;
            if registry
                .frontier
                .as_ref()
                .is_some_and(|f| f.attempt == attempt)
            {
                registry.frontier = None;
                true
            } else {
                false
            }
        };
        // C2 (R5): a refused/cancelled exit that abandoned the owned closing
        // frontier must re-admit producer starts (the seal applied at
        // prepare_exit must not disable generation for the rest of the
        // session). Only the matching-attempt path unseals; a stale resume
        // leaves any live committed close untouched.
        if resumed {
            self.unseal_producer_admission();
        }
        resumed
    }

    /// Authenticated read-only coherent identity snapshot. DB work is outside
    /// registry locks; reauthentication at DELIVERY follows dropping DB locks.
    /// No initialization, mutation, refresh/rebase, or fabricated identity.
    pub async fn read_content_identities(
        &self,
        ctx: &TrustedContext,
        session: Uuid,
        recording: Uuid,
    ) -> Result<IdentityRead, CoordinatorError> {
        {
            let registry = self.inner.registry.lock().await;
            self.authenticate(&registry, ctx, &session, None)?;
        }
        let db = Arc::clone(&self.inner.db);
        let snapshot = tokio::task::spawn_blocking(move || -> Result<_, CoordinatorError> {
            let conn = db
                .conn()
                .map_err(|e| CoordinatorError::Database(e.to_string()))?;
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| CoordinatorError::Database(e.to_string()))?;
            let active: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM recordings WHERE id = ?1 AND deleted_at IS NULL)",
                    [recording.to_string()],
                    |r| r.get(0),
                )
                .map_err(|e| CoordinatorError::Database(e.to_string()))?;
            if !active {
                return Err(refused("recording missing or in Trash"));
            }
            let snapshot = ContentIdentityRepo::snapshot(&tx, &recording)
                .map_err(|e| CoordinatorError::Database(e.to_string()))?;
            if snapshot.recording_id != recording
                || snapshot.fields.len() != ContentField::ALL.len()
                || ContentField::ALL.iter().any(|field| {
                    snapshot
                        .fields
                        .iter()
                        .filter(|f| {
                            f.field == *field
                                && f.recording_id == recording
                                && f.incarnation == snapshot.incarnation
                                && f.generation >= 0
                        })
                        .count()
                        != 1
                })
            {
                return Err(refused("malformed identity linkage"));
            }
            tx.commit()
                .map_err(|e| CoordinatorError::Database(e.to_string()))?;
            Ok(snapshot)
        })
        .await
        .map_err(|e| CoordinatorError::Database(e.to_string()))??;
        {
            let registry = self.inner.registry.lock().await;
            self.authenticate(&registry, ctx, &session, None)?;
        }
        Ok(IdentityRead {
            app_epoch: self.app_epoch().to_string(),
            session_id: session.to_string(),
            recording_id: recording.to_string(),
            incarnation: snapshot.incarnation.to_string(),
            generations: snapshot
                .fields
                .into_iter()
                .map(|f| (f.field.as_str().to_string(), f.generation.to_string()))
                .collect(),
        })
    }
}

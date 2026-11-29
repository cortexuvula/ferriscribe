//! Native-only real HTTP loopback producer, shared with the actual mobile handler.
use medical_db::content_identity::{ContentField, ContentIdentityRepo};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use tauri::Manager;
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;
const VALUE: &str = "SYNTHETIC_STAGE19_MOBILE_USER_EDIT";
struct Request {
    recording: Uuid,
    entered: AtomicBool,
    notice: Notify,
    release: Semaphore,
    done: Notify,
    result: std::sync::Mutex<Option<Result<u16, String>>>,
}
static REQUEST: OnceLock<Arc<Request>> = OnceLock::new();
pub fn handler_entered(recording: Uuid) {
    if let Some(request) = REQUEST.get()
        && request.recording == recording
    {
        request.entered.store(true, Ordering::SeqCst);
        request.notice.notify_waiters();
    }
}
fn trusted(webview: &tauri::Webview) -> Result<(), String> {
    if webview.label() != "main" || super::launch::get().config.case_id != "mobile_put_frontier" {
        return Err("STAGE19_MOBILE_SCOPE".into());
    }
    Ok(())
}
#[tauri::command]
pub(crate) async fn stage19_mobile_start_request(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    recording_id: Uuid,
) -> Result<(), String> {
    trusted(&webview)?;
    if recording_id != super::fixtures::RECORDINGS[0] || REQUEST.get().is_some() {
        return Err("STAGE19_MOBILE_RECORDING_SCOPE".into());
    }
    let state = app.state::<crate::state::AppState>();
    let id = {
        let c = state.db.conn().map_err(|_| "STAGE19_MOBILE_IDENTITY")?;
        ContentIdentityRepo::snapshot(&c, &recording_id).map_err(|_| "STAGE19_MOBILE_IDENTITY")?
    };
    let guard = state
        .edit_coordinator
        .acquire_producer_admission(recording_id, id.incarnation, ContentField::SoapNote)
        .await;
    if REQUEST.get().is_some() {
        return Err("STAGE19_MOBILE_DUPLICATE_REQUEST".into());
    }
    let (router, token) = crate::sharing_vocab_api::stage19_router(app.clone())?;
    let port = super::launch::get().config.api_port;
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| "STAGE19_MOBILE_OWNED_LISTEN")?;
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let request = Arc::new(Request {
        recording: recording_id,
        entered: AtomicBool::new(false),
        notice: Notify::new(),
        release: Semaphore::new(0),
        done: Notify::new(),
        result: std::sync::Mutex::new(None),
    });
    REQUEST
        .set(request.clone())
        .map_err(|_| "STAGE19_MOBILE_DUPLICATE_REQUEST")?;
    let shared = request.clone();
    tokio::spawn(async move {
        struct Stop(tokio::task::JoinHandle<Result<(), std::io::Error>>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _server = Stop(server);
        let client = tokio::spawn(async move {
            reqwest::Client::new()
                .put(format!(
                    "http://127.0.0.1:{port}/v1/recordings/{recording_id}/documents/soap"
                ))
                .bearer_auth(token)
                .json(&serde_json::json!({"content":VALUE}))
                .timeout(std::time::Duration::from_secs(30))
                .send()
                .await
                .map(|r| r.status().as_u16())
                .map_err(|_| "STAGE19_MOBILE_HTTP_FAILED".into())
        });
        let release = shared.release.acquire().await;
        if let Ok(permit) = release {
            permit.forget();
        }
        drop(guard);
        let result = client
            .await
            .unwrap_or_else(|_| Err("STAGE19_MOBILE_CLIENT_JOIN".into()));
        *shared.result.lock().expect("synthetic mobile result") = Some(result);
        shared.done.notify_waiters();
    });
    let entered = async {
        loop {
            let notify = request.notice.notified();
            if request.entered.load(Ordering::SeqCst) {
                break;
            }
            notify.await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(15), entered)
        .await
        .map_err(|_| "STAGE19_REAL_HTTP_HANDLER_ENTRY_REQUIRED")?;
    if request
        .result
        .lock()
        .map_err(|_| "STAGE19_MOBILE_RESULT_LOCK")?
        .is_some()
    {
        return Err("STAGE19_SHARED_ADMISSION_MUST_BLOCK_MOBILE_PUT".into());
    }
    Ok(())
}
#[tauri::command]
pub(crate) async fn stage19_mobile_release_request(webview: tauri::Webview) -> Result<u16, String> {
    trusted(&webview)?;
    let r = REQUEST.get().ok_or("STAGE19_MOBILE_REQUEST_MISSING")?;
    if !r.entered.load(Ordering::SeqCst) {
        return Err("STAGE19_MOBILE_HANDLER_NOT_ENTERED".into());
    }
    r.release.add_permits(1);
    let wait = async {
        loop {
            let notify = r.done.notified();
            if let Some(row) = r
                .result
                .lock()
                .map_err(|_| "STAGE19_MOBILE_RESULT_LOCK")?
                .clone()
            {
                return row;
            }
            notify.await;
        }
    };
    let status = tokio::time::timeout(std::time::Duration::from_secs(15), wait)
        .await
        .map_err(|_| "STAGE19_MOBILE_REQUEST_TIMEOUT")??;
    if status != 204 {
        return Err("STAGE19_MOBILE_REAL_204_REQUIRED".into());
    }
    Ok(status)
}

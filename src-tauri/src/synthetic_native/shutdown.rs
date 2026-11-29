//! Observation and cancellation of actual native shutdown tasks; feature-only.
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, OnceLock};
use tauri::Manager;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Close,
    Menu,
    Restart,
}
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Entry,
    Freeze,
    Resume,
    Refused,
    Terminal,
}
#[derive(Clone, Serialize)]
pub(crate) struct Event {
    pub ordinal: u64,
    pub surface: Option<Surface>,
    pub phase: Phase,
    pub attempt: Option<Uuid>,
}
struct Task {
    ticket: Uuid,
    surface: Surface,
    abort: tokio::task::AbortHandle,
}
#[derive(Default)]
struct Tracker {
    tasks: Mutex<Vec<Task>>,
    events: Mutex<Vec<Event>>,
}
impl Tracker {
    fn track(&self, surface: Surface, abort: tokio::task::AbortHandle) {
        let mut tasks = self.tasks.lock().expect("synthetic shutdown tasks");
        tasks.retain(|t| !t.abort.is_finished());
        tasks.push(Task {
            ticket: Uuid::new_v4(),
            surface,
            abort,
        });
    }
    fn cancel(&self, ticket: Uuid) -> Result<(), String> {
        let tasks = self.tasks.lock().map_err(|_| "STAGE19_SHUTDOWN_LOCK")?;
        let task = tasks
            .iter()
            .find(|t| t.ticket == ticket && !t.abort.is_finished())
            .ok_or("STAGE19_ACTIVE_SHUTDOWN_TICKET_REQUIRED")?;
        task.abort.abort();
        Ok(())
    }
    fn record(&self, surface: Option<Surface>, phase: Phase, attempt: Option<Uuid>) {
        let mut events = self.events.lock().expect("synthetic shutdown events");
        let ordinal = events.len() as u64;
        events.push(Event {
            ordinal,
            surface,
            phase,
            attempt,
        });
    }
}
static TRACKER: OnceLock<Tracker> = OnceLock::new();
fn tracker() -> &'static Tracker {
    TRACKER.get_or_init(Tracker::default)
}
pub fn track(surface: Surface, abort: tokio::task::AbortHandle) {
    tracker().track(surface, abort);
}
pub fn event(surface: Option<Surface>, phase: Phase, attempt: Option<Uuid>) {
    tracker().record(surface, phase, attempt);
}
#[derive(Serialize)]
pub(crate) struct Snapshot {
    events: Vec<Event>,
    tasks: Vec<(Uuid, Surface, bool)>,
}
#[tauri::command]
pub(crate) fn stage19_shutdown_state(webview: tauri::Webview) -> Result<Snapshot, String> {
    if webview.label() != "main" {
        return Err("STAGE19_SHUTDOWN_WEBVIEW_REFUSED".into());
    }
    Ok(Snapshot {
        events: tracker()
            .events
            .lock()
            .map_err(|_| "STAGE19_SHUTDOWN_LOCK")?
            .clone(),
        tasks: tracker()
            .tasks
            .lock()
            .map_err(|_| "STAGE19_SHUTDOWN_LOCK")?
            .iter()
            .map(|t| (t.ticket, t.surface, t.abort.is_finished()))
            .collect(),
    })
}
#[tauri::command]
pub(crate) fn stage19_cancel_shutdown(webview: tauri::Webview, ticket: Uuid) -> Result<(), String> {
    if webview.label() != "main" {
        return Err("STAGE19_SHUTDOWN_WEBVIEW_REFUSED".into());
    }
    tracker().cancel(ticket)
}
pub fn terminal(app: &tauri::AppHandle, surface: Surface) -> Result<(), String> {
    use std::io::Write;
    event(Some(surface), Phase::Terminal, None);
    let runtime = super::launch::get();
    let state = app
        .try_state::<crate::state::AppState>()
        .ok_or("STAGE19_TERMINAL_STATE_REQUIRED")?;
    let database = super::readback::observe(&state.db)?;
    let rows = super::fixtures::RECORDINGS
        .into_iter()
        .map(|id| super::fixtures::read(&state.db, id))
        .collect::<Result<Vec<_>, _>>()?;
    let body=serde_json::to_vec(&serde_json::json!({"schema_version":"stage19_native_terminal/v1","pid":std::process::id(),"binary_sha256":runtime.admission.binary.sha256,"surface":surface,"run_id":runtime.admission.run_id,"case_id":runtime.config.case_id,"events":tracker().events.lock().map_err(|_|"STAGE19_SHUTDOWN_LOCK")?.clone(),"database":database,"rows":rows,"os_secret_attempts":medical_security::keychain::synthetic_os_attempts()})).map_err(|_|"STAGE19_TERMINAL_SERIALIZATION")?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(
            runtime
                .admission
                .owned_root
                .join(format!("terminal-{}.json", std::process::id())),
        )
        .map_err(|_| "STAGE19_TERMINAL_CREATE")?;
    file.write_all(&body)
        .map_err(|_| "STAGE19_TERMINAL_WRITE")?;
    file.sync_all().map_err(|_| "STAGE19_TERMINAL_SYNC")?;
    Ok(())
}

// This drives AppKit's actual custom menu action; it never invokes the Rust
// quit handler directly or constructs a fake MenuEvent.
#[cfg(target_os = "macos")]
fn perform_menu_quit() -> Result<(), String> {
    use std::ffi::{CStr, c_char, c_void};
    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }
    unsafe fn sel(s: &'static [u8]) -> *mut c_void {
        unsafe { sel_registerName(s.as_ptr().cast()) }
    }
    unsafe fn obj(receiver: *mut c_void, selector: *mut c_void) -> *mut c_void {
        let send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { send(receiver, selector) }
    }
    unsafe fn item(menu: *mut c_void, index: isize) -> *mut c_void {
        let send: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { send(menu, sel(b"itemAtIndex:\0"), index) }
    }
    unsafe {
        let app = obj(
            objc_getClass(c"NSApplication".as_ptr()),
            sel(b"sharedApplication\0"),
        );
        if app.is_null() {
            return Err("STAGE19_APPKIT_APP_MISSING".into());
        }
        let main = obj(app, sel(b"mainMenu\0"));
        if main.is_null() {
            return Err("STAGE19_APPKIT_MENU_MISSING".into());
        }
        let submenu = obj(item(main, 0), sel(b"submenu\0"));
        if submenu.is_null() {
            return Err("STAGE19_APPKIT_SUBMENU_MISSING".into());
        }
        let count_send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const ());
        let count = count_send(submenu, sel(b"numberOfItems\0"));
        for index in 0..count {
            let candidate = item(submenu, index);
            let key = obj(candidate, sel(b"keyEquivalent\0"));
            if key.is_null() {
                continue;
            }
            let chars = obj(key, sel(b"UTF8String\0")).cast::<c_char>();
            if chars.is_null() {
                continue;
            }
            if CStr::from_ptr(chars).to_bytes() == b"q" {
                let action = obj(candidate, sel(b"action\0"));
                if action == sel(b"terminate:\0") || action.is_null() {
                    return Err("STAGE19_CUSTOM_QUIT_ACTION_REQUIRED".into());
                }
                let send: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) =
                    std::mem::transmute(objc_msgSend as *const ());
                send(submenu, sel(b"performActionForItemAtIndex:\0"), index);
                return Ok(());
            }
        }
    }
    Err("STAGE19_CUSTOM_QUIT_ITEM_MISSING".into())
}
#[tauri::command]
pub(crate) async fn stage19_request_shutdown(
    app: tauri::AppHandle,
    webview: tauri::Webview,
    surface: Surface,
) -> Result<(), String> {
    if webview.label() != "main" {
        return Err("STAGE19_SHUTDOWN_WEBVIEW_REFUSED".into());
    }
    match surface {
        Surface::Close => app
            .get_webview_window("main")
            .ok_or("STAGE19_WINDOW_MISSING")?
            .close()
            .map_err(|_| "STAGE19_WINDOW_CLOSE_REQUEST_FAILED".into()),
        Surface::Menu => {
            #[cfg(target_os = "macos")]
            {
                let (tx, rx) = tokio::sync::oneshot::channel();
                app.run_on_main_thread(move || {
                    let _ = tx.send(perform_menu_quit());
                })
                .map_err(|_| "STAGE19_MENU_DISPATCH_FAILED")?;
                rx.await.map_err(|_| "STAGE19_MENU_DISPATCH_LOST")?
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err("STAGE19_MENU_PLATFORM_NOT_QUALIFIED".into())
            }
        }
        Surface::Restart => Err("STAGE19_USE_REAL_RESTART_APP_IPC".into()),
    }
}
#[tauri::command]
pub(crate) fn stage19_previous_restart(
    webview: tauri::Webview,
) -> Result<Option<serde_json::Value>, String> {
    if webview.label() != "main" {
        return Err("STAGE19_REPLACEMENT_WEBVIEW_REFUSED".into());
    }
    let runtime = super::launch::get();
    let mut found = None;
    for entry in std::fs::read_dir(&runtime.admission.owned_root)
        .map_err(|_| "STAGE19_REPLACEMENT_DIRECTORY")?
    {
        let entry = entry.map_err(|_| "STAGE19_REPLACEMENT_ENTRY")?;
        let name = entry.file_name();
        let name = name.to_str().ok_or("STAGE19_REPLACEMENT_NAME")?;
        if !name.starts_with("terminal-") || !name.ends_with(".json") {
            continue;
        }
        if !entry
            .file_type()
            .map_err(|_| "STAGE19_REPLACEMENT_TYPE")?
            .is_file()
            || entry.path().is_symlink()
        {
            return Err("STAGE19_REPLACEMENT_REPORT_TYPE".into());
        }
        let bytes = std::fs::read(entry.path()).map_err(|_| "STAGE19_REPLACEMENT_REPORT_READ")?;
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| "STAGE19_REPLACEMENT_REPORT_DECODE")?;
        if body["surface"] != "restart"
            || body["run_id"] != runtime.admission.run_id.to_string()
            || body["case_id"] != runtime.config.case_id
            || body["binary_sha256"] != runtime.admission.binary.sha256
            || body["pid"] == std::process::id()
            || body["os_secret_attempts"] != 0
            || found.is_some()
        {
            return Err("STAGE19_REPLACEMENT_REPORT_IDENTITY".into());
        }
        found = Some(body);
    }
    Ok(found)
}
#[tauri::command]
pub(crate) async fn stage19_dismiss_refusal(
    app: tauri::AppHandle,
    webview: tauri::Webview,
) -> Result<(), String> {
    if webview.label() != "main" {
        return Err("STAGE19_REFUSAL_WEBVIEW_REQUIRED".into());
    }
    #[cfg(target_os = "macos")]
    {
        let window = app
            .get_webview_window("main")
            .ok_or("STAGE19_WINDOW_MISSING")?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        app.run_on_main_thread(move || {
            let result = (|| -> Result<(), String> {
                use std::ffi::{c_char, c_void};
                #[link(name = "objc")]
                unsafe extern "C" {
                    fn objc_getClass(name: *const c_char) -> *mut c_void;
                    fn sel_registerName(name: *const c_char) -> *mut c_void;
                    fn objc_msgSend();
                }
                let window = window
                    .ns_window()
                    .map_err(|_| "STAGE19_NATIVE_WINDOW_UNAVAILABLE")?;
                unsafe {
                    let send: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                        std::mem::transmute(objc_msgSend as *const ());
                    let app = send(
                        objc_getClass(c"NSApplication".as_ptr()),
                        sel_registerName(c"sharedApplication".as_ptr()),
                    );
                    let sheet = send(window, sel_registerName(c"attachedSheet".as_ptr()));
                    if !sheet.is_null() {
                        let end: unsafe extern "C" fn(
                            *mut c_void,
                            *mut c_void,
                            *mut c_void,
                            isize,
                        ) = std::mem::transmute(objc_msgSend as *const ());
                        end(
                            app,
                            sel_registerName(c"endSheet:returnCode:".as_ptr()),
                            sheet,
                            1000,
                        );
                        let hide: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                            std::mem::transmute(objc_msgSend as *const ());
                        hide(
                            sheet,
                            sel_registerName(c"orderOut:".as_ptr()),
                            std::ptr::null_mut(),
                        );
                    }
                }
                Ok(())
            })();
            let _ = tx.send(result);
        })
        .map_err(|_| "STAGE19_REFUSAL_DISMISS_DISPATCH")?;
        rx.await.map_err(|_| "STAGE19_REFUSAL_DISMISS_LOST")?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Err("STAGE19_REFUSAL_DISMISS_PLATFORM_NOT_QUALIFIED".into())
    }
}

#[tauri::command]
pub(crate) fn stage19_replacement_release_ready(webview: tauri::Webview) -> Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    if webview.label() != "main" {
        return Err("STAGE19_REPLACEMENT_WEBVIEW_REFUSED".into());
    }
    let runtime = super::launch::get();
    let path = runtime.admission.owned_root.join("replacement-allow-close");
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("STAGE19_REPLACEMENT_RELEASE_STAT".into()),
    };
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
    {
        return Err("STAGE19_REPLACEMENT_RELEASE_PROTECTION".into());
    }
    let actual = std::fs::read(path).map_err(|_| "STAGE19_REPLACEMENT_RELEASE_READ")?;
    let expected = format!("{}:{}", runtime.admission.run_id, std::process::id());
    if actual != expected.as_bytes() {
        return Err("STAGE19_REPLACEMENT_RELEASE_IDENTITY".into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stage19_shutdown_cancellation_aborts_exact_owned_task_and_runs_drop() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct Guard(Arc<AtomicBool>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let (tx, rx) = tokio::sync::oneshot::channel();
        let flag = dropped.clone();
        let worker = tokio::spawn(async move {
            let _guard = Guard(flag);
            tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        rx.await.unwrap();
        let tracker = Tracker::default();
        tracker.track(Surface::Close, worker.abort_handle());
        let ticket = tracker.tasks.lock().unwrap()[0].ticket;
        tracker.cancel(ticket).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_millis(100), worker).await;
        assert!(
            result.is_ok(),
            "STAGE19_CANCEL_MUST_ABORT_ACTUAL_OWNED_SHUTDOWN_TASK"
        );
        assert!(result.unwrap().is_err());
        assert!(dropped.load(Ordering::SeqCst));
        assert!(tracker.cancel(Uuid::new_v4()).is_err());
    }
}

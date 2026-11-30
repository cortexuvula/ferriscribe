//! Native-process descriptor controls. The main AppOwner stays held throughout.
//! These use a separate owned synthetic directory, never unmanage the live app.
use medical_db::ownership::{LeaseMode, OwnershipError, try_acquire_exclusive, try_acquire_shared};
use std::path::Path;

#[derive(Debug, serde::Serialize)]
pub(crate) struct DescriptorObservation {
    pub alias_excluded: bool,
    pub independent_owner: bool,
    pub descriptor_cloexec: bool,
    pub close_only_worker_held: bool,
    pub worker_cipher_read: bool,
    pub released_after_worker_join: bool,
}

pub(crate) fn exercise(root: &Path) -> Result<DescriptorObservation, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::symlink;
    let data = root.join("description-owner");
    let independent = root.join("independent-owner");
    let alias = root.join("description-alias");
    let owner = try_acquire_exclusive(&data, LeaseMode::AppOwner)
        .map_err(|_| "STAGE19_DESCRIPTION_OWNER")?;
    symlink(&data, &alias).map_err(|_| "STAGE19_DESCRIPTION_ALIAS_CREATE")?;
    let alias_excluded = matches!(try_acquire_shared(&alias), Err(OwnershipError::AlreadyHeld));
    let other = try_acquire_exclusive(&independent, LeaseMode::AppOwner)
        .map_err(|_| "STAGE19_INDEPENDENT_OWNER")?;
    let descriptor = owner
        .qualification_descriptor()
        .map_err(|_| "STAGE19_DUP_DESCRIPTOR")?;
    let flags = unsafe { libc::fcntl(descriptor.as_raw_fd(), libc::F_GETFD) };
    if flags < 0 {
        return Err("STAGE19_DESCRIPTOR_FLAGS".into());
    }
    let descriptor_cloexec = flags & libc::FD_CLOEXEC != 0;
    let db = medical_db::Database::open(&data.join("qualification.db"), Some([31; 32]))
        .map_err(|_| "STAGE19_DESCRIPTION_DB")?;
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(0);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
    let worker = std::thread::spawn(move || -> Result<bool, String> {
        let conn = db.conn().map_err(|_| "STAGE19_DESCRIPTION_CONNECTION")?;
        let cipher: String = conn
            .query_row("PRAGMA cipher_version", [], |r| r.get(0))
            .map_err(|_| "STAGE19_DESCRIPTION_CIPHER")?;
        entered_tx
            .send(())
            .map_err(|_| "STAGE19_DESCRIPTION_ENTER")?;
        release_rx
            .recv()
            .map_err(|_| "STAGE19_DESCRIPTION_RELEASE")?;
        let value: i64 = conn
            .query_row("SELECT COUNT(*) FROM recordings", [], |r| r.get(0))
            .map_err(|_| "STAGE19_DESCRIPTION_PAYLOAD")?;
        // Explicit shutdown order is the assertion subject: connections then
        // pool/task resources, finally the inherited locked description.
        drop(conn);
        drop(db);
        drop(descriptor);
        Ok(!cipher.is_empty() && value == 0)
    });
    let entered = entered_rx.recv();
    drop(owner);
    let close_only_worker_held =
        matches!(try_acquire_shared(&data), Err(OwnershipError::AlreadyHeld));
    let release = release_tx.send(());
    let worker_cipher_read = worker
        .join()
        .map_err(|_| "STAGE19_DESCRIPTION_WORKER_PANIC")??;
    entered.map_err(|_| "STAGE19_DESCRIPTION_WORKER_MISSING")?;
    release.map_err(|_| "STAGE19_DESCRIPTION_WORKER_RELEASE_FAILED")?;
    let next = try_acquire_exclusive(&data, LeaseMode::ExclusiveMaintenance);
    let released_after_worker_join = next.is_ok();
    drop(next);
    drop(other);
    Ok(DescriptorObservation {
        alias_excluded,
        independent_owner: true,
        descriptor_cloexec,
        close_only_worker_held,
        worker_cipher_read,
        released_after_worker_join,
    })
}

pub(crate) fn validate(row: &DescriptorObservation) -> Result<(), String> {
    if !row.alias_excluded
        || !row.independent_owner
        || !row.descriptor_cloexec
        || !row.close_only_worker_held
        || !row.worker_cipher_read
        || !row.released_after_worker_join
    {
        return Err("STAGE19_CLOSE_ONLY_DESCRIPTOR_TASK_LIFETIME_REQUIRED".into());
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn stage19_descriptor_controls(
    state: tauri::State<'_, crate::state::AppState>,
    webview: tauri::Webview,
) -> Result<DescriptorObservation, String> {
    if webview.label() != "main" || !super::ownership::lease_is_held(&state.data_dir)? {
        return Err("STAGE19_DESCRIPTOR_TRUSTED_OWNER_REQUIRED".into());
    }
    let runtime = super::launch::get();
    let root = runtime
        .admission
        .owned_root
        .join(format!("descriptor-controls-{}", std::process::id()));
    std::fs::create_dir(&root).map_err(|_| "STAGE19_DESCRIPTOR_FRESH_ROOT")?;
    let row = tokio::task::spawn_blocking(move || exercise(&root))
        .await
        .map_err(|_| "STAGE19_DESCRIPTOR_JOIN")??;
    validate(&row)?;
    if !super::ownership::lease_is_held(&state.data_dir)? {
        return Err("STAGE19_MAIN_OWNER_LOST_DURING_DESCRIPTOR_CONTROLS".into());
    }
    use std::io::Write;
    let path = runtime
        .admission
        .owned_root
        .join(format!("descriptors-{}.json", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|_| "STAGE19_DESCRIPTOR_REPORT_CREATE")?;
    let body = serde_json::to_vec(&row).map_err(|_| "STAGE19_DESCRIPTOR_REPORT_ENCODING")?;
    file.write_all(&body)
        .map_err(|_| "STAGE19_DESCRIPTOR_REPORT_WRITE")?;
    file.sync_all()
        .map_err(|_| "STAGE19_DESCRIPTOR_REPORT_SYNC")?;
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stage19_close_only_descriptor_covers_alias_and_worker_shutdown() {
        let root = tempfile::tempdir().unwrap();
        let row = exercise(root.path()).unwrap();
        validate(&row).unwrap();
        let mut bad = row;
        bad.close_only_worker_held = false;
        assert!(
            validate(&bad).is_err(),
            "STAGE19_CLOSE_ONLY_DESCRIPTOR_TASK_LIFETIME_REQUIRED"
        );
    }
}

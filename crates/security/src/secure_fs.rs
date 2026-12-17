//! Shared secure filesystem primitives:
//!
//! - [`ensure_private_dir`] — create/verify an owner-only (`0700`) directory,
//!   rejecting symlinks.
//! - [`open_readonly_nofollow`] / [`read_file_nofollow`] — read regular files
//!   without following symlinks.
//! - [`atomic_write_private`] — pin the parent directory (`O_DIRECTORY | O_NOFOLLOW`),
//!   exclusively create an unpredictable `0600` temp file (`O_CREAT | O_EXCL | O_NOFOLLOW`),
//!   enforce `fchmod(0600)`, write + `sync_all`, atomically rename via `renameat`,
//!   and sync the pinned parent directory.
//! - [`secure_shred_and_unlink`] — pin parent dir, reject symlinks/reparse points
//!   and multi-hardlink aliases, overwrite through the verified regular-file
//!   descriptor, re-verify `(dev, ino)` before `unlinkat`.

use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;

#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};

#[cfg(unix)]
fn is_sync_unsupported(err: &io::Error) -> bool {
    if err.kind() == ErrorKind::Unsupported {
        return true;
    }
    matches!(
        err.raw_os_error(),
        Some(code)
            if code == libc::ENOTSUP
                || code == libc::EOPNOTSUPP
                || code == libc::EINVAL
                || code == libc::ENOTTY
    )
}

#[cfg(unix)]
fn posix_fsync_fd(fd: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: caller passes a valid open file descriptor.
        let rc = unsafe { libc::fsync(fd) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Sync a regular file to disk. On Apple targets, falls back from
/// `F_FULLFSYNC` (`File::sync_all`) to POSIX `fsync(2)` when the filesystem
/// returns `ENOTSUP`/`ENOTTY`/`EINVAL`, while still propagating real errors.
pub fn sync_file(file: &std::fs::File) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        match file.sync_all() {
            Ok(()) => Ok(()),
            Err(err) if is_sync_unsupported(&err) => posix_fsync_fd(file.as_raw_fd()),
            Err(err) => Err(err),
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        file.sync_all()
    }
}

#[cfg(unix)]
fn sync_dir_fd(fd: libc::c_int) -> io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        // Try F_FULLFSYNC first; fall back to fsync(2) on SMB/external FS.
        // SAFETY: valid directory fd.
        if unsafe { libc::fcntl(fd, libc::F_FULLFSYNC) } == 0 {
            return Ok(());
        }
        let full_err = io::Error::last_os_error();
        if !is_sync_unsupported(&full_err) {
            return Err(full_err);
        }
        match posix_fsync_fd(fd) {
            Ok(()) => Ok(()),
            Err(err) if is_sync_unsupported(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        match posix_fsync_fd(fd) {
            Ok(()) => Ok(()),
            Err(err) if is_sync_unsupported(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }
}

#[cfg(unix)]
fn cstring_from_os(s: &std::ffi::OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(|_| io::Error::new(ErrorKind::InvalidInput, "interior NUL"))
}

#[cfg(unix)]
fn open_dir_nofollow(dir: &Path) -> io::Result<OwnedFd> {
    let c_dir = cstring_from_os(dir.as_os_str())?;
    // SAFETY: valid NUL-terminated path and standard open flags.
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a newly opened, owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn fstat_fd(fd: libc::c_int) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `st` is valid writable memory.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

#[cfg(unix)]
fn fstatat_nofollow(dir_fd: libc::c_int, name: &CString) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is open, `name` is NUL-terminated, `st` is writable.
    if unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// Ensure `dir` exists as a real (non-symlink) directory with owner-only
/// permissions (`0700` on Unix). Refuses if `dir` is a symlink or non-directory.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "refusing symlinked private directory",
                    ));
                }
                if !meta.is_dir() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "expected directory, found non-directory",
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(dir)?;
            }
            Err(e) => return Err(e),
        }
        // Pin via O_NOFOLLOW | O_DIRECTORY and tighten permissions on the fd.
        let fd = open_dir_nofollow(dir)?;
        // SAFETY: `fd` is a verified open directory descriptor.
        if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
            let err = io::Error::last_os_error();
            // Some network/exFAT mounts reject chmod; only fail on real I/O errors.
            if !is_sync_unsupported(&err) {
                return Err(err);
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "refusing symlinked private directory",
                    ));
                }
                if !meta.is_dir() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "expected directory, found non-directory",
                    ));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                std::fs::create_dir_all(dir)?;
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

/// Open an existing regular file for reading without following symlinks.
pub fn open_readonly_nofollow(path: &Path) -> io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        let st = fstat_fd(file.as_raw_fd())?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to open non-regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to open symlink or non-regular file",
            ));
        }
        let file = std::fs::File::open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to open non-regular file",
            ));
        }
        Ok(file)
    }
}

/// Read an entire regular file without following symlinks.
pub fn read_file_nofollow(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_readonly_nofollow(path)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Atomically write `content` to `path` with owner-only (`0600`) permissions:
///
/// 1. Pins the parent directory with `O_DIRECTORY | O_NOFOLLOW` (rejecting
///    symlinked parent directories).
/// 2. Exclusively creates an unpredictable sibling temp file with
///    `O_CREAT | O_EXCL | O_NOFOLLOW` and mode `0600` (enforced via `fchmod`).
/// 3. Writes all bytes, flushes, and syncs the file descriptor.
/// 4. Atomically renames via `renameat` within the pinned parent directory
///    (rejecting a symlink at `path` if one is present).
/// 5. Syncs the pinned parent directory so the rename is durable.
pub fn atomic_write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path has no parent directory"))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path has no file name"))?;

    #[cfg(unix)]
    {
        let dir_fd = open_dir_nofollow(parent)?;
        let c_final = cstring_from_os(file_name)?;

        // Reject an existing symlink at the destination before replacing.
        match fstatat_nofollow(dir_fd.as_raw_fd(), &c_final) {
            Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "refusing to replace symlink target",
                ));
            }
            Ok(st) if (st.st_mode & libc::S_IFMT) != libc::S_IFREG => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "refusing to replace non-regular target",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        // Exclusively create an unpredictable sibling temp file inside `dir_fd`.
        let mut tmp_name_c = None;
        let mut tmp_file = None;
        for _ in 0..16 {
            let candidate = format!(".tmp-{}", uuid::Uuid::new_v4().simple());
            let c_cand = CString::new(candidate.as_bytes())
                .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid temp name"))?;
            // SAFETY: `dir_fd` is open, `c_cand` is NUL-terminated.
            let fd = unsafe {
                libc::openat(
                    dir_fd.as_raw_fd(),
                    c_cand.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd >= 0 {
                // SAFETY: `fd` is a newly created descriptor owned by `File`.
                let f = unsafe { std::fs::File::from_raw_fd(fd) };
                tmp_name_c = Some(c_cand);
                tmp_file = Some(f);
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err);
        }

        let (c_tmp, mut file) = match (tmp_name_c, tmp_file) {
            (Some(c), Some(f)) => (c, f),
            _ => {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "failed to allocate unique temp file",
                ));
            }
        };

        let write_res = (|| -> io::Result<()> {
            // Enforce 0600 on the descriptor regardless of process umask.
            // SAFETY: `file` owns a valid open fd.
            if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
                let err = io::Error::last_os_error();
                if !is_sync_unsupported(&err) {
                    return Err(err);
                }
            }
            file.write_all(content)?;
            file.flush()?;
            sync_file(&file)?;
            Ok(())
        })();

        drop(file);
        if let Err(e) = write_res {
            // SAFETY: `dir_fd` and `c_tmp` are valid.
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(e);
        }

        // Re-check destination is not a symlink right before renameat.
        if let Ok(st) = fstatat_nofollow(dir_fd.as_raw_fd(), &c_final)
            && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
        {
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "destination became symlink before rename",
            ));
        }

        // SAFETY: `dir_fd`, `c_tmp`, and `c_final` are valid.
        if unsafe {
            libc::renameat(
                dir_fd.as_raw_fd(),
                c_tmp.as_ptr(),
                dir_fd.as_raw_fd(),
                c_final.as_ptr(),
            )
        } != 0
        {
            let err = io::Error::last_os_error();
            unsafe {
                libc::unlinkat(dir_fd.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(err);
        }

        sync_dir_fd(dir_fd.as_raw_fd())?;
        Ok(())
    }

    #[cfg(not(unix))]
    {
        if std::fs::symlink_metadata(parent)?.file_type().is_symlink() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing symlinked parent directory",
            ));
        }
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && (meta.file_type().is_symlink() || !meta.is_file())
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to replace symlink or non-regular target",
            ));
        }
        let tmp_path = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4().simple()));
        let write_res = (|| -> io::Result<()> {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            f.write_all(content)?;
            f.flush()?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        let _ = file_name;
        Ok(())
    }
}

/// Securely shred (zero-overwrite + fsync) and unlink a regular file:
///
/// - Pins the parent directory (`O_DIRECTORY | O_NOFOLLOW`).
/// - Rejects symlinks, non-regular files, and multi-hardlink aliases (`nlink > 1`)
///   so an attacker-planted link can never cause destructive overwrite of an
///   unrelated file.
/// - Re-verifies `(dev, ino)` of the directory entry immediately before
///   `unlinkat` so a concurrent entry replacement cannot unlink a different file.
pub fn secure_shred_and_unlink(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path has no parent directory"))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path has no file name"))?;

    #[cfg(unix)]
    {
        let dir_fd = open_dir_nofollow(parent)?;
        let c_name = cstring_from_os(file_name)?;

        let pre_st = fstatat_nofollow(dir_fd.as_raw_fd(), &c_name)?;
        let kind = pre_st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to shred symlink",
            ));
        }
        if kind != libc::S_IFREG {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to shred non-regular file",
            ));
        }

        // Open through the pinned parent dir with O_NOFOLLOW.
        // SAFETY: `dir_fd` is open and `c_name` is NUL-terminated.
        let fd = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let open_err = io::Error::last_os_error();
            // If write open failed (e.g. read-only file) and it is still the same
            // non-symlink single-link regular file, fall through to verified unlink.
            if open_err.kind() == ErrorKind::PermissionDenied && pre_st.st_nlink <= 1 {
                tracing::debug!(error = %open_err, "shred overwrite skipped (read-only)");
                let post_st = fstatat_nofollow(dir_fd.as_raw_fd(), &c_name)?;
                if post_st.st_dev != pre_st.st_dev || post_st.st_ino != pre_st.st_ino {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "directory entry replaced before unlink",
                    ));
                }
                if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                return Ok(());
            }
            return Err(open_err);
        }

        // SAFETY: `fd` is a newly opened descriptor owned by `file`.
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        let open_st = fstat_fd(file.as_raw_fd())?;
        if (open_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "opened target is not a regular file",
            ));
        }
        if open_st.st_nlink > 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to shred hard-linked file (nlink > 1)",
            ));
        }

        let len = open_st.st_size.max(0) as usize;
        if len > 0 {
            let overwrite = (|| -> io::Result<()> {
                let zeros = vec![0u8; len.min(8 * 1024 * 1024)];
                let mut written = 0usize;
                while written < len {
                    let chunk_len = (len - written).min(zeros.len());
                    file.write_all(&zeros[..chunk_len])?;
                    written += chunk_len;
                }
                sync_file(&file)
            })();
            if let Err(e) = overwrite {
                tracing::debug!(error = %e, "shred overwrite best-effort step failed");
            }
        }
        drop(file);

        // Verify the directory entry still refers to the exact inode we shredded.
        let post_st = fstatat_nofollow(dir_fd.as_raw_fd(), &c_name)?;
        if post_st.st_dev != open_st.st_dev || post_st.st_ino != open_st.st_ino {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "directory entry replaced between shred and unlink",
            ));
        }
        // SAFETY: `dir_fd` and `c_name` are valid.
        if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        use std::io::Seek;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_WRITE_DATA, FileDispositionInfo, GetFileInformationByHandle,
            SetFileInformationByHandle,
        };

        const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

        fn get_info(f: &std::fs::File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: `f` owns a valid Windows file handle and `info` is valid for writes.
            let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as HANDLE, &mut info) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(info)
        }

        fn is_regular_non_reparse(info: &BY_HANDLE_FILE_INFORMATION) -> bool {
            (info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) == 0
        }

        fn same_object(a: &BY_HANDLE_FILE_INFORMATION, b: &BY_HANDLE_FILE_INFORMATION) -> bool {
            a.dwVolumeSerialNumber == b.dwVolumeSerialNumber
                && a.nFileIndexHigh == b.nFileIndexHigh
                && a.nFileIndexLow == b.nFileIndexLow
        }

        // Reject symlinked / reparse-point parent directory.
        let parent_meta = std::fs::symlink_metadata(parent)?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing symlinked or non-directory parent",
            ));
        }
        let canonical_parent = std::fs::canonicalize(parent)?;
        let bound_path = canonical_parent.join(file_name);

        // 1. Open read-only without following reparse points and inspect handle info.
        let pin = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_DATA | FILE_READ_ATTRIBUTES)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&bound_path)?;
        let pin_info = get_info(&pin)?;
        if !is_regular_non_reparse(&pin_info) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to shred reparse point or non-regular file",
            ));
        }
        if pin_info.nNumberOfLinks > 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "refusing to shred hard-linked file (nlink > 1)",
            ));
        }

        // 2. Re-open writable without following reparse points and verify the
        //    exact same (volume, file_index) and nlink <= 1 before overwriting.
        let len = ((pin_info.nFileSizeHigh as u64) << 32) | (pin_info.nFileSizeLow as u64);
        if len > 0 {
            let mut w = std::fs::OpenOptions::new()
                .access_mode(FILE_WRITE_DATA | FILE_READ_ATTRIBUTES)
                .share_mode(SHARE_ALL)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&bound_path)?;
            let w_info = get_info(&w)?;
            if !is_regular_non_reparse(&w_info) || !same_object(&pin_info, &w_info) {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "writable reopen resolved a different object than the verified pin",
                ));
            }
            if w_info.nNumberOfLinks > 1 {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "refusing to shred hard-linked file (nlink > 1)",
                ));
            }
            let overwrite = (|| -> io::Result<()> {
                w.seek(io::SeekFrom::Start(0))?;
                let zeros = vec![0u8; (len as usize).min(8 * 1024 * 1024)];
                let mut written = 0u64;
                while written < len {
                    let chunk = ((len - written) as usize).min(zeros.len());
                    w.write_all(&zeros[..chunk])?;
                    written += chunk as u64;
                }
                w.sync_all()
            })();
            if let Err(e) = overwrite {
                tracing::debug!(error = %e, "shred overwrite best-effort step failed");
            }
            drop(w);
        }

        // 3. Re-open with DELETE access without following reparse points,
        //    verify exact identity match, and unlink through the verified handle.
        let del = std::fs::OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&bound_path)?;
        let del_info = get_info(&del)?;
        if !is_regular_non_reparse(&del_info) || !same_object(&pin_info, &del_info) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "delete reopen resolved a different object than the verified pin",
            ));
        }
        let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: `del` is a valid handle opened with DELETE access and `disp` is live.
        let ok = unsafe {
            SetFileInformationByHandle(
                del.as_raw_handle() as HANDLE,
                FileDispositionInfo,
                (&disp as *const FILE_DISPOSITION_INFO).cast(),
                std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        drop(del);
        drop(pin);
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (parent, file_name);
        Err(io::Error::new(
            ErrorKind::Unsupported,
            "secure_shred_and_unlink requires handle-based file identity verification",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn atomic_write_private_creates_0600_and_replaces() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("secret.bin");
        atomic_write_private(&target, b"first").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        atomic_write_private(&target, b"second").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"second");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_private_rejects_symlink_destination_and_parent() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"precious").unwrap();

        let link = dir.path().join("dest.link");
        symlink(&victim, &link).unwrap();
        assert!(atomic_write_private(&link, b"overwrite").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");

        let real_sub = dir.path().join("real_sub");
        std::fs::create_dir(&real_sub).unwrap();
        let link_sub = dir.path().join("link_sub");
        symlink(&real_sub, &link_sub).unwrap();
        assert!(atomic_write_private(&link_sub.join("f"), b"x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn secure_shred_rejects_symlink_and_hardlink_without_destroying_victim() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"precious-data").unwrap();

        // Symlink must be refused and victim left untouched.
        let sym = dir.path().join("sym.wav");
        symlink(&victim, &sym).unwrap();
        assert!(secure_shred_and_unlink(&sym).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious-data");

        // Hardlink (nlink == 2) must be refused and victim left untouched.
        let hard = dir.path().join("hard.wav");
        std::fs::hard_link(&victim, &hard).unwrap();
        assert!(secure_shred_and_unlink(&hard).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious-data");

        // Remove the hardlink so victim is back to nlink == 1, then shred succeeds.
        std::fs::remove_file(&hard).unwrap();
        secure_shred_and_unlink(&victim).unwrap();
        assert!(!victim.exists());
    }
}

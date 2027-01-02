//! Pinned-parent, no-follow file-object identity (Stage10 C2 / DB-02).
//!
//! An ordinary check-then-unlink is NOT a globally atomic filesystem
//! operation. This module implements the narrow, platform-supported
//! identity strategy the cleanup drain uses to keep ONE file object
//! pinned from classification through shred/unlink:
//!
//! **Unix (`#[cfg(unix)]`):**
//! 1. open the entry's PARENT directory with `O_DIRECTORY` (following
//!    symlinks on the parent directory so a symlinked `storage_path`
//!    directory works, while pinning that directory fd so all later name
//!    operations go through `unlinkat(dir_fd, name)`, never through a
//!    re-resolved path);
//! 2. `fstatat(.., AT_SYMLINK_NOFOLLOW)` the entry: a symlink (or
//!    non-regular entry) is reported as [`PinError::Symlink`] and NEVER
//!    followed or destructively opened as though it were the authorized
//!    original;
//! 3. `openat(dir_fd, name, O_RDONLY|O_NOFOLLOW)` the file object and
//!    `fstat` it — the returned handle IS the object whose identity
//!    (volume/file ids, length, link count) the caller compares against
//!    the immutable intent's proof;
//! 4. destruction (`unlink`/`shred_and_unlink`) goes through the pinned
//!    parent's `unlinkat`, and a post-unlink `st_nlink` check on the
//!    still-open handle verifies the link removed was the verified
//!    object's.
//!
//! **Windows (`#[cfg(windows)]`):**
//! 1. verify the parent directory exists (distinct [`PinError::ParentNotFound`]
//!    when absent/unmounted or bare relative path with empty parent) and
//!    canonicalize the parent directory;
//! 2. inspect the target entry without following symlinks/reparse points
//!    (`symlink_metadata` + `CreateFile`/OpenOptions with
//!    `FILE_FLAG_OPEN_REPARSE_POINT`) and verify via
//!    `GetFileInformationByHandle` that it is a regular non-reparse file;
//! 3. expose volume serial number, 64-bit file index, link count, and
//!    length via `GetFileInformationByHandle`;
//! 4. on `unlink`/`shred_and_unlink`, re-open with `FILE_FLAG_OPEN_REPARSE_POINT`,
//!    re-verify volume/file-index identity against the pinned handle,
//!    optionally zero-fill + flush on the verified handle, and mark that
//!    exact handle for deletion via `SetFileInformationByHandle(FileDispositionInfo)`.
//!
//! ## Threat boundary (documented, not claimed universal)
//!
//! The artifact guard excludes COOPERATING FerriScribe writers only.
//! Against a hostile/foreign writer swapping the entry between our
//! `fstatat` and `unlinkat` on POSIX there is no atomic defense; the
//! post-unlink link-count check detects the swap afterwards (bounded
//! honest error) but cannot undo it. Advisory locks are not filesystem
//! transactions; unsupported/ambiguous paths (symlinks, non-Unix/Windows
//! platforms, unresolvable aliases) fail CLOSED before destructive IO.

#[cfg(unix)]
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// Why a path could not be pinned to one file object.
#[derive(Debug, thiserror::Error)]
pub enum PinError {
    #[error("bound file object absent")]
    NotFound,
    #[error("bound file's parent directory is absent or unmounted")]
    ParentNotFound,
    #[error("bound path is a symlink — never followed for destruction")]
    Symlink,
    #[error("file-object identity unsupported on this platform")]
    UnsupportedPlatform,
    #[error("bound path has no parent directory component")]
    NoParent,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A failed or unverified removal. Even after OS success the caller must
/// retain the cleanup intent until it can verify removal or absence.
#[derive(Debug, thiserror::Error)]
pub enum UnlinkError {
    #[error("pre-delete file information unavailable")]
    PreStatFailed(#[source] io::Error),
    #[error("delete handle does not match the verified pin")]
    IdentityChangedBeforeDelete,
    #[error("OS file deletion failed")]
    UnlinkOs(#[source] io::Error),
    #[error("post-unlink file information unavailable")]
    PostUnlinkStatFailed(#[source] io::Error),
    #[error("open-handle link count did not drop after unlink")]
    PostUnlinkLinkCountUnchanged { pre_nlink: u64, post_nlink: u64 },
}

/// First-bytes classification of the bound file. `AeadCiphertext` only
/// means the FE1 magic prefix is present — full AEAD authentication is a
/// SEPARATE step performed by the caller on the exact bytes
/// (`medical_security::file_crypto`); a magic prefix alone can never
/// produce a `finalizedAead` cleanup proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteClass {
    AeadCiphertext,
    Plaintext,
}

/// OS file-object identity of a pinned file (Unix `st_dev`/`st_ino`,
/// Windows `dwVolumeSerialNumber`/`nFileIndex`, rendered as non-lossy
/// decimal strings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileObjectId {
    pub volume_id: String,
    pub file_id: String,
    pub nlink: u64,
    pub len: u64,
}

/// One file object pinned behind its parent directory. Holds the open file
/// handle (and on Unix, the pinned parent directory handle); destruction
/// consumes `self` so the handles cannot outlive the operation they
/// authorized.
pub struct PinnedFile {
    #[cfg(unix)]
    parent: File,
    #[cfg(unix)]
    entry_c: CString,
    #[cfg(windows)]
    bound_path: PathBuf,
    entry_name: String,
    canonical_parent: PathBuf,
    handle: File,
    pre_nlink: u64,
}

#[cfg(any(unix, windows))]
impl PinnedFile {
    /// Read the pinned object's FULL bytes through the handle (the exact
    /// object whose identity was verified — never a re-resolved path).
    /// Used by the caller's full-AEAD authentication step.
    pub fn read_all(&mut self) -> io::Result<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut buf = Vec::new();
        self.handle
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.handle.read_to_end(&mut buf))?;
        Ok(buf)
    }

    /// Stream the pinned object's bytes: SHA-256, length and the
    /// first-bytes classification, all through the handle.
    pub fn hash_and_classify(&mut self) -> io::Result<(String, u64, ByteClass)> {
        use sha2::{Digest, Sha256};
        use std::io::{Read, Seek, SeekFrom};
        self.handle.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha256::new();
        let mut first: Option<[u8; 3]> = None;
        let mut prefix = [0u8; 3];
        let mut have = 0usize;
        let mut total = 0u64;
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = self.handle.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            if have < 3 {
                let take = (3 - have).min(n);
                prefix[have..have + take].copy_from_slice(&chunk[..take]);
                have += take;
            }
            hasher.update(&chunk[..n]);
            total += n as u64;
        }
        if have == 3 {
            first = Some(prefix);
        }
        let digest = format!("{:x}", hasher.finalize());
        let class = match first {
            Some(f) if &f == b"FE1" => ByteClass::AeadCiphertext,
            _ => ByteClass::Plaintext,
        };
        Ok((digest, total, class))
    }

    pub fn entry_name(&self) -> &str {
        &self.entry_name
    }

    pub fn canonical_parent(&self) -> &Path {
        &self.canonical_parent
    }

    pub fn pre_nlink(&self) -> u64 {
        self.pre_nlink
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::io::Seek;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, FromRawFd};

    fn fstat(file: &File) -> io::Result<libc::stat> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` writes into the provided `stat` buffer; the fd
        // is owned by the live `File` for the duration of the call.
        if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    impl super::PinnedFile {
        /// Pin `path`'s file object behind its parent directory (see the
        /// module docs for the full sequence). `path`'s final component
        /// must be a regular file — symlinks are refused, never followed.
        pub fn open(path: &Path) -> Result<super::PinnedFile, PinError> {
            let parent = path.parent().ok_or(PinError::NoParent)?;
            if parent.as_os_str().is_empty() {
                return Err(PinError::ParentNotFound);
            }
            let entry = path.file_name().ok_or(PinError::NoParent)?;
            let entry_c =
                CString::new(entry.as_encoded_bytes().to_vec()).map_err(|_| PinError::NoParent)?;

            // 1. Pin the parent directory. Do NOT pass O_NOFOLLOW here so
            //    symlinked storage_path directories work; O_DIRECTORY ensures
            //    we pin a real directory, and O_NOFOLLOW is enforced strictly
            //    on the target file entry via fstatat/openat below.
            let parent_file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY)
                .open(parent)
                .map_err(|e| match e.kind() {
                    io::ErrorKind::NotFound => PinError::ParentNotFound,
                    _ => PinError::Io(e),
                })?;
            let canonical_parent = std::fs::canonicalize(parent).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => PinError::ParentNotFound,
                _ => PinError::Io(e),
            })?;

            // 2. Classify the entry WITHOUT following it.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `fstatat` writes into the provided buffer; the dir
            // fd is owned by the live parent `File` for the call.
            let rc = unsafe {
                libc::fstatat(
                    parent_file.as_raw_fd(),
                    entry_c.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc != 0 {
                let e = io::Error::last_os_error();
                return Err(match e.raw_os_error() {
                    Some(libc::ENOENT) => PinError::NotFound,
                    _ => PinError::Io(e),
                });
            }
            if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK {
                return Err(PinError::Symlink);
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(PinError::Symlink); // non-regular entry: refuse
            }

            // 3. Open the object itself, again without following.
            // SAFETY: `openat` with O_RDONLY|O_NOFOLLOW returns a new fd
            // we immediately wrap in a `File` (closed on drop).
            let fd = unsafe {
                libc::openat(
                    parent_file.as_raw_fd(),
                    entry_c.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                let e = io::Error::last_os_error();
                return Err(match e.raw_os_error() {
                    Some(libc::ENOENT) => PinError::NotFound,
                    // ELOOP = the entry became a symlink between fstatat
                    // and openat — same honest refusal as a symlink.
                    Some(libc::ELOOP) => PinError::Symlink,
                    _ => PinError::Io(e),
                });
            }
            // SAFETY: fd is a freshly-owned, valid descriptor.
            let handle = unsafe { File::from_raw_fd(fd) };
            let live = fstat(&handle).map_err(PinError::Io)?;
            if (live.st_mode & libc::S_IFMT) != libc::S_IFREG {
                return Err(PinError::Symlink);
            }
            Ok(super::PinnedFile {
                parent: parent_file,
                entry_c,
                entry_name: entry.to_string_lossy().into_owned(),
                canonical_parent,
                handle,
                pre_nlink: live.st_nlink as u64,
            })
        }

        /// The pinned object's OS identity.
        pub fn identity(&self) -> io::Result<FileObjectId> {
            let st = fstat(&self.handle)?;
            Ok(FileObjectId {
                volume_id: st.st_dev.to_string(),
                file_id: st.st_ino.to_string(),
                nlink: st.st_nlink as u64,
                len: st.st_size as u64,
            })
        }

        /// Remove the pinned entry through the pinned parent. After the
        /// `unlinkat`, the still-open handle's link count must have
        /// dropped relative to the initial pin. Otherwise we cannot verify
        /// removal of that object, even when the system call succeeded.
        pub fn unlink(self) -> Result<(), UnlinkError> {
            // SAFETY: dir fd + entry name are owned by `self` (live for
            // the call); `unlinkat` performs no user-controlled pointer
            // writes.
            let rc = unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.entry_c.as_ptr(), 0) };
            if rc != 0 {
                return Err(UnlinkError::UnlinkOs(io::Error::last_os_error()));
            }
            Self::verify_link_removed_on(&self.handle, self.pre_nlink)
        }

        /// Re-open the pinned entry with WRITE access through the SAME
        /// pinned parent (O_RDWR|O_NOFOLLOW), verifying by `fstat` that
        /// the writable handle is the SAME object as the verified
        /// read-only handle. The read-only pin stays authoritative for
        /// identity; the writable handle exists only for the shred path.
        pub fn reopen_writable(&self) -> io::Result<File> {
            // SAFETY: `openat` returns a freshly-owned fd we wrap in a
            // `File` (closed on drop).
            let fd = unsafe {
                libc::openat(
                    self.parent.as_raw_fd(),
                    self.entry_c.as_ptr(),
                    libc::O_RDWR | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fd is a freshly-owned, valid descriptor.
            let file = unsafe { File::from_raw_fd(fd) };
            let mine = fstat(&self.handle)?;
            let other = fstat(&file)?;
            if mine.st_dev != other.st_dev || mine.st_ino != other.st_ino {
                return Err(io::Error::other(
                    "writable re-open resolved a different object than the verified pin",
                ));
            }
            Ok(file)
        }

        /// Unlink the pinned PLAINTEXT object via the pinned parent FIRST,
        /// verify the link count dropped, and ONLY THEN zero-fill + fsync
        /// the unlinked inode through a verified writable fd (when
        /// `post_nlink == 0`).
        ///
        /// Unlink-first guarantees that a transient unlink failure (e.g.
        /// read-only parent `EACCES`) or an unexpected process exit
        /// mid-overwrite NEVER leaves mutated bytes on disk at the bound
        /// path — preserving the original SHA-256 so a retry drain can
        /// succeed cleanly (H1), and never corrupting a concurrently added
        /// hardlink when `post_nlink > 0`.
        ///
        /// The overwrite step remains best-effort (APFS copy-on-write means
        /// an overwrite is never a guaranteed physical erasure): a failed
        /// writable reopen or zero-fill is logged and does not override a
        /// verified unlink.
        pub fn shred_and_unlink(self) -> Result<(), UnlinkError> {
            use std::io::Write;
            let len = {
                let st = fstat(&self.handle).map_err(UnlinkError::PreStatFailed)?;
                st.st_size as u64
            };
            // Open the verified writable fd BEFORE unlinking (while the
            // directory entry still exists), WITHOUT writing any bytes yet.
            let writable = self.reopen_writable();
            let PinnedFile {
                parent,
                entry_c,
                handle,
                pre_nlink,
                ..
            } = self;
            // SAFETY: dir fd + entry name are owned by this function (live
            // for the call); `unlinkat` performs no user-controlled pointer
            // writes.
            let rc = unsafe { libc::unlinkat(parent.as_raw_fd(), entry_c.as_ptr(), 0) };
            if rc != 0 {
                // Unlink failed before any bytes were mutated: original
                // SHA-256 stays intact for retry.
                return Err(UnlinkError::UnlinkOs(io::Error::last_os_error()));
            }
            let post_st = fstat(&handle).map_err(UnlinkError::PostUnlinkStatFailed)?;
            let post_nlink = post_st.st_nlink as u64;
            if post_nlink >= pre_nlink {
                return Err(UnlinkError::PostUnlinkLinkCountUnchanged {
                    pre_nlink,
                    post_nlink,
                });
            }
            // Only overwrite once the inode has ZERO remaining directory
            // links (`post_nlink == 0`), so shared hardlinks are never
            // zeroed and a crash mid-shred reclaims the already-unlinked
            // inode immediately on fd close.
            if post_nlink == 0 {
                let overwrite = writable.and_then(|mut w| -> io::Result<()> {
                    w.seek(std::io::SeekFrom::Start(0))?;
                    let zeros = vec![0u8; len.min(8 * 1024 * 1024) as usize];
                    let mut written = 0u64;
                    while written < len {
                        let n = (len - written).min(zeros.len() as u64) as usize;
                        w.write_all(&zeros[..n])?;
                        written += n as u64;
                    }
                    w.sync_all()
                });
                if let Err(e) = overwrite {
                    tracing::debug!(io_kind = ?e.kind(), "shred overwrite best-effort step failed");
                }
            }
            Ok(())
        }

        fn verify_link_removed_on(handle: &File, pre_nlink: u64) -> Result<(), UnlinkError> {
            let st = fstat(handle).map_err(UnlinkError::PostUnlinkStatFailed)?;
            let post_nlink = st.st_nlink as u64;
            if post_nlink >= pre_nlink {
                return Err(UnlinkError::PostUnlinkLinkCountUnchanged {
                    pre_nlink,
                    post_nlink,
                });
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_DATA,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA, FileDispositionInfo,
        GetFileInformationByHandle, SetFileInformationByHandle,
    };

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    fn get_file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `GetFileInformationByHandle` writes into `info`; the handle
        // is owned by the live `File` for the duration of the call.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    fn same_object(a: &BY_HANDLE_FILE_INFORMATION, b: &BY_HANDLE_FILE_INFORMATION) -> bool {
        a.dwVolumeSerialNumber == b.dwVolumeSerialNumber
            && a.nFileIndexHigh == b.nFileIndexHigh
            && a.nFileIndexLow == b.nFileIndexLow
    }

    fn is_regular_non_reparse(info: &BY_HANDLE_FILE_INFORMATION) -> bool {
        (info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)) == 0
    }

    impl super::PinnedFile {
        /// Pin `path`'s file object on Windows. Verifies the parent
        /// directory exists (returning [`PinError::ParentNotFound`] when
        /// absent/unmounted or bare relative path), opens the target with
        /// `FILE_FLAG_OPEN_REPARSE_POINT`, and refuses symlinks/reparse
        /// points and directories.
        pub fn open(path: &Path) -> Result<super::PinnedFile, PinError> {
            let parent = path.parent().ok_or(PinError::NoParent)?;
            if parent.as_os_str().is_empty() {
                return Err(PinError::ParentNotFound);
            }
            let entry = path.file_name().ok_or(PinError::NoParent)?;

            // 1. Verify parent exists and is a directory (follows symlinks on
            //    parent so symlinked storage_path directories work).
            let parent_meta = std::fs::metadata(parent).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => PinError::ParentNotFound,
                _ => PinError::Io(e),
            })?;
            if !parent_meta.is_dir() {
                return Err(PinError::Io(io::Error::other(
                    "bound path parent is not a directory",
                )));
            }
            let canonical_parent = std::fs::canonicalize(parent).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => PinError::ParentNotFound,
                _ => PinError::Io(e),
            })?;
            let bound_path = canonical_parent.join(entry);

            // 2. Inspect entry without following symlinks/reparse points.
            let meta = std::fs::symlink_metadata(&bound_path).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => PinError::NotFound,
                _ => PinError::Io(e),
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(PinError::Symlink);
            }

            // 3. Open the entry without following reparse points and verify
            //    attributes and identity via GetFileInformationByHandle.
            let handle = std::fs::OpenOptions::new()
                .access_mode(FILE_READ_DATA | FILE_READ_ATTRIBUTES)
                .share_mode(SHARE_ALL)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&bound_path)
                .map_err(|e| match e.kind() {
                    io::ErrorKind::NotFound => PinError::NotFound,
                    _ => PinError::Io(e),
                })?;
            let info = get_file_info(&handle).map_err(PinError::Io)?;
            if !is_regular_non_reparse(&info) {
                return Err(PinError::Symlink);
            }

            Ok(super::PinnedFile {
                bound_path,
                entry_name: entry.to_string_lossy().into_owned(),
                canonical_parent,
                handle,
                pre_nlink: info.nNumberOfLinks as u64,
            })
        }

        /// The pinned object's OS identity via `GetFileInformationByHandle`.
        pub fn identity(&self) -> io::Result<FileObjectId> {
            let info = get_file_info(&self.handle)?;
            let file_index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
            let len = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
            Ok(FileObjectId {
                volume_id: info.dwVolumeSerialNumber.to_string(),
                file_id: file_index.to_string(),
                nlink: info.nNumberOfLinks as u64,
                len,
            })
        }

        /// Re-open the bound entry with WRITE access without following
        /// reparse points, verifying that the writable handle resolves the
        /// exact same volume + file index as the pinned read handle.
        pub fn reopen_writable(&self) -> io::Result<File> {
            let file = std::fs::OpenOptions::new()
                .access_mode(FILE_WRITE_DATA | FILE_READ_ATTRIBUTES)
                .share_mode(SHARE_ALL)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.bound_path)?;
            let mine = get_file_info(&self.handle)?;
            let other = get_file_info(&file)?;
            if !is_regular_non_reparse(&other) || !same_object(&mine, &other) {
                return Err(io::Error::other(
                    "writable re-open resolved a different object than the verified pin",
                ));
            }
            Ok(file)
        }

        /// Delete the pinned file by re-opening with `DELETE` access without
        /// following reparse points, re-verifying volume + file index
        /// identity against `self.handle`, and setting `FileDispositionInfo`
        /// directly on the verified handle.
        pub fn unlink(self) -> Result<(), UnlinkError> {
            let del_handle = std::fs::OpenOptions::new()
                .access_mode(DELETE | FILE_READ_ATTRIBUTES)
                .share_mode(SHARE_ALL)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.bound_path)
                .map_err(UnlinkError::UnlinkOs)?;
            let mine = get_file_info(&self.handle).map_err(UnlinkError::PreStatFailed)?;
            let other = get_file_info(&del_handle).map_err(UnlinkError::PreStatFailed)?;
            if !is_regular_non_reparse(&other) || !same_object(&mine, &other) {
                return Err(UnlinkError::IdentityChangedBeforeDelete);
            }
            let disp = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            // SAFETY: `disp` is a valid `FILE_DISPOSITION_INFO` struct for the
            // duration of the call and `del_handle` is a live `File` handle
            // opened with `DELETE` access.
            let ok = unsafe {
                SetFileInformationByHandle(
                    del_handle.as_raw_handle() as HANDLE,
                    FileDispositionInfo,
                    (&disp as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            };
            if ok == 0 {
                return Err(UnlinkError::UnlinkOs(io::Error::last_os_error()));
            }
            // Drop both handles before returning so the directory entry is
            // removed before the caller checks filesystem state.
            drop(del_handle);
            drop(self.handle);
            Ok(())
        }

        /// Mark the verified handle for deletion (`FileDispositionInfo`)
        /// BEFORE performing best-effort zero-fill + flush on the SAME
        /// handle.
        ///
        /// Setting `FileDispositionInfo` first guarantees that:
        /// 1. If opening with `DELETE` or setting disposition fails (e.g.
        ///    AV sharing violation), ZERO bytes are mutated — the original
        ///    SHA-256 stays intact so a retry drain can succeed cleanly.
        /// 2. If the process crashes or exits mid-overwrite, Windows
        ///    deletes the file as soon as handles close (H1).
        ///
        /// If opening with `FILE_WRITE_DATA` fails (e.g. read-only file
        /// where `DELETE` still succeeds), falls back to handle-verified
        /// `self.unlink()` without mutating bytes.
        pub fn shred_and_unlink(self) -> Result<(), UnlinkError> {
            let del_write = std::fs::OpenOptions::new()
                .access_mode(DELETE | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES)
                .share_mode(SHARE_ALL)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.bound_path);
            let mut del_write_handle = match del_write {
                Ok(h) => h,
                Err(e) => {
                    tracing::debug!(
                        io_kind = ?e.kind(),
                        "shred writable+delete open failed; falling back to delete-only unlink"
                    );
                    return self.unlink();
                }
            };
            let mine = get_file_info(&self.handle).map_err(UnlinkError::PreStatFailed)?;
            let other = get_file_info(&del_write_handle).map_err(UnlinkError::PreStatFailed)?;
            if !is_regular_non_reparse(&other) || !same_object(&mine, &other) {
                return Err(UnlinkError::IdentityChangedBeforeDelete);
            }
            let disp = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            // SAFETY: `disp` is a valid `FILE_DISPOSITION_INFO` struct for the
            // duration of the call and `del_write_handle` is a live `File`
            // handle opened with `DELETE` access.
            let ok = unsafe {
                SetFileInformationByHandle(
                    del_write_handle.as_raw_handle() as HANDLE,
                    FileDispositionInfo,
                    (&disp as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            };
            if ok == 0 {
                return Err(UnlinkError::UnlinkOs(io::Error::last_os_error()));
            }
            // Disposition is committed: only zero-fill single-link files so
            // shared hardlinks are never damaged.
            if other.nNumberOfLinks <= 1 {
                let len = ((other.nFileSizeHigh as u64) << 32) | (other.nFileSizeLow as u64);
                let overwrite = (|| -> io::Result<()> {
                    del_write_handle.seek(SeekFrom::Start(0))?;
                    let zeros = vec![0u8; len.min(8 * 1024 * 1024) as usize];
                    let mut written = 0u64;
                    while written < len {
                        let n = (len - written).min(zeros.len() as u64) as usize;
                        del_write_handle.write_all(&zeros[..n])?;
                        written += n as u64;
                    }
                    del_write_handle.sync_all()
                })();
                if let Err(e) = overwrite {
                    tracing::debug!(io_kind = ?e.kind(), "shred overwrite best-effort step failed");
                }
            }
            // Drop both handles before returning so the directory entry is
            // removed before the caller checks filesystem state.
            drop(del_write_handle);
            drop(self.handle);
            Ok(())
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;

    impl super::PinnedFile {
        pub fn open(_path: &Path) -> Result<super::PinnedFile, PinError> {
            // Honest platform refusal: never fake file-object identity on an
            // unsupported OS; the intent stays durable and pending.
            Err(PinError::UnsupportedPlatform)
        }
        pub fn identity(&self) -> io::Result<FileObjectId> {
            unreachable!("PinnedFile cannot be constructed on this platform")
        }
        pub fn read_all(&mut self) -> io::Result<Vec<u8>> {
            unreachable!()
        }
        pub fn hash_and_classify(&mut self) -> io::Result<(String, u64, ByteClass)> {
            unreachable!()
        }
        pub fn unlink(self) -> Result<(), UnlinkError> {
            unreachable!()
        }
        pub fn shred_and_unlink(self) -> Result<(), UnlinkError> {
            unreachable!()
        }
        pub fn entry_name(&self) -> &str {
            unreachable!()
        }
        pub fn canonical_parent(&self) -> &Path {
            unreachable!()
        }
        pub fn pre_nlink(&self) -> u64 {
            unreachable!()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn open_hash_classify_and_identity() {
        let dir = tmp();
        let p = dir.path().join("a.enc");
        std::fs::write(&p, b"FE1\x99ciphertext-bytes").unwrap();
        let mut pinned = PinnedFile::open(&p).unwrap();
        assert_eq!(pinned.entry_name(), "a.enc");
        assert_eq!(
            pinned.canonical_parent(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
        let id = pinned.identity().unwrap();
        assert_eq!(id.nlink, 1);
        assert_eq!(id.len, 20);
        let (sha, len, class) = pinned.hash_and_classify().unwrap();
        assert_eq!(len, 20);
        assert_eq!(class, ByteClass::AeadCiphertext);
        assert_eq!(sha.len(), 64);
        // Re-read matches (handle is rewound by each stream op).
        assert_eq!(
            pinned.read_all().unwrap(),
            b"FE1\x99ciphertext-bytes".to_vec()
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_refused_never_followed() {
        let dir = tmp();
        let target = dir.path().join("real.wav");
        std::fs::write(&target, b"RIFF plaintext").unwrap();
        let link = dir.path().join("alias.enc");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(PinnedFile::open(&link), Err(PinError::Symlink)));
        // Target bytes untouched.
        assert_eq!(std::fs::read(&target).unwrap(), b"RIFF plaintext");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_parent_directory_is_allowed_while_target_symlink_is_refused() {
        let dir = tmp();
        let real_storage = dir.path().join("real_storage");
        std::fs::create_dir(&real_storage).unwrap();
        let linked_storage = dir.path().join("linked_storage");
        std::os::unix::fs::symlink(&real_storage, &linked_storage).unwrap();

        // Regular file inside a symlinked storage_path directory works.
        let regular = real_storage.join("rec.wav");
        std::fs::write(&regular, b"RIFF audio payload").unwrap();
        let via_linked = linked_storage.join("rec.wav");
        let pinned = PinnedFile::open(&via_linked).expect("symlinked parent dir must succeed");
        assert_eq!(
            pinned.canonical_parent(),
            std::fs::canonicalize(&real_storage).unwrap()
        );
        pinned.shred_and_unlink().unwrap();
        assert!(!regular.exists());

        // A symlink target inside the symlinked parent directory is still refused.
        let victim = dir.path().join("victim.wav");
        std::fs::write(&victim, b"do not touch").unwrap();
        let target_link = real_storage.join("bad.wav");
        std::os::unix::fs::symlink(&victim, &target_link).unwrap();
        assert!(matches!(
            PinnedFile::open(&linked_storage.join("bad.wav")),
            Err(PinError::Symlink)
        ));
        assert_eq!(std::fs::read(&victim).unwrap(), b"do not touch");
    }

    #[test]
    fn missing_file_in_existing_parent_is_notfound() {
        let dir = tmp();
        assert!(matches!(
            PinnedFile::open(&dir.path().join("gone.enc")),
            Err(PinError::NotFound)
        ));
    }

    #[test]
    fn missing_parent_and_bare_relative_path_are_parent_not_found() {
        let dir = tmp();
        let unmounted = dir.path().join("unmounted_volume").join("rec.wav");
        assert!(
            matches!(PinnedFile::open(&unmounted), Err(PinError::ParentNotFound)),
            "missing/unmounted parent dir must return ParentNotFound, not NotFound"
        );
        assert!(
            matches!(
                PinnedFile::open(Path::new("bare_relative.wav")),
                Err(PinError::ParentNotFound)
            ),
            "bare relative path with empty parent must return ParentNotFound"
        );
    }

    #[test]
    fn unlink_and_shred_through_pinned_parent() {
        let dir = tmp();
        let p = dir.path().join("p.wav");
        std::fs::write(&p, b"RIFF plaintext bytes here").unwrap();
        let pinned = PinnedFile::open(&p).unwrap();
        pinned.unlink().unwrap();
        assert!(!p.exists());

        let q = dir.path().join("q.wav");
        std::fs::write(&q, b"RIFF more plaintext").unwrap();
        let pinned = PinnedFile::open(&q).unwrap();
        pinned.shred_and_unlink().unwrap();
        assert!(!q.exists());
    }

    #[cfg(unix)]
    fn assert_link_count_unchanged(remove: fn(PinnedFile) -> Result<(), UnlinkError>) {
        let dir = tmp();
        let path = dir.path().join("pinned.wav");
        std::fs::write(&path, b"RIFF synthetic").unwrap();
        let pinned = PinnedFile::open(&path).unwrap();
        assert_eq!(pinned.pre_nlink(), 1);
        std::fs::hard_link(&path, dir.path().join("alias.wav")).unwrap();
        assert_eq!(pinned.identity().unwrap().nlink, 2);
        assert!(matches!(
            remove(pinned),
            Err(UnlinkError::PostUnlinkLinkCountUnchanged {
                pre_nlink: 1,
                post_nlink: 1,
            })
        ));
        assert!(!path.try_exists().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn unlink_reports_unchanged_link_count_after_success() {
        assert_link_count_unchanged(PinnedFile::unlink);
    }

    #[cfg(unix)]
    #[test]
    fn shred_and_unlink_reports_unchanged_link_count_after_success() {
        assert_link_count_unchanged(PinnedFile::shred_and_unlink);
    }

    #[cfg(unix)]
    #[test]
    fn unlink_reports_os_enoent_after_external_removal() {
        let dir = tmp();
        let path = dir.path().join("gone.enc");
        std::fs::write(&path, b"FE1 synthetic").unwrap();
        let pinned = PinnedFile::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(pinned.unlink(), Err(UnlinkError::UnlinkOs(e))
            if e.raw_os_error() == Some(libc::ENOENT)));
    }

    #[test]
    fn hardlink_identity_is_object_level() {
        let dir = tmp();
        let a = dir.path().join("a.enc");
        std::fs::write(&a, b"FE1shared-object").unwrap();
        let b = dir.path().join("b.enc");
        std::fs::hard_link(&a, &b).unwrap();
        let id_a = PinnedFile::open(&a).unwrap().identity().unwrap();
        let id_b = PinnedFile::open(&b).unwrap().identity().unwrap();
        assert_eq!(id_a.file_id, id_b.file_id, "same object, two names");
        assert_eq!(id_a.nlink, 2);
        assert_eq!(id_b.nlink, 2);
    }

    #[cfg(unix)]
    #[test]
    fn h1_shred_and_unlink_failed_unlink_preserves_original_bytes_and_sha_for_retry() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tmp();
        let subdir = dir.path().join("locked_parent");
        std::fs::create_dir(&subdir).unwrap();
        let path = subdir.join("visit.wav");
        let payload = b"RIFF original plaintext payload that must survive failed unlink";
        std::fs::write(&path, payload).unwrap();

        let mut pinned_before = PinnedFile::open(&path).unwrap();
        let (orig_sha, orig_len, _) = pinned_before.hash_and_classify().unwrap();
        let orig_id = pinned_before.identity().unwrap();
        drop(pinned_before);

        // Make parent directory read+execute only (no write -> unlinkat fails EACCES)
        // while the file itself remains writable (so pre-H1 overwrite-first would
        // have zeroed the file and bricked the FileTarget SHA proof!).
        let pinned = PinnedFile::open(&path).unwrap();
        std::fs::set_permissions(&subdir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let res = pinned.shred_and_unlink();
        // Restore write permission immediately so tempdir cleanup always succeeds
        // even if an assertion fails below.
        std::fs::set_permissions(&subdir, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Running as root bypasses 0o555 EACCES; only assert failure for non-root.
        if unsafe { libc::geteuid() } != 0 {
            assert!(
                matches!(res, Err(UnlinkError::UnlinkOs(_))),
                "unlink in read-only parent must fail with UnlinkOs, got {res:?}"
            );
            assert!(path.exists(), "file must still exist after failed unlink");
            assert_eq!(
                std::fs::read(&path).unwrap(),
                payload,
                "H1: failed unlink must NOT mutate file bytes"
            );
            let mut retry_pin = PinnedFile::open(&path).unwrap();
            let (retry_sha, retry_len, _) = retry_pin.hash_and_classify().unwrap();
            let retry_id = retry_pin.identity().unwrap();
            assert_eq!(retry_sha, orig_sha, "SHA-256 must match proof on retry");
            assert_eq!(retry_len, orig_len, "length must match proof on retry");
            assert_eq!(retry_id.file_id, orig_id.file_id, "inode unchanged");

            // Once parent permissions recover, retry shred_and_unlink succeeds cleanly.
            retry_pin
                .shred_and_unlink()
                .expect("retry shred_and_unlink");
            assert!(!path.exists(), "file removed on retry");
        }
    }

    #[cfg(unix)]
    #[test]
    fn h1_shred_and_unlink_does_not_overwrite_concurrent_hardlink() {
        let dir = tmp();
        let path = dir.path().join("pinned_hl.wav");
        let alias = dir.path().join("alias_hl.wav");
        let payload = b"RIFF shared hardlink bytes";
        std::fs::write(&path, payload).unwrap();

        let pinned = PinnedFile::open(&path).unwrap();
        std::fs::hard_link(&path, &alias).unwrap();

        assert!(matches!(
            pinned.shred_and_unlink(),
            Err(UnlinkError::PostUnlinkLinkCountUnchanged {
                pre_nlink: 1,
                post_nlink: 1,
            })
        ));
        assert_eq!(
            std::fs::read(&alias).unwrap(),
            payload,
            "unlink-first must not zero bytes when a concurrent hardlink survives"
        );
    }
}

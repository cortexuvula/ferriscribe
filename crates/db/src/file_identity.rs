//! Pinned-parent, no-follow file-object identity (Stage10 C2 / DB-02).
//!
//! An ordinary check-then-unlink is NOT a globally atomic filesystem
//! operation. This module implements the narrow, platform-supported
//! identity strategy the cleanup drain uses to keep ONE file object
//! pinned from classification through shred/unlink:
//!
//! 1. open the entry's PARENT directory with `O_DIRECTORY|O_NOFOLLOW`
//!    (the pinned parent — all later name operations go through
//!    `unlinkat(dir_fd, name)`, never through a re-resolved path);
//! 2. `fstatat(.., AT_SYMLINK_NOFOLLOW)` the entry: a symlink is
//!    reported as [`PinError::Symlink`] and NEVER followed or
//!    destructively opened as though it were the authorized original;
//! 3. `openat(dir_fd, name, O_RDONLY|O_NOFOLLOW)` the file object and
//!    `fstat` it — the returned handle IS the object whose identity
//!    (volume/file ids, length, link count) the caller compares against
//!    the immutable intent's proof;
//! 4. destruction (`unlink`/`shred_and_unlink`) goes through the pinned
//!    parent's `unlinkat`, and a post-unlink `st_nlink` check on the
//!    still-open handle verifies the link removed was the verified
//!    object's.
//!
//! ## Threat boundary (documented, not claimed universal)
//!
//! The artifact guard excludes COOPERATING FerriScribe writers only.
//! Against a hostile/foreign writer swapping the entry between our
//! `fstatat` and `unlinkat` there is no atomic defense in POSIX; the
//! post-unlink link-count check detects the swap afterwards (bounded
//! honest error) but cannot undo it. Advisory locks are not filesystem
//! transactions; unsupported/ambiguous paths (symlinks, non-Unix
//! platforms, unresolvable aliases) fail CLOSED before destructive IO.

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// Why a path could not be pinned to one file object.
#[derive(Debug, thiserror::Error)]
pub enum PinError {
    #[error("bound file object absent")]
    NotFound,
    #[error("bound path is a symlink — never followed for destruction")]
    Symlink,
    #[error("file-object identity unsupported on this platform")]
    UnsupportedPlatform,
    #[error("bound path has no parent directory component")]
    NoParent,
    #[error(transparent)]
    Io(#[from] io::Error),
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
/// rendered as non-lossy decimal strings).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileObjectId {
    pub volume_id: String,
    pub file_id: String,
    pub nlink: u64,
    pub len: u64,
}

/// One file object pinned behind its parent directory. Holds the parent
/// directory handle and the open file handle; destruction consumes `self`
/// so the handles cannot outlive the operation they authorized.
pub struct PinnedFile {
    parent: File,
    entry_c: CString,
    entry_name: String,
    canonical_parent: PathBuf,
    handle: File,
    pre_nlink: u64,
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
            let entry = path.file_name().ok_or(PinError::NoParent)?;
            let entry_c =
                CString::new(entry.as_encoded_bytes().to_vec()).map_err(|_| PinError::NoParent)?;

            // 1. Pin the parent directory (no-follow on the final
            //    component: a symlinked directory is not our data dir).
            let parent_file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(parent)
                .map_err(|e| match e.kind() {
                    io::ErrorKind::NotFound => PinError::NotFound,
                    _ => PinError::Io(e),
                })?;
            let canonical_parent = std::fs::canonicalize(parent).map_err(PinError::Io)?;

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

        /// Read the pinned object's FULL bytes through the handle (the
        /// exact object whose identity was verified — never a re-resolved
        /// path). Used by the caller's full-AEAD authentication step.
        pub fn read_all(&mut self) -> io::Result<Vec<u8>> {
            let mut buf = Vec::new();
            self.handle
                .seek(std::io::SeekFrom::Start(0))
                .and_then(|_| std::io::Read::read_to_end(&mut self.handle, &mut buf))?;
            Ok(buf)
        }

        /// Stream the pinned object's bytes: SHA-256, length and the
        /// first-bytes classification, all through the handle.
        pub fn hash_and_classify(&mut self) -> io::Result<(String, u64, ByteClass)> {
            use sha2::{Digest, Sha256};
            self.handle.seek(std::io::SeekFrom::Start(0))?;
            let mut hasher = Sha256::new();
            let mut first: Option<[u8; 3]> = None;
            let mut prefix = [0u8; 3];
            let mut have = 0usize;
            let mut total = 0u64;
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let n = std::io::Read::read(&mut self.handle, &mut chunk)?;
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

        /// Remove the pinned entry through the pinned parent. After the
        /// `unlinkat`, the still-open handle's link count must have
        /// dropped by exactly one — otherwise the entry we removed was
        /// not the object we verified (a foreign swap), which is reported
        /// honestly instead of claimed as a clean removal.
        pub fn unlink(self) -> io::Result<()> {
            // SAFETY: dir fd + entry name are owned by `self` (live for
            // the call); `unlinkat` performs no user-controlled pointer
            // writes.
            let rc = unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.entry_c.as_ptr(), 0) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            self.verify_link_removed()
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

        /// Shred the pinned PLAINTEXT object (zero-fill + fsync through a
        /// writable handle of the SAME object), then unlink via the pinned
        /// parent. Never used for shared objects: the caller refuses when
        /// the link count is above one — zeroing shared bytes would damage
        /// another owner's audio.
        ///
        /// The overwrite step is best-effort, matching the product's
        /// existing plaintext-erasure semantics (APFS copy-on-write means
        /// an overwrite is never a guaranteed physical erasure): a failed
        /// zero-fill is logged and the unlink still runs — the RETURN
        /// value is the unlink + identity-verification result.
        pub fn shred_and_unlink(self) -> io::Result<()> {
            use std::io::Write;
            let len = {
                let st = fstat(&self.handle)?;
                st.st_size as u64
            };
            let overwrite = self.reopen_writable().and_then(|mut w| -> io::Result<()> {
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
                tracing::debug!(error = %e, "shred overwrite best-effort step failed");
            }
            let rc = unsafe { libc::unlinkat(self.parent.as_raw_fd(), self.entry_c.as_ptr(), 0) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
            Self::verify_link_removed_on(&self.handle, self.pre_nlink)
        }

        fn verify_link_removed(self) -> io::Result<()> {
            Self::verify_link_removed_on(&self.handle, self.pre_nlink)
        }

        fn verify_link_removed_on(handle: &File, pre_nlink: u64) -> io::Result<()> {
            let st = fstat(handle)?;
            let post = st.st_nlink as u64;
            if post >= pre_nlink {
                return Err(io::Error::other(
                    "post-unlink link count did not drop — removed entry was not the verified object",
                ));
            }
            Ok(())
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
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    impl super::PinnedFile {
        pub fn open(_path: &Path) -> Result<super::PinnedFile, PinError> {
            // Honest platform refusal: a Unix inode identity is never
            // faked on another OS; the intent stays durable and pending.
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
        pub fn unlink(self) -> io::Result<()> {
            unreachable!()
        }
        pub fn shred_and_unlink(self) -> io::Result<()> {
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

    #[test]
    fn missing_is_notfound() {
        let dir = tmp();
        assert!(matches!(
            PinnedFile::open(&dir.path().join("gone.enc")),
            Err(PinError::NotFound)
        ));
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
}

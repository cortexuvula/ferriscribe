// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT
// Stage19: locator only. The upstream Unix transport is unchanged.
use std::path::{Path, PathBuf};

pub const IDENTIFIER: &str = "com.ferriscribe.synthetic.db-safety.stage19";

pub fn validate(root: &Path, namespace: &str, identifier: &str) -> Result<PathBuf, &'static str> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    let uid = unsafe { geteuid() };
    if identifier != IDENTIFIER
        || namespace.len() != 36
        || !namespace.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
        || namespace == "00000000-0000-0000-0000-000000000000"
    {
        return Err("synthetic identity/namespace refused");
    }
    let allowed =
        Path::new("/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage19");
    if !root.to_str().is_some_and(|p| {
        p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
    }) || !root.is_absolute()
        || !root.starts_with(allowed)
        || root == allowed
        || root.canonicalize().map_err(|_| "root missing")? != root
    {
        return Err("root canonical scope refused");
    }
    let mut component_path = PathBuf::new();
    for component in root.components() {
        component_path.push(component);
        if std::fs::symlink_metadata(&component_path)
            .map_err(|_| "root component missing")?
            .file_type()
            .is_symlink()
        {
            return Err("root symlink refused");
        }
    }
    let meta = std::fs::symlink_metadata(root).map_err(|_| "root metadata refused")?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err("root ownership/protection refused");
    }
    let socket = root.join("s");
    // Darwin sockaddr_un.sun_path has 104 bytes including the terminating NUL.
    if socket.as_os_str().as_bytes().len() >= 104 {
        return Err("socket path too long");
    }
    let marker = root.join(".stage19-run");
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x100 | 0x1000000)
        .open(marker)
        .map_err(|_| "namespace marker open refused")?; // Darwin O_NOFOLLOW | O_CLOEXEC
    let meta = file.metadata().map_err(|_| "namespace fstat refused")?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() != 36
    {
        return Err("namespace marker protection refused");
    }
    let mut body = String::new();
    file.read_to_string(&mut body)
        .map_err(|_| "namespace read refused")?;
    if body != namespace {
        return Err("namespace collision/tamper refused");
    }
    match std::fs::symlink_metadata(&socket) {
        Ok(meta)
            if meta.file_type().is_socket() && meta.uid() == uid && meta.mode() & 0o077 == 0 => {}
        Ok(_) => return Err("socket type/ownership/alias collision refused"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("socket metadata refused"),
    }
    Ok(socket)
}

static LOCATOR: std::sync::OnceLock<(PathBuf, String)> = std::sync::OnceLock::new();

/// Must be called after hash-bound application admission, before plugin setup.
/// Missing configuration never falls back to the production socket.
pub fn configure(root: &Path, namespace: &str, identifier: &str) -> Result<(), &'static str> {
    validate(root, namespace, identifier)?;
    LOCATOR
        .set((root.to_path_buf(), namespace.to_owned()))
        .map_err(|_| "locator already configured")
}

pub fn socket_path(identifier: &str) -> Result<PathBuf, &'static str> {
    let (root, namespace) = LOCATOR.get().ok_or("synthetic locator missing")?;
    validate(root, namespace, identifier)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    const RUN: &str = "ad2495c9-4e20-453d-a166-2c2b3b075419";
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let parent = Path::new(
                "/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage19/author",
            );
            let root = parent.join(format!("l{}", std::process::id()));
            std::fs::create_dir(&root).unwrap();
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            let marker = root.join(".stage19-run");
            std::fs::write(&marker, RUN).unwrap();
            std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }
    #[test]
    fn stage19_locator_refuses_unowned_aliased_tampered_colliding_and_long_resources() {
        let f = Fixture::new();
        let root = &f.0;
        assert_eq!(validate(root, RUN, IDENTIFIER).unwrap(), root.join("s"));
        assert!(
            validate(root, RUN, "com.ferriscribe.app").is_err(),
            "wrong identifier"
        );
        assert!(validate(root, "", IDENTIFIER).is_err(), "missing namespace");
        assert!(
            validate(root, "bd2495c9-4e20-453d-a166-2c2b3b075419", IDENTIFIER).is_err(),
            "namespace collision"
        );
        assert!(
            validate(Path::new("relative"), RUN, IDENTIFIER).is_err(),
            "relative root"
        );
        assert!(
            validate(&root.join("absent"), RUN, IDENTIFIER).is_err(),
            "missing root"
        );
        let alias = root.join("alias");
        symlink(root, &alias).unwrap();
        assert!(validate(&alias, RUN, IDENTIFIER).is_err(), "root alias");
        assert!(
            validate(&root.join(".."), RUN, IDENTIFIER).is_err(),
            "parent alias"
        );
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(validate(root, RUN, IDENTIFIER).is_err(), "unprotected root");
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(root.join("s"), b"SYNTHETIC_COLLISION").unwrap();
        assert!(
            validate(root, RUN, IDENTIFIER).is_err(),
            "regular-file socket collision"
        );
        std::fs::remove_file(root.join("s")).unwrap();
        symlink(root.join(".stage19-run"), root.join("s")).unwrap();
        assert!(validate(root, RUN, IDENTIFIER).is_err(), "socket alias");
        std::fs::remove_file(root.join("s")).unwrap();
        std::fs::write(root.join(".stage19-run"), b"TAMPERED").unwrap();
        assert!(
            validate(root, RUN, IDENTIFIER).is_err(),
            "tampered root marker"
        );
        std::fs::write(root.join(".stage19-run"), RUN).unwrap();
        let long = root.join("x".repeat(104));
        std::fs::create_dir(&long).unwrap();
        std::fs::set_permissions(&long, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(long.join(".stage19-run"), RUN).unwrap();
        assert!(
            validate(&long, RUN, IDENTIFIER).is_err(),
            "sockaddr_un length checked before connect"
        );
    }
}

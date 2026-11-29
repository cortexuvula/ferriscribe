//! Compile-time-only Stage19 native admission. Never used by the default build.
use std::path::{Path, PathBuf};
pub mod backup;
pub(crate) mod descriptors;
pub(crate) mod edits;
pub(crate) mod failure;
pub mod fixtures;
pub(crate) mod journey;
pub mod launch;
pub mod mobile;
pub mod ownership;
pub mod probe;
pub(crate) mod readback;
pub(crate) mod recovery;
pub mod runtime;
pub mod shutdown;

pub const IDENTIFIER: &str = "com.ferriscribe.synthetic.db-safety.stage19";

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub path: PathBuf,
    pub sha256: String,
}
#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    pub schema_version: u32,
    pub kind: String,
    pub run_id: uuid::Uuid,
    pub identifier: String,
    pub owned_root: PathBuf,
    pub binary: Pin,
    pub config: Pin,
    pub policy: Pin,
    pub assets: Vec<Pin>,
}

pub fn validate(admission: &Admission) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    if admission.schema_version != 1
        || admission.kind != "stage19-synthetic-native"
        || admission.identifier != IDENTIFIER
        || admission.run_id.is_nil()
        || admission.assets.is_empty()
    {
        return Err("synthetic admission identity/version/assets refused".into());
    }
    let root = &admission.owned_root;
    if !root.to_str().is_some_and(|p| {
        p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
    }) || !root.is_absolute()
        || root.canonicalize().map_err(|_| "root missing")? != *root
    {
        return Err("noncanonical root refused".into());
    }
    let allowed =
        Path::new("/Users/cortexuvula/.hermes/ops/ferriscribe-db-safety-20261105/stage19");
    if !root.starts_with(allowed) || root == allowed {
        return Err("root outside owned Stage19 fixtures refused".into());
    }
    let uid = unsafe { libc::geteuid() };
    let meta = std::fs::symlink_metadata(root).map_err(|_| "root metadata unavailable")?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err("root ownership/protection refused".into());
    }
    let mut unique = std::collections::HashSet::new();
    for pin in [&admission.binary, &admission.config, &admission.policy]
        .into_iter()
        .chain(admission.assets.iter())
    {
        if !pin.path.starts_with(root)
            || pin.path == *root
            || !unique.insert(pin.path.clone())
            || pin.sha256.len() != 64
            || !pin
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("artifact path/hash vocabulary refused".into());
        }
        // Reject every symlink component, including directory aliases. The
        // checked file descriptor below, not a later pathname reopen, is hashed.
        let mut component_path = PathBuf::new();
        for component in pin.path.components() {
            component_path.push(component);
            let meta = std::fs::symlink_metadata(&component_path)
                .map_err(|_| "artifact component missing")?;
            if meta.file_type().is_symlink() {
                return Err("artifact symlink refused".into());
            }
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&pin.path)
            .map_err(|_| "artifact open refused")?;
        let before = file.metadata().map_err(|_| "artifact fstat refused")?;
        if !before.is_file() || before.uid() != uid || before.mode() & 0o077 != 0 {
            return Err("artifact ownership/protection refused".into());
        }
        let mut hasher = Sha256::new();
        let mut buf = [0_u8; 65536];
        loop {
            let count = file.read(&mut buf).map_err(|_| "artifact read refused")?;
            if count == 0 {
                break;
            }
            hasher.update(&buf[..count]);
        }
        let after = file.metadata().map_err(|_| "artifact post-fstat refused")?;
        if before.dev() != after.dev()
            || before.ino() != after.ino()
            || before.len() != after.len()
            || before.mtime() != after.mtime()
            || before.mtime_nsec() != after.mtime_nsec()
            || hex::encode(hasher.finalize()) != pin.sha256
        {
            return Err("artifact binding mismatch".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn pin(root: &Path, name: &str) -> Pin {
        let path = root.join(name);
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&path, b"SYNTHETIC_STAGE19").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        Pin {
            path,
            sha256: hex::encode(Sha256::digest(b"SYNTHETIC_STAGE19")),
        }
    }
    pub(super) fn fixture() -> (tempfile::TempDir, Admission) {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let adm = Admission {
            schema_version: 1,
            kind: "stage19-synthetic-native".into(),
            run_id: uuid::Uuid::new_v4(),
            identifier: IDENTIFIER.into(),
            owned_root: root_path.clone(),
            binary: pin(&root_path, "native"),
            config: pin(&root_path, "config.json"),
            policy: pin(&root_path, "policy.sb"),
            assets: vec![pin(&root_path, "driver.js")],
        };
        (root, adm)
    }
    #[test]
    fn stage19_native_admission_rejects_wrong_identity_version_and_empty_assets() {
        let (_root, good) = fixture();
        assert!(validate(&good).is_ok());
        let mut bad = good.clone();
        bad.identifier = "com.ferriscribe.app".into();
        assert!(validate(&bad).is_err(), "production identity must refuse");
        let mut bad = good.clone();
        bad.schema_version = 0;
        assert!(validate(&bad).is_err(), "wrong version must refuse");
        let mut bad = good;
        bad.assets.clear();
        assert!(validate(&bad).is_err(), "missing assets must refuse");
    }
    #[test]
    fn stage19_native_admission_rejects_tamper_missing_outside_and_symlink() {
        use std::os::unix::fs::symlink;
        let (_root, good) = fixture();
        for field in ["binary", "config", "policy", "asset"] {
            let mut bad = good.clone();
            let p = match field {
                "binary" => &mut bad.binary,
                "config" => &mut bad.config,
                "policy" => &mut bad.policy,
                _ => &mut bad.assets[0],
            };
            p.sha256 = "0".repeat(64);
            assert!(validate(&bad).is_err(), "tampered {field} must refuse");
        }
        let mut missing = good.clone();
        missing.config.path = good.owned_root.join("absent");
        assert!(validate(&missing).is_err(), "missing config must refuse");
        let outside = tempfile::tempdir().unwrap();
        let mut bad = good.clone();
        bad.config = pin(outside.path(), "outside");
        assert!(validate(&bad).is_err(), "outside config must refuse");
        let alias = good.owned_root.join("alias");
        symlink(&good.config.path, &alias).unwrap();
        let mut bad = good;
        bad.config.path = alias;
        assert!(validate(&bad).is_err(), "symlink config must refuse");
    }
}

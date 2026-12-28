//! Fork hardening: refuse credential and settings files that other local users could read
//! or swap out, the way `ssh` refuses a private key with loose permissions.
//!
//! Why it matters here:
//! - the OCI API key signs requests for your whole tenancy;
//! - the settings file names `SSH_KEY_FILE`, and whoever controls that file (or the `.pub`
//!   it points to) gets root on the instance this tool launches;
//! - the notify file holds a bot token.

use std::path::Path;

use anyhow::Result;

use crate::exit::UsageError;

/// How strict to be about a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Secret (API key, OCI config, notify tokens): owner-only, like `chmod 600`.
    Secret,
    /// Not secret, but must not be writable by anyone else (settings, SSH public key).
    Trusted,
}

/// Check `path` (and the directory it is in) before trusting its contents.
pub fn check(path: &Path, label: &str, kind: Kind) -> Result<()> {
    imp::check(path, label, kind)
}

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    use super::{Kind, UsageError};

    fn euid() -> u32 {
        // SAFETY: geteuid has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }

    fn trusted_owner(uid: u32) -> bool {
        uid == euid() || uid == 0
    }

    pub fn check(path: &Path, label: &str, kind: Kind) -> anyhow::Result<()> {
        let fail = |why: String| -> anyhow::Result<()> {
            Err(UsageError::new(format!("{label} {}: {why}", path.display())).into())
        };
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) => return fail(e.to_string()),
        };
        if !meta.is_file() {
            return fail("not a regular file".into());
        }
        if !trusted_owner(meta.uid()) {
            return fail(format!(
                "owned by uid {}, expected you (uid {}) or root",
                meta.uid(),
                euid()
            ));
        }
        let mode = meta.mode() & 0o7777;
        match kind {
            Kind::Secret if mode & 0o077 != 0 => {
                return fail(format!(
                    "permissions {mode:04o} are too open; run: chmod 600 {}",
                    path.display()
                ));
            }
            Kind::Trusted if mode & 0o022 != 0 => {
                return fail(format!(
                    "permissions {mode:04o} let others modify it; run: chmod go-w {}",
                    path.display()
                ));
            }
            _ => {}
        }
        // The directory must not let others replace the file either (check both the path as
        // given and where a symlink really points).
        let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        for file in [path, real.as_path()] {
            let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) else {
                continue;
            };
            let Ok(dmeta) = std::fs::metadata(dir) else {
                continue;
            };
            let dmode = dmeta.mode();
            let sticky = dmode & 0o1000 != 0;
            if !trusted_owner(dmeta.uid()) && !sticky {
                return fail(format!(
                    "its directory {} is owned by uid {}",
                    dir.display(),
                    dmeta.uid()
                ));
            }
            if dmode & 0o022 != 0 && !sticky {
                return fail(format!(
                    "its directory {} is writable by others ({:04o}); run: chmod go-w {}",
                    dir.display(),
                    dmode & 0o7777,
                    dir.display()
                ));
            }
        }
        Ok(())
    }
}

#[cfg(not(unix))]
mod imp {
    use std::path::Path;

    use super::Kind;

    pub fn check(path: &Path, label: &str, _kind: Kind) -> anyhow::Result<()> {
        if path.is_file() {
            Ok(())
        } else {
            Err(super::UsageError::new(format!("{label} {}: not a file", path.display())).into())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn file(dir: &Path, name: &str, mode: u32) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, "x").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[test]
    fn secret_files_must_be_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(check(&file(dir.path(), "a", 0o600), "key", Kind::Secret).is_ok());
        assert!(check(&file(dir.path(), "b", 0o400), "key", Kind::Secret).is_ok());
        for mode in [0o640, 0o604, 0o644, 0o660, 0o666] {
            let err = check(
                &file(dir.path(), &format!("m{mode:o}"), mode),
                "key",
                Kind::Secret,
            )
            .unwrap_err();
            assert!(err.to_string().contains("chmod 600"), "{mode:o}: {err}");
        }
    }

    #[test]
    fn trusted_files_must_not_be_writable_by_others() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check(&file(dir.path(), "a", 0o644), "settings", Kind::Trusted).is_ok());
        assert!(check(&file(dir.path(), "b", 0o664), "settings", Kind::Trusted).is_err());
        assert!(check(&file(dir.path(), "c", 0o646), "settings", Kind::Trusted).is_err());
    }

    #[test]
    fn world_writable_directory_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = file(dir.path(), "a", 0o600);
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            check(&p, "key", Kind::Secret)
                .unwrap_err()
                .to_string()
                .contains("directory")
        );
        // sticky like /tmp is fine (others cannot replace our file)
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(check(&p, "key", Kind::Secret).is_ok());
    }

    #[test]
    fn symlink_to_loose_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let target = file(dir.path(), "t", 0o644);
        let link = dir.path().join("l");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(check(&link, "key", Kind::Secret).is_err());
    }

    #[test]
    fn directories_and_missing_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check(dir.path(), "key", Kind::Secret).is_err());
        assert!(check(&dir.path().join("nope"), "key", Kind::Secret).is_err());
    }
}

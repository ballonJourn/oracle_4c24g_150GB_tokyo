//! Service-mode state (fork): `--state-dir DIR` keeps three files there.
//!
//! - `DONE`    the instance exists. Every later start exits 0 at once and launches nothing.
//! - `STOPPED` a permanent error (auth, bad OCID, LimitExceeded, bad settings). Starts refuse
//!   until a human removes it, so a supervisor cannot loop on a broken config.
//! - `lock`    held for the whole run: two copies can never hunt at the same time.
//!
//! Files are created owner-only and never through a symlink, because the directory belongs
//! to the service user and root tooling may look at it.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::exit::UsageError;

pub struct State {
    dir: PathBuf,
    _lock: File,
}

impl State {
    /// `Ok(None)` when DONE is present (nothing to do).
    pub fn open(dir: &Path) -> Result<Option<Self>> {
        check_dir(dir)?;
        let done = dir.join("DONE");
        if done.exists() {
            let what = std::fs::read_to_string(&done).unwrap_or_default();
            println!(
                "DONE ({}): {} - nothing to launch.",
                done.display(),
                oci_arm_catcher_core::clean(what.trim(), 300)
            );
            return Ok(None);
        }
        let stopped = dir.join("STOPPED");
        if stopped.exists() {
            let why = std::fs::read_to_string(&stopped).unwrap_or_default();
            bail!(
                "STOPPED ({}): {}\nfix the cause, then delete that file to hunt again",
                stopped.display(),
                oci_arm_catcher_core::clean(why.trim(), 600)
            );
        }
        let lock = create(&dir.join("lock"), false)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!(
                    "another oci-arm-catcher run holds {}",
                    dir.join("lock").display()
                )
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        Ok(Some(Self {
            dir: dir.to_owned(),
            _lock: lock,
        }))
    }

    /// Record success. An error here is reported but the instance exists either way.
    pub fn done(&self, instance_id: &str) -> Result<()> {
        write_atomic(&self.dir, "DONE", &format!("{instance_id}\n{}\n", now()))
    }

    /// Record a permanent stop (best effort).
    pub fn stopped(&self, reason: &str) {
        let reason = oci_arm_catcher_core::clean(reason, 1000);
        if let Err(e) = write_atomic(&self.dir, "STOPPED", &format!("{}\n{reason}\n", now())) {
            eprintln!("cannot write STOPPED marker: {e}");
        }
    }
}

fn now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("unix-time {secs}")
}

fn write_atomic(dir: &Path, name: &str, content: &str) -> Result<()> {
    let tmp = dir.join(format!(".{name}.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = create(&tmp, true)?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, dir.join(name))?;
    Ok(())
}

#[cfg(unix)]
fn create(path: &Path, exclusive: bool) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut o = OpenOptions::new();
    o.write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW);
    if exclusive {
        o.create_new(true);
    } else {
        o.create(true);
    }
    Ok(o.open(path)
        .map_err(|e| UsageError::new(format!("{}: {e}", path.display())))?)
}

#[cfg(not(unix))]
fn create(path: &Path, exclusive: bool) -> Result<File> {
    let mut o = OpenOptions::new();
    o.write(true);
    if exclusive {
        o.create_new(true);
    } else {
        o.create(true);
    }
    Ok(o.open(path)?)
}

#[cfg(unix)]
fn check_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| UsageError::new(format!("state dir {}: {e}", dir.display())))?;
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if !meta.is_dir() {
        bail!(UsageError::new(format!(
            "state dir {} is not a directory (or is a symlink)",
            dir.display()
        )));
    }
    if meta.uid() != euid && meta.uid() != 0 {
        bail!(UsageError::new(format!(
            "state dir {} is owned by uid {}",
            dir.display(),
            meta.uid()
        )));
    }
    if meta.mode() & 0o022 != 0 {
        bail!(UsageError::new(format!(
            "state dir {} is writable by others; chmod 700 it",
            dir.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_dir(dir: &Path) -> Result<()> {
    if dir.is_dir() {
        Ok(())
    } else {
        bail!("state dir {} not found", dir.display())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    #[test]
    fn done_short_circuits_and_stopped_refuses() {
        let d = dir();
        let s = State::open(d.path()).unwrap().unwrap();
        s.done("ocid1.instance.oc1.ap-tokyo-1.x").unwrap();
        drop(s);
        assert!(State::open(d.path()).unwrap().is_none());
        let mode = std::fs::metadata(d.path().join("DONE"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let d = dir();
        State::open(d.path())
            .unwrap()
            .unwrap()
            .stopped("LimitExceeded\x1b[2J");
        let err = State::open(d.path()).err().unwrap().to_string();
        assert!(
            err.contains("STOPPED") && err.contains("LimitExceeded") && !err.contains('\x1b'),
            "{err}"
        );
    }

    #[test]
    fn second_run_is_locked_out() {
        let d = dir();
        let _first = State::open(d.path()).unwrap().unwrap();
        let err = State::open(d.path()).err().unwrap().to_string();
        assert!(err.contains("another"), "{err}");
    }

    #[test]
    fn symlinked_lock_or_loose_dir_is_refused() {
        let d = dir();
        let target = d.path().join("victim");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, d.path().join("lock")).unwrap();
        assert!(
            State::open(d.path()).is_err(),
            "must not follow a planted symlink"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");

        let d = dir();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(State::open(d.path()).is_err());
    }
}

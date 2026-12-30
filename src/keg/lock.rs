//! Formula and cask locks: `var/homebrew/locks/<name>.formula.lock` with
//! `flock(LOCK_EX | LOCK_NB)`.
//!
//! Ported from `Library/Homebrew/lock_file.rb` (plus `lock_file/formula_lock.rb`
//! and `lock_file/cask_lock.rb`). The contention message is
//! `OperationInProgressError`'s (`exceptions.rb`):
//!
//! ```text
//! A `brew` process has already locked <locked path>.
//! Please wait for it to finish or terminate it to continue.
//! ```
//!
//! The locked path is the rack (`$CELLAR/<name>`) for formulae and
//! `$PREFIX/Caskroom/<token>` for casks; the lock file itself lives in
//! `$PREFIX/var/homebrew/locks`.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::error::{Error, Result};

/// A held `flock`. Dropping it releases the lock (the file is closed).
#[derive(Debug)]
pub struct Lock {
    _file: File,
    path: PathBuf,
}

impl Lock {
    /// Path of the lock file itself.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// `$PREFIX/var/homebrew/locks/<name>.formula.lock`, guarding `$CELLAR/<name>`.
pub fn lock_formula(cfg: &Config, name: &str) -> Result<Lock> {
    lock(cfg, name, "formula", &cfg.rack(name))
}

/// `$PREFIX/var/homebrew/locks/<token>.cask.lock`, guarding `$PREFIX/Caskroom/<token>`.
pub fn lock_cask(cfg: &Config, token: &str) -> Result<Lock> {
    lock(cfg, token, "cask", &cfg.caskroom().join(token))
}

/// `DownloadLock`: `$PREFIX/var/homebrew/locks/<file name>.download.lock`,
/// guarding the file a download is written to.
pub fn lock_download(cfg: &Config, path: &Path) -> Result<Lock> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    lock(cfg, &name, "download", path)
}

/// `DownloadLock::MAX_WAIT_SECONDS`.
const DOWNLOAD_MAX_WAIT: Duration = Duration::from_secs(180);

/// `DownloadLock#lock_or_wait`: another process fetching the same file is
/// worth waiting for, since its download can be used afterwards.
pub fn lock_download_or_wait(cfg: &Config, path: &Path, quiet: bool) -> Result<Lock> {
    wait_for_download_lock(cfg, path, quiet, DOWNLOAD_MAX_WAIT)
}

fn wait_for_download_lock(
    cfg: &Config,
    path: &Path,
    quiet: bool,
    max_wait: Duration,
) -> Result<Lock> {
    let mut waiting_since: Option<Instant> = None;
    loop {
        match lock_download(cfg, path) {
            Err(Error::User(message)) => {
                let since = *waiting_since.get_or_insert_with(|| {
                    if !quiet {
                        crate::output::opoo(&format!(
                            "Waiting for another Homebrew process to finish downloading {}...",
                            path.display()
                        ));
                    }
                    Instant::now()
                });
                if since.elapsed() >= max_wait {
                    return Err(Error::User(message));
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            other => return other,
        }
    }
}

fn lock(cfg: &Config, name: &str, kind: &str, locked_path: &Path) -> Result<Lock> {
    let dir = cfg.locks_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.{kind}.lock"));

    // `lock_file.rb` retries when the file it locked was unlinked between the
    // open and the flock, so that two processes never hold locks on files with
    // different inodes.
    for _ in 0..8 {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        set_cloexec(&file);
        // SAFETY: `fd` is a valid open descriptor for the lifetime of the call.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if !locked {
            return Err(Error::user(operation_in_progress_message(locked_path)));
        }
        let same_inode = match (file.metadata(), std::fs::metadata(&path)) {
            (Ok(a), Ok(b)) => {
                use std::os::unix::fs::MetadataExt;
                a.ino() == b.ino()
            }
            _ => false,
        };
        if same_inode {
            return Ok(Lock { _file: file, path });
        }
        // The file was replaced under us: drop this handle and try again.
    }
    Err(Error::user(operation_in_progress_message(locked_path)))
}

/// `OperationInProgressError#initialize` without the `HOMEBREW_LOCK_CONTEXT` extra.
pub fn operation_in_progress_message(locked_path: &Path) -> String {
    format!(
        "A `brew` process has already locked {}.\nPlease wait for it to finish or terminate it to continue.",
        locked_path.display()
    )
}

fn set_cloexec(file: &File) {
    // SAFETY: `fd` is valid; FD_CLOEXEC is the only flag we set.
    unsafe {
        let fd = file.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_within_process() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        let held = lock_formula(&cfg, "jq").unwrap();
        assert!(held.path().ends_with("jq.formula.lock"));
        // A second `flock(LOCK_EX|LOCK_NB)` on the same file from the same
        // process but a different descriptor fails just like another process.
        let err = lock_formula(&cfg, "jq").unwrap_err();
        assert!(
            err.to_string()
                .starts_with("A `brew` process has already locked "),
            "{err}"
        );
        assert!(err.to_string().contains("Cellar/jq"), "{err}");
        drop(held);
        // Released: taking it again works.
        let _again = lock_formula(&cfg, "jq").unwrap();
    }

    #[test]
    fn a_download_lock_is_waited_for() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        let file = cfg.cache.join("api/internal/packages.arm64_tahoe.jws.json");
        let held = lock_download(&cfg, &file).unwrap();
        assert!(
            held.path()
                .ends_with("locks/packages.arm64_tahoe.jws.json.download.lock")
        );
        let short = Duration::from_millis(1);
        let err = wait_for_download_lock(&cfg, &file, true, short).unwrap_err();
        assert!(err.to_string().contains("has already locked"), "{err}");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(held);
        });
        lock_download_or_wait(&cfg, &file, true).unwrap();
        release.join().unwrap();
    }

    #[test]
    fn different_names_and_kinds_do_not_collide() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        let _a = lock_formula(&cfg, "jq").unwrap();
        let _b = lock_formula(&cfg, "oniguruma").unwrap();
        let c = lock_cask(&cfg, "jq").unwrap();
        assert!(c.path().ends_with("jq.cask.lock"));
    }
}

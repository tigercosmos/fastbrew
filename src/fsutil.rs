//! Small filesystem helpers `std` does not cover at the supported Rust version.

use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use nix::sys::stat::{UtimensatFlags, utimensat};
use nix::sys::time::TimeSpec;

/// Set the modification time of `path`, following symlinks and leaving the
/// access time alone.
///
/// Works on the path rather than an open file, so it needs ownership only, not
/// read permission.
pub fn set_mtime(path: &Path, time: SystemTime) -> io::Result<()> {
    let since_epoch = time
        .duration_since(UNIX_EPOCH)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    utimensat(
        None,
        path,
        &TimeSpec::UTIME_OMIT,
        &TimeSpec::from_duration(since_epoch),
        UtimensatFlags::FollowSymlink,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    #[test]
    fn sets_only_the_mtime_even_without_read_permission() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let accessed = std::fs::metadata(&path).unwrap().accessed().unwrap();

        let time = UNIX_EPOCH + Duration::new(1_000_000, 500);
        set_mtime(&path, time).unwrap();

        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.modified().unwrap(), time);
        assert_eq!(meta.accessed().unwrap(), accessed);
        assert!(set_mtime(&dir.path().join("missing"), time).is_err());
    }
}

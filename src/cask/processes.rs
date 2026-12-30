//! Which applications this process runs inside (`AbstractUninstall`'s
//! `hosting_brew?`, `MacOS::FFI::LibProc`).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// `(parent pid, real uid)` of a process.
#[cfg(target_os = "macos")]
fn info(pid: i32) -> Option<(i32, u32)> {
    let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: `proc_bsdinfo` is plain data, and the kernel writes at most
    // `size` bytes into it.
    let (written, info) = unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let written = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::from_mut(&mut info).cast(),
            size,
        );
        (written, info)
    };
    (written == size).then_some((i32::try_from(info.pbi_ppid).ok()?, info.pbi_ruid))
}

#[cfg(not(target_os = "macos"))]
fn info(_pid: i32) -> Option<(i32, u32)> {
    None
}

#[cfg(target_os = "macos")]
fn executable(pid: i32) -> Option<PathBuf> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is as long as the size says.
    let length = unsafe {
        libc::proc_pidpath(
            pid,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len()).ok()?,
        )
    };
    let length = usize::try_from(length).ok().filter(|l| *l > 0)?;
    buffer.truncate(length);
    Some(PathBuf::from(String::from_utf8(buffer).ok()?))
}

#[cfg(not(target_os = "macos"))]
fn executable(_pid: i32) -> Option<PathBuf> {
    None
}

/// `AbstractUninstall.owner_uid`: the real uid of `pid`, if it still runs.
pub fn real_uid(pid: i32) -> Option<u32> {
    info(pid).map(|(_, uid)| uid)
}

/// The bundle identifier of the application whose main executable `path` is.
fn bundle_identifier(path: &Path) -> Option<String> {
    let macos = path.parent()?;
    let contents = macos.parent()?;
    if macos.file_name()? != "MacOS" || contents.file_name()? != "Contents" {
        return None;
    }
    plist::Value::from_file(contents.join("Info.plist"))
        .ok()?
        .as_dictionary()?
        .get("CFBundleIdentifier")?
        .as_string()
        .map(str::to_string)
}

/// `AbstractUninstall.ancestor_bundle_ids`.
fn ancestor_bundle_ids() -> &'static [String] {
    static IDS: OnceLock<Vec<String>> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut pids = vec![i32::try_from(std::process::id()).unwrap_or_default()];
        while let Some((parent, _)) = pids.last().and_then(|pid| info(*pid)) {
            if parent <= 1 || pids.contains(&parent) {
                break;
            }
            pids.push(parent);
        }
        pids.into_iter()
            .filter_map(executable)
            .filter_map(|path| bundle_identifier(&path))
            .collect()
    })
}

/// `hosting_brew?`: quitting this application would kill the run itself.
pub fn hosts_this_process(bundle_id: &str) -> bool {
    ancestor_bundle_ids()
        .iter()
        .any(|id| id.eq_ignore_ascii_case(bundle_id))
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn knows_its_own_process() {
        let pid = i32::try_from(std::process::id()).unwrap();
        assert_eq!(real_uid(pid), Some(nix::unistd::getuid().as_raw()));
        assert_eq!(
            executable(pid).and_then(|p| std::fs::canonicalize(p).ok()),
            std::env::current_exe()
                .ok()
                .and_then(|p| std::fs::canonicalize(p).ok())
        );
        assert_eq!(real_uid(i32::MAX), None);
    }

    #[test]
    fn reads_the_bundle_of_an_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let contents = tmp.path().join("Demo.app/Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.example.Demo</string></dict></plist>"#,
        )
        .unwrap();
        assert_eq!(
            bundle_identifier(&contents.join("MacOS/demo")).as_deref(),
            Some("com.example.Demo")
        );
        assert_eq!(bundle_identifier(&contents.join("demo")), None);
    }
}

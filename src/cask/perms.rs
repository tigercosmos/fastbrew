//! Running tools with or without `sudo`, and removing or creating paths the
//! user has no permission for (port of `system_command.rb`'s sudo handling,
//! `utils/sudo.rb` and `Cask::Utils.gain_permissions*`).

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use crate::error::{Error, Result};
use crate::output;

/// The `sudo:` argument of Ruby's `SystemCommand`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sudo {
    /// `sudo: false`.
    #[default]
    No,
    /// `sudo: nil`: run as the user, and again with `sudo` when that fails.
    IfNeeded,
    /// `sudo: true`.
    Yes,
}

const NO_SUDO_MESSAGE: &str = "sudo is unavailable or disabled by HOMEBREW_NO_SUDO.";

/// `EnvConfig` booleans: set and not a falsy word.
pub fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| {
        !v.is_empty()
            && !matches!(
                v.to_ascii_lowercase().as_str(),
                "false" | "no" | "off" | "nil" | "0"
            )
    })
}

/// `SystemCommand.sudo_available?`.
///
/// Always false in unit tests and in a sandbox run: nothing there may ask for
/// a password or act as root on the host.
pub fn sudo_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    if cfg!(test) || env_flag("HOMEBREW_NO_SUDO") || env_flag("FASTBREW_REQUIRE_SANDBOX") {
        return false;
    }
    *AVAILABLE.get_or_init(|| {
        const BROKEN: &[&str] = &[
            "no new privileges",
            "effective uid is not 0",
            "must be owned by uid 0 and have the setuid bit set",
        ];
        const DENIED: &[&str] = &[
            "is not in the sudoers file.",
            "is not allowed to run sudo on",
            "may not run sudo on",
        ];
        if !is_executable(Path::new("/usr/bin/sudo")) {
            return false;
        }
        let refused = |args: &[&str], reasons: &[&str]| -> bool {
            let Ok(out) = Command::new("/usr/bin/sudo")
                .args(args)
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .output()
            else {
                return true;
            };
            let stderr = String::from_utf8_lossy(&out.stderr);
            !out.status.success() && reasons.iter().any(|r| stderr.contains(r))
        };
        let all: Vec<&str> = BROKEN.iter().chain(DENIED).copied().collect();
        !refused(&["--reset-timestamp"], BROKEN) && !refused(&["-n", "-k", "-l"], &all)
    })
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `Pathname#writable?` via `access(2)`.
pub fn is_writable(path: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
}

fn effective_uid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

/// `User.current`.
pub fn current_user() -> String {
    std::env::var("USER").unwrap_or_else(|_| "root".to_string())
}

/// One external command, run the way `SystemCommand` runs it: stdout is
/// captured, stderr passes through unless [`Tool::quiet`].
#[derive(Debug, Clone, Default)]
pub struct Tool {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(String, String)>,
    input: Option<Vec<u8>>,
    dir: Option<PathBuf>,
    sudo: Sudo,
    as_root: bool,
    quiet: bool,
    show_stdout: bool,
}

impl Tool {
    pub fn new(program: impl AsRef<OsStr>) -> Tool {
        Tool {
            program: program.as_ref().to_os_string(),
            ..Tool::default()
        }
    }

    pub fn args<S: AsRef<OsStr>>(mut self, args: impl IntoIterator<Item = S>) -> Tool {
        self.args
            .extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
        self
    }

    pub fn env(mut self, key: &str, value: &str) -> Tool {
        self.env.push((key.to_string(), value.to_string()));
        self
    }

    pub fn input(mut self, bytes: Vec<u8>) -> Tool {
        self.input = Some(bytes);
        self
    }

    pub fn dir(mut self, dir: PathBuf) -> Tool {
        self.dir = Some(dir);
        self
    }

    pub fn sudo(mut self, sudo: Sudo) -> Tool {
        self.sudo = sudo;
        self
    }

    /// `sudo: true, sudo_as_root: true`.
    pub fn root(mut self) -> Tool {
        self.sudo = Sudo::Yes;
        self.as_root = true;
        self
    }

    /// `print_stderr: false`.
    pub fn quiet(mut self) -> Tool {
        self.quiet = true;
        self
    }

    /// `print_stdout: true`.
    pub fn show_stdout(mut self) -> Tool {
        self.show_stdout = true;
        self
    }

    /// The argument vector, `sudo` prefix included (`SystemCommand#command`).
    pub fn command_line(&self, with_sudo: bool) -> Vec<OsString> {
        let mut line: Vec<OsString> = Vec::new();
        if with_sudo {
            line.push("/usr/bin/sudo".into());
            if self.as_root {
                line.push("-u".into());
                line.push("root".into());
            }
            if std::env::var_os("SUDO_ASKPASS").is_some_and(|v| !v.is_empty()) {
                line.push("-A".into());
            }
            line.push("-E".into());
            // `sudo` resets the environment, so the variables travel as
            // arguments.
            for (key, value) in &self.env {
                line.push(format!("{key}={value}").into());
            }
            line.push("--".into());
        }
        line.push(self.program.clone());
        line.extend(self.args.iter().cloned());
        line
    }

    fn spawn(&self, with_sudo: bool, quiet: bool) -> Result<Output> {
        let line = self.command_line(with_sudo);
        let mut command = Command::new(&line[0]);
        command.args(&line[1..]);
        if !with_sudo {
            command.envs(self.env.iter().map(|(k, v)| (k, v)));
        }
        if let Some(dir) = &self.dir {
            command.current_dir(dir);
        }
        command.stdin(if self.input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        command.stdout(if self.show_stdout {
            Stdio::inherit()
        } else {
            Stdio::piped()
        });
        command.stderr(if quiet {
            Stdio::piped()
        } else {
            Stdio::inherit()
        });
        let mut child = command.spawn()?;
        // The input goes in from its own thread: a child that fills its output
        // pipe before it has read everything would block both sides.
        let writer = self
            .input
            .clone()
            .zip(child.stdin.take())
            .map(|(bytes, mut stdin)| {
                std::thread::spawn(move || {
                    let _ = stdin.write_all(&bytes);
                })
            });
        let output = child.wait_with_output()?;
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        Ok(output)
    }

    /// `SystemCommand.run`: the result, whatever the exit status.
    pub fn output(&self) -> Result<Output> {
        match self.sudo {
            Sudo::No => self.spawn(false, self.quiet),
            Sudo::Yes => {
                if !sudo_available() {
                    return Err(self.failure("exited with 1", Some(NO_SUDO_MESSAGE)));
                }
                self.spawn(true, self.quiet)
            }
            Sudo::IfNeeded => {
                let can_escalate = effective_uid() != 0 && !env_flag("HOMEBREW_NO_SUDO");
                let first = self.spawn(false, self.quiet || can_escalate);
                match first {
                    Ok(out) if out.status.success() => Ok(out),
                    other if can_escalate && sudo_available() => {
                        drop(other);
                        self.spawn(true, self.quiet)
                    }
                    Ok(out) => {
                        // The attempt ran silently in the hope of a second one.
                        if can_escalate && !self.quiet {
                            let _ = std::io::stderr().write_all(&out.stderr);
                        }
                        Ok(out)
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    /// `SystemCommand.run!`: a non-zero exit status is an error.
    pub fn run(&self) -> Result<Output> {
        let out = self.output()?;
        if out.status.success() {
            return Ok(out);
        }
        let reason = match out.status.code() {
            Some(code) => format!("exited with {code}"),
            None => "was terminated by a signal".to_string(),
        };
        let stderr = String::from_utf8_lossy(&out.stderr).trim_end().to_string();
        Err(self.failure(&reason, (!stderr.is_empty()).then_some(stderr.as_str())))
    }

    /// `ErrorDuringExecution`.
    fn failure(&self, reason: &str, output: Option<&str>) -> Error {
        let line = self
            .command_line(self.sudo == Sudo::Yes)
            .iter()
            .map(|a| shell_escape(&a.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ")
            .replace("\\=", "=");
        let mut message = format!("Failure while executing; `{line}` {reason}.");
        if let Some(output) = output {
            message.push_str(&format!(" Here's the output:\n{output}"));
        }
        Error::user(message)
    }
}

/// `Shellwords.escape`.
pub fn shell_escape(value: &str) -> String {
    if value.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if c == '\n' {
            out.push_str("'\n'");
            continue;
        }
        if !(c.is_ascii_alphanumeric() || "_-.,:+/@".contains(c)) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

// ------------------------------------------------------ gain_permissions

/// `Cask::Utils.gain_permissions`: run `action`, and when it fails clear the
/// flags, permission bits and ACLs that may be in its way, then take ownership
/// with `sudo`, retrying after each.
pub fn gain_permissions<T>(
    path: &Path,
    flags: &[&str],
    action: impl Fn(&Path) -> Result<T>,
) -> Result<T> {
    let flags: Vec<&str> = if path.is_symlink() {
        vec!["-h"]
    } else {
        flags.to_vec()
    };
    let relax = || {
        for (program, change) in [
            ("/usr/bin/chflags", vec!["--", "000"]),
            ("/bin/chmod", vec!["--", "u+rwx"]),
            ("/bin/chmod", vec!["-N"]),
        ] {
            let _ = Tool::new(program)
                .args(&flags)
                .args(change)
                .args([path])
                .quiet()
                .output();
        }
    };
    if let Ok(value) = action(path) {
        return Ok(value);
    }
    relax();
    let error = match action(path) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    if !ownership_problem(path, flags.contains(&"-R")) || !sudo_available() {
        return Err(error);
    }
    output::ohai(&format!(
        "Using sudo to gain ownership of path '{}'",
        path.display()
    ));
    let _ = Tool::new("/usr/sbin/chown")
        .args(&flags)
        .args(["--", current_user().as_str()])
        .args([path])
        .sudo(Sudo::Yes)
        .output();
    if let Ok(value) = action(path) {
        return Ok(value);
    }
    relax();
    action(path)
}

/// `Cask::Utils.ownership_problem?`.
fn ownership_problem(path: &Path, recursive: bool) -> bool {
    let euid = effective_uid();
    if euid == 0 {
        return false;
    }
    let foreign = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.uid() != euid);
    if !recursive {
        return foreign(path);
    }
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .flatten()
        .any(|entry| foreign(entry.path()))
}

/// `Cask::Utils.gain_permissions_remove`.
pub fn remove(path: &Path) -> Result<()> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    let recursive = metadata.is_dir();
    let flags: &[&str] = if recursive { &["-R"] } else { &[] };
    gain_permissions(path, flags, |p| {
        if p.parent().is_none_or(is_writable) {
            return super::unpack::remove_path(p);
        }
        Tool::new("/bin/rm")
            .args(flags)
            .args(["-f", "--"])
            .args([p])
            .sudo(Sudo::IfNeeded)
            .quiet()
            .run()
            .map(drop)
    })
}

/// `Cask::Utils.gain_permissions_mkpath`.
pub fn mkpath(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let existing = path.ancestors().find(|p| p.is_dir());
    if existing.is_none_or(is_writable) {
        std::fs::create_dir_all(path)?;
        return Ok(());
    }
    Tool::new("/bin/mkdir")
        .args(["-p", "--"])
        .args([path])
        .sudo(Sudo::IfNeeded)
        .quiet()
        .run()
        .map(drop)
}

/// `Cask::Utils.gain_permissions_rmdir`.
pub fn rmdir(path: &Path) -> Result<()> {
    gain_permissions(path, &["-h"], |p| {
        if p.parent().is_none_or(is_writable) {
            std::fs::remove_dir(p)?;
            return Ok(());
        }
        Tool::new("/bin/rmdir")
            .arg_path(p)
            .sudo(Sudo::IfNeeded)
            .quiet()
            .run()
            .map(drop)
    })
}

impl Tool {
    fn arg_path(self, path: &Path) -> Tool {
        self.args(["--"]).args([path])
    }
}

// -------------------------------------------------------- App Management

/// `Quarantine.app_management_permissions_granted?`: whether macOS lets this
/// terminal change the inside of another developer's app.
pub fn app_management_granted(app: &Path) -> Result<bool> {
    let Ok(metadata) = std::fs::symlink_metadata(app) else {
        return Ok(true);
    };
    if !app.is_dir() {
        return Ok(true);
    }
    let test_file = app.join(".homebrew-write-test");
    let owner_bit = if metadata.uid() == effective_uid() {
        0o200
    } else if nix::unistd::getegid().as_raw() == metadata.gid()
        || group_ids().contains(&metadata.gid())
    {
        0o020
    } else {
        0o002
    };
    if metadata.mode() & owner_bit != 0 {
        match std::fs::write(&test_file, "") {
            Ok(()) => {
                std::fs::remove_file(&test_file)?;
                return Ok(true);
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(error) => return Err(error.into()),
        }
    } else {
        let touch = Tool::new("/usr/bin/touch")
            .args([&test_file])
            .sudo(Sudo::IfNeeded)
            .quiet();
        match touch.run() {
            Ok(_) => {
                Tool::new("/bin/rm")
                    .args([&test_file])
                    .sudo(Sudo::IfNeeded)
                    .quiet()
                    .run()?;
                return Ok(true);
            }
            Err(error) if error.to_string().contains("Operation not permitted") => {}
            Err(error) => return Err(error),
        }
    }
    if std::env::var_os("HOMEBREW_NO_APP_MANAGEMENT_PERMISSIONS_PROMPT").is_some() {
        output::opoo(
            "Your terminal does not have App Management permissions, so Homebrew may need to delete and reinstall the app.\nThis may result in some configurations (like notification settings or location in the Dock/Launchpad) being lost.\nTo fix this, go to System Settings → Privacy & Security → App Management and add or enable your terminal.",
        );
    }
    Ok(false)
}

/// `Quarantine.check_app_management_permissions!`.
pub fn check_app_management(app: &Path, action: &str) -> Result<()> {
    if app_management_granted(app)? {
        return Ok(());
    }
    Err(app_management_error(app, action))
}

/// The error `check_app_management_permissions!` raises.
pub fn app_management_error(app: &Path, action: &str) -> Error {
    Error::user(format!(
        "Cannot {action} '{}' because your terminal does not have App Management permissions.\nmacOS prevents modifying apps without these permissions, even when using `sudo`.\nTo fix this, approve the permissions prompt (if one was just shown) or go to\nSystem Settings → Privacy & Security → App Management and add or enable your terminal.\nThen run this command again.",
        app.display()
    ))
}

/// Every group of this process.
pub fn group_ids() -> Vec<u32> {
    let mut groups = vec![0 as libc::gid_t; 1024];
    // SAFETY: the buffer holds as many entries as the count says.
    let count = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
    groups.truncate(usize::try_from(count).unwrap_or(0));
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_command_line() {
        let tool = Tool::new("/usr/sbin/installer")
            .args(["-pkg", "a b.pkg"])
            .env("USER", "me")
            .root();
        let line: Vec<String> = tool
            .command_line(true)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .filter(|a| a != "-A")
            .collect();
        assert_eq!(
            line,
            [
                "/usr/bin/sudo",
                "-u",
                "root",
                "-E",
                "USER=me",
                "--",
                "/usr/sbin/installer",
                "-pkg",
                "a b.pkg"
            ]
        );
        assert_eq!(tool.command_line(false).len(), 3);
    }

    #[test]
    fn sudo_is_never_used_in_tests() {
        assert!(!sudo_available());
        let error = Tool::new("/usr/bin/true")
            .sudo(Sudo::Yes)
            .run()
            .unwrap_err()
            .to_string();
        assert!(error.contains(NO_SUDO_MESSAGE), "{error}");
    }

    #[test]
    fn failing_tool_reports_its_command() {
        let error = Tool::new("/bin/sh")
            .args(["-c", "echo nope >&2; exit 3"])
            .quiet()
            .run()
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Failure while executing; `/bin/sh -c "),
            "{error}"
        );
        assert!(
            error.contains("exited with 3. Here's the output:\nnope"),
            "{error}"
        );
    }

    #[test]
    fn input_reaches_the_tool() {
        let out = Tool::new("/bin/cat")
            .input(vec![b'x'; 200_000])
            .run()
            .unwrap();
        assert_eq!(out.stdout.len(), 200_000);
    }

    /// `gain_permissions` clears the permission bits that stop a removal.
    #[test]
    fn removes_a_tree_without_write_permission() {
        let tmp = tempfile::tempdir().unwrap();
        let tree = tmp.path().join("tree");
        std::fs::create_dir_all(tree.join("inner")).unwrap();
        std::fs::write(tree.join("inner/file"), "x").unwrap();
        for dir in [tree.join("inner"), tree.clone()] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        remove(&tree).unwrap();
        assert!(!tree.exists());
        // A path that is not there is not an error.
        remove(&tree).unwrap();
    }

    #[test]
    fn write_test_leaves_nothing_in_the_app() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("Demo.app");
        assert!(app_management_granted(&app).unwrap());
        std::fs::create_dir(&app).unwrap();
        assert!(app_management_granted(&app).unwrap());
        assert_eq!(std::fs::read_dir(&app).unwrap().count(), 0);
    }

    #[test]
    fn escapes_like_shellwords() {
        assert_eq!(shell_escape("a b"), "a\\ b");
        assert_eq!(shell_escape(""), "''");
        assert_eq!(
            shell_escape("/usr/bin/x-1.2,3:4@5+_"),
            "/usr/bin/x-1.2,3:4@5+_"
        );
        assert_eq!(shell_escape("$HOME"), "\\$HOME");
    }
}

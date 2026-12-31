//! launchctl wrappers: `bootstrap`, `bootout`, `enable`, `kill`, `print`, `list`.
//!
//! Port of `Library/Homebrew/services/system.rb` and the launchctl branches of
//! `services/cli.rb`. Nothing here is executed by the unit tests: the output
//! parsers are pure functions so they can be tested against captured text.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::config::{Config, env_flag};
use crate::error::{Error, Result};

/// `launchctl bootout` exit status meaning the domain does not support the action.
const DOMAIN_ACTION_NOT_SUPPORTED: i32 = 125;

/// The domain services are loaded into (`System.domain_target`).
///
/// A login session has a `gui` domain; over SSH and under `sudo -u` there may
/// be none, so the `user` domain is used.
pub fn domain_target() -> String {
    let uid = nix::unistd::getuid().as_raw();
    if is_root() {
        return "system".to_string();
    }
    let Some(reason) = user_domain_reason(uid) else {
        return format!("gui/{uid}");
    };
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        if env_flag("HOMEBREW_SERVICES_NO_DOMAIN_WARNING") {
            return;
        }
        crate::output::opoo(&format!(
            "running {reason}, using user/* instead of gui/* domain."
        ));
        if !env_flag("HOMEBREW_NO_ENV_HINTS") {
            eprintln!("Hide this warning by setting `HOMEBREW_SERVICES_NO_DOMAIN_WARNING=1`.");
            eprintln!("Hide these hints with `HOMEBREW_NO_ENV_HINTS=1` (see `man brew`).");
        }
    });
    format!("user/{uid}")
}

fn user_domain_reason(uid: u32) -> Option<&'static str> {
    use std::os::unix::fs::MetadataExt;
    // `bin/brew` passes these on with a `HOMEBREW_` prefix.
    let set = |name: &str| env_flag(name) || env_flag(&format!("HOMEBREW_{name}"));
    if set("SSH_TTY") && std::fs::metadata("/dev/console").is_ok_and(|m| m.uid() != uid) {
        Some("over SSH without /dev/console ownership")
    } else if set("SUDO_USER") {
        Some("through sudo")
    } else {
        None
    }
}

/// Every domain Homebrew probes for a service (`System.candidate_domain_targets`).
fn candidate_domain_targets() -> Vec<String> {
    let mut out = vec![domain_target()];
    if is_root() {
        return out;
    }
    let uid = nix::unistd::getuid().as_raw();
    for candidate in [format!("user/{uid}"), format!("gui/{uid}")] {
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// Running as root (`System.root?`).
pub fn is_root() -> bool {
    nix::unistd::geteuid().is_root()
}

/// `/Library/LaunchDaemons` (`System.boot_path`).
pub fn boot_path() -> PathBuf {
    PathBuf::from("/Library/LaunchDaemons")
}

/// `~/Library/LaunchAgents` (`System.user_path`).
pub fn user_path(cfg: &Config) -> PathBuf {
    cfg.home.join("Library/LaunchAgents")
}

/// Where a service file belongs for this invocation (`System.path`).
pub fn dest_dir(cfg: &Config) -> PathBuf {
    if is_root() {
        boot_path()
    } else {
        user_path(cfg)
    }
}

/// Current user name (`System.user`).
pub fn current_user() -> Option<String> {
    if let Ok(u) = std::env::var("USER")
        && !u.is_empty()
    {
        return Some(u);
    }
    nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|u| u.name)
}

/// `System.user_exists?`.
pub fn user_exists(name: &str) -> bool {
    current_user().as_deref() == Some(name)
        || nix::unistd::User::from_name(name).is_ok_and(|u| u.is_some())
}

/// Path to `launchctl`, or `None` on a system without launchd.
///
/// launchd belongs to the login session, not to a prefix: from a sandbox its
/// services are the real ones of whoever runs the tests. A sandboxed run
/// therefore only talks to the stand-in `FASTBREW_LAUNCHCTL` names, if any.
fn launchctl_path() -> Option<PathBuf> {
    if env_flag("FASTBREW_REQUIRE_SANDBOX") {
        return std::env::var_os("FASTBREW_LAUNCHCTL").map(PathBuf::from);
    }
    ["/bin/launchctl", "/usr/bin/launchctl"]
        .map(PathBuf::from)
        .into_iter()
        .find(|p| p.exists())
}

fn command(args: &[&str]) -> Result<Command> {
    let launchctl = launchctl_path().ok_or_else(|| {
        Error::user("`brew services` is supported only on macOS or Linux (with systemd)!")
    })?;
    let mut command = Command::new(launchctl);
    command.args(args);
    Ok(command)
}

fn run(args: &[&str]) -> Result<Output> {
    let mut command = command(args)?;
    command
        .output()
        .map_err(|e| Error::user(format!("Failed to run launchctl: {e}")))
}

/// `SystemCommand.safe_system`: launchctl reports for itself.
fn run_checked(args: &[&str]) -> Result<()> {
    let mut command = command(args)?;
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .map_err(|e| Error::user(format!("Failed to run launchctl: {e}")))?;
    if status.success() {
        return Ok(());
    }
    Err(Error::user(format!(
        "Failure while executing; `{program} {}` exited with {}.",
        args.join(" "),
        status.code().unwrap_or(-1),
    )))
}

pub fn bootstrap(domain: &str, plist: &Path) -> Result<()> {
    run_checked(&["bootstrap", domain, &plist.to_string_lossy()])
}

pub fn enable(domain: &str, label: &str) -> Result<()> {
    run_checked(&["enable", &format!("{domain}/{label}")])
}

fn bootout_status(domain: &str, label: &str) -> Option<i32> {
    run(&["bootout", &format!("{domain}/{label}")])
        .ok()
        .and_then(|o| o.status.code())
}

/// `launchctl bootout` of a service that is not known to be loaded.
pub fn try_bootout(domain: &str, label: &str) -> bool {
    bootout_status(domain, label) == Some(0)
}

/// `launchctl stop <label>`.
pub fn stop(label: &str) {
    let _ = run(&["stop", label]);
}

/// `Cli.launchctl_stop`: boot a loaded service out of every domain, waiting
/// for it to go. `bootout` returns at once while a service is still shutting
/// down, so it is asked again each second for up to `max_wait` seconds; zero
/// waits for as long as it takes.
pub fn bootout_and_wait(label: &str, max_wait: u64) {
    let give_up = [Some(libc::ESRCH), Some(DOMAIN_ACTION_NOT_SUPPORTED), None];
    for domain in candidate_domain_targets() {
        if !service_loaded(label) {
            break;
        }
        let mut waited = 0;
        loop {
            let status = bootout_status(&domain, label);
            if give_up.contains(&status)
                || (status != Some(libc::EINPROGRESS) && !service_loaded(label))
                || (max_wait != 0 && waited >= max_wait)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
            waited += 1;
        }
        if service_loaded(label) {
            stop(label);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PrintInfo {
    pub running: bool,
    pub pid: Option<u32>,
    pub last_exit_code: Option<i32>,
    pub path: Option<String>,
}

/// Which launchctl subcommand produced a status blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    /// `launchctl print <domain>/<label>`.
    Print,
    /// `launchctl list <label>`.
    List,
}

/// What launchctl says about a loaded service.
#[derive(Debug, Clone)]
pub struct Status {
    pub output: String,
    pub kind: StatusKind,
    pub label: String,
}

impl Status {
    pub fn info(&self) -> PrintInfo {
        parse_status(&self.output, self.kind)
    }
}

/// `System.launchctl_find_service`: try every domain, then `launchctl list`.
/// `None` when nothing knows the label.
pub fn find_service(label: &str) -> Option<Status> {
    launchctl_path()?;
    let query = |args: &[&str], kind: StatusKind| {
        let out = run(args).ok().filter(|out| out.status.success())?;
        let output = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
        (!output.is_empty()).then(|| Status {
            output,
            kind,
            label: label.to_string(),
        })
    };
    candidate_domain_targets()
        .iter()
        .find_map(|domain| query(&["print", &format!("{domain}/{label}")], StatusKind::Print))
        .or_else(|| query(&["list", label], StatusKind::List))
}

/// True when any domain knows about `label` (`System.launchctl_service_running?`).
pub fn service_loaded(label: &str) -> bool {
    find_service(label).is_some()
}

/// Every label `launchctl list` reports for this user (`Cli.running`).
///
/// One process instead of a `launchctl print` per label and domain; callers
/// re-read it after any change, since it is a snapshot.
pub fn loaded_labels() -> std::collections::BTreeSet<String> {
    match run(&["list"]) {
        Ok(output) if output.status.success() => {
            parse_list_labels(&String::from_utf8_lossy(&output.stdout))
        }
        _ => Default::default(),
    }
}

/// Third column of `launchctl list` (`PID\tStatus\tLabel`), header skipped.
fn parse_list_labels(text: &str) -> std::collections::BTreeSet<String> {
    text.lines()
        .filter_map(|line| line.split_whitespace().nth(2))
        .filter(|label| *label != "Label")
        .map(str::to_string)
        .collect()
}

/// Parse a `launchctl print` or `launchctl list` status blob.
///
/// `print` uses `state = running`, `pid = N`, `last exit code = N`, `path = ...`;
/// `list` uses `"PID" = N;` and `"LastExitStatus" = N;`.
pub fn parse_status(output: &str, kind: StatusKind) -> PrintInfo {
    let mut info = PrintInfo::default();
    match kind {
        StatusKind::Print => {
            for line in output.lines() {
                let t = line.trim();
                if let Some(v) = field(t, "state = ") {
                    info.running = v.trim() == "running";
                } else if let Some(v) = field(t, "pid = ") {
                    info.pid = digits(v).and_then(|d| d.parse().ok());
                } else if let Some(v) = field(t, "last exit code = ") {
                    info.last_exit_code = digits(v).and_then(|d| d.parse().ok());
                } else if let Some(v) = field(t, "path = ") {
                    info.path = Some(v.trim().to_string());
                }
            }
            if info.pid.is_some_and(|p| p > 0) {
                info.running = true;
            }
        }
        StatusKind::List => {
            for line in output.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("\"PID\" = ") {
                    info.pid = rest.trim_end_matches(';').trim().parse().ok();
                } else if let Some(rest) = t.strip_prefix("\"LastExitStatus\" = ") {
                    info.last_exit_code = rest.trim_end_matches(';').trim().parse().ok();
                }
            }
            info.running = info.pid.is_some_and(|p| p > 0);
        }
    }
    info
}

/// Homebrew's regexes are unanchored, so match the key anywhere in the line.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.find(key).map(|i| &line[i + key.len()..])
}

fn digits(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    if end == 0 { None } else { Some(&s[..end]) }
}

/// Read `Label` (and `UserName`) out of an installed plist.
pub fn read_plist_label(path: &Path) -> Option<String> {
    read_plist_string(path, "Label")
}

/// Read one top-level string key out of an XML (or binary) plist.
pub fn read_plist_string(path: &Path, key: &str) -> Option<String> {
    read_plist_dictionary(path)?
        .get(key)?
        .as_string()
        .map(str::to_string)
}

/// Parse an XML (or binary) plist into its top-level dictionary.
pub fn read_plist_dictionary(path: &Path) -> Option<plist::Dictionary> {
    plist::Value::from_file(path).ok()?.into_dictionary()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRINT_RUNNING: &str = r#"gui/501/homebrew.mxcl.unbound = {
	active count = 1
	path = /Users/example/Library/LaunchAgents/homebrew.mxcl.unbound.plist
	type = LaunchAgent
	state = running

	program = /opt/homebrew/opt/unbound/sbin/unbound
	arguments = {
		/opt/homebrew/opt/unbound/sbin/unbound
		-d
	}

	inherited environment = {
	}

	pid = 4242
	immediate reason = speculative
	forks = 0
	execs = 1
	initialized = 1
	trampolined = 1
	started suspended = 0
	proxies suspended = 0
	last exit code = (never exited)
}
"#;

    const PRINT_STOPPED: &str = r#"gui/501/homebrew.mxcl.redis = {
	active count = 0
	path = /Users/example/Library/LaunchAgents/homebrew.mxcl.redis.plist
	state = not running
	last exit code = 0
	runs = 1
}
"#;

    const PRINT_ERROR: &str = r#"gui/501/homebrew.mxcl.foo = {
	path = /Users/example/Library/LaunchAgents/homebrew.mxcl.foo.plist
	state = not running
	last exit code = 78
}
"#;

    const LIST_OUTPUT: &str = r#"{
	"LimitLoadToSessionType" = "Aqua";
	"Label" = "homebrew.mxcl.redis";
	"OnDemand" = false;
	"LastExitStatus" = 0;
	"PID" = 1234;
	"Program" = "/opt/homebrew/opt/redis/bin/redis-server";
};
"#;

    #[test]
    fn parses_launchctl_print() {
        let info = parse_status(PRINT_RUNNING, StatusKind::Print);
        assert!(info.running);
        assert_eq!(info.pid, Some(4242));
        // `(never exited)` has no digits, so there is no exit code.
        assert_eq!(info.last_exit_code, None);
        assert_eq!(
            info.path.as_deref(),
            Some("/Users/example/Library/LaunchAgents/homebrew.mxcl.unbound.plist")
        );

        let info = parse_status(PRINT_STOPPED, StatusKind::Print);
        assert!(!info.running);
        assert_eq!(info.pid, None);
        assert_eq!(info.last_exit_code, Some(0));

        let info = parse_status(PRINT_ERROR, StatusKind::Print);
        assert_eq!(info.last_exit_code, Some(78));
        assert!(!info.running);
    }

    #[test]
    fn parses_launchctl_list() {
        let info = parse_status(LIST_OUTPUT, StatusKind::List);
        assert_eq!(info.pid, Some(1234));
        assert_eq!(info.last_exit_code, Some(0));
        assert!(info.running);
    }

    #[test]
    fn parses_launchctl_list_labels() {
        let text = "PID\tStatus\tLabel\n\
                    -\t0\tcom.apple.SafariHistoryServiceAgent\n\
                    4242\t0\thomebrew.mxcl.unbound\n\
                    -\t78\tsh.brew.redis\n";
        let labels = parse_list_labels(text);
        assert!(labels.contains("homebrew.mxcl.unbound"));
        assert!(labels.contains("sh.brew.redis"));
        assert!(!labels.contains("Label"));
        assert_eq!(labels.len(), 3);
    }

    #[test]
    fn domain_targets() {
        // The tests never run as root; which of the two comes first depends
        // on whether they run over SSH.
        let uid = nix::unistd::getuid().as_raw();
        let mut candidates = candidate_domain_targets();
        assert_eq!(candidates[0], domain_target());
        candidates.sort();
        assert_eq!(candidates, [format!("gui/{uid}"), format!("user/{uid}")]);
    }
}

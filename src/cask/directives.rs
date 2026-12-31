//! The `uninstall` and `zap` stanzas (port of
//! `Library/Homebrew/cask/artifact/abstract_uninstall/*` and `cask/pkg.rb`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::output;

use super::artifacts::{ArtifactOptions, ArtifactSpec, CaskContext, Transition};
use super::perms::{self, Tool};

/// `AbstractUninstall::ORDERED_DIRECTIVES`.
pub const ORDERED_DIRECTIVES: &[&str] = &[
    "early_script",
    "launchctl",
    "quit",
    "signal",
    "login_item",
    "kext",
    "script",
    "pkgutil",
    "delete",
    "trash",
    "rmdir",
];

/// `launchctl print` for a service that is not there.
const LAUNCHCTL_SERVICE_NOT_FOUND: i32 = 113;

/// The value a stanza gives `name`.
fn directive<'a>(spec: &'a ArtifactSpec, name: &str) -> Option<&'a Value> {
    spec.args
        .iter()
        .filter_map(Value::as_object)
        .next()?
        .get(name)
}

/// The directives of an `uninstall`/`zap` stanza, in Homebrew's run order.
pub fn ordered_directives(spec: &ArtifactSpec) -> Vec<(String, Value)> {
    ORDERED_DIRECTIVES
        .iter()
        .filter_map(|name| directive(spec, name).map(|v| ((*name).to_string(), v.clone())))
        .collect()
}

/// `#deferred_directives`: what runs only after the other artifacts are gone.
fn is_deferred(stanza: &str, name: &str) -> bool {
    match stanza {
        "zap" => matches!(name, "pkgutil" | "delete" | "trash" | "rmdir"),
        _ => name == "rmdir",
    }
}

/// `AbstractUninstall.dispatch_directives`: one directive at a time over every
/// stanza, so a `zap` `quit` runs with the `uninstall` ones and not after them.
#[allow(clippy::too_many_arguments)]
pub fn dispatch(
    cfg: &Config,
    stanzas: &[&ArtifactSpec],
    apps: &[PathBuf],
    ctx: &CaskContext,
    opts: ArtifactOptions,
    transition: &Transition,
    deferred: bool,
) -> Result<()> {
    for name in ORDERED_DIRECTIVES {
        if *name == "quit" && transition.no_quit {
            continue;
        }
        for stanza in stanzas {
            if is_deferred(&stanza.kind, name) != deferred {
                continue;
            }
            let Some(value) = directive(stanza, name) else {
                continue;
            };
            // `UPGRADE_REINSTALL_SKIP_DIRECTIVES`: the app is coming back, so
            // it is not signalled unless the cask asks for it.
            if *name == "signal"
                && (transition.upgrade || transition.reinstall)
                && !directive(stanza, "on_upgrade")
                    .map(as_list)
                    .unwrap_or_default()
                    .iter()
                    .any(|v| v.as_str().is_some_and(|s| crate::model::sym(s) == *name))
            {
                continue;
            }
            run(cfg, name, value, apps, ctx, opts, transition)?;
        }
    }
    Ok(())
}

fn run(
    cfg: &Config,
    name: &str,
    value: &Value,
    apps: &[PathBuf],
    ctx: &CaskContext,
    opts: ArtifactOptions,
    transition: &Transition,
) -> Result<()> {
    let strings = || -> Vec<String> {
        as_list(value)
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    match name {
        "early_script" | "script" => script(cfg, value, ctx, opts),
        "launchctl" => {
            launchctl(cfg, &strings());
            Ok(())
        }
        "quit" => {
            quit(&strings(), transition);
            Ok(())
        }
        "signal" => {
            signal(value);
            Ok(())
        }
        "login_item" => {
            if transition.counterpart.is_none() {
                login_items(&login_item_targets(apps, value));
            }
            Ok(())
        }
        "kext" => kext(&strings()),
        "pkgutil" => pkgutil(cfg, &strings()),
        "delete" => delete(cfg, value),
        "trash" => {
            trash(cfg, value);
            Ok(())
        }
        "rmdir" => {
            rmdir(cfg, value);
            Ok(())
        }
        _ => Ok(()),
    }
}

fn as_list(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items.clone(),
        Value::Null => vec![],
        other => vec![other.clone()],
    }
}

// --------------------------------------------------------------- paths

/// `AbstractUninstall#each_resolved_path`: each declared path with what it
/// resolves to. `~` is expanded; relative paths, paths with `.`/`..` segments
/// and everything macOS itself needs are refused.
pub fn resolve_paths(cfg: &Config, action: &str, value: &Value) -> Vec<(String, Vec<PathBuf>)> {
    let mut out = Vec::new();
    let action = output::green(action);
    for path in as_list(value).iter().filter_map(Value::as_str) {
        let resolved = match path.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                format!("{}{rest}", cfg.home.display())
            }
            _ => path.to_string(),
        };
        if !resolved.starts_with('/') {
            output::opoo(&format!("Skipping {action} for relative path '{path}'."));
            continue;
        }
        // `Path::components` drops `.`, so look at the text.
        if resolved.split('/').any(|c| c == "." || c == "..") {
            output::opoo(&format!(
                "Skipping {action} for path with relative segments '{path}'."
            ));
            continue;
        }
        let targets = glob_paths(&resolved)
            .into_iter()
            .filter(|target| {
                let refused = super::macos::undeletable(cfg, target);
                if refused {
                    output::opoo(&format!(
                        "Skipping {action} for undeletable path '{}'.",
                        target.display()
                    ));
                }
                !refused
            })
            .collect();
        out.push((path.to_string(), targets));
    }
    out
}

/// `Pathname.glob`: `*` never matches a leading dot, and `{a,b}` alternates.
pub fn glob_paths(pattern: &str) -> Vec<PathBuf> {
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: true,
    };
    let mut out: Vec<PathBuf> = Vec::new();
    for pattern in expand_braces(pattern) {
        if pattern.contains(['*', '?', '[']) {
            if let Ok(paths) = glob::glob_with(&pattern, options) {
                out.extend(paths.flatten());
            }
        } else {
            let path = PathBuf::from(pattern);
            if path.exists() || path.is_symlink() {
                out.push(path);
            }
        }
    }
    out
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(start) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let mut depth = 0;
    let mut cuts = vec![start];
    let mut end = None;
    for (index, c) in pattern.char_indices().skip_while(|(i, _)| *i < start) {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    cuts.push(index);
                    end = Some(index);
                    break;
                }
            }
            ',' if depth == 1 => cuts.push(index),
            _ => {}
        }
    }
    let Some(end) = end else {
        return vec![pattern.to_string()];
    };
    cuts.windows(2)
        .flat_map(|cut| {
            expand_braces(&format!(
                "{}{}{}",
                &pattern[..start],
                &pattern[cut[0] + 1..cut[1]],
                &pattern[end + 1..]
            ))
        })
        .collect()
}

/// `uninstall_delete`.
fn delete(cfg: &Config, value: &Value) -> Result<()> {
    let mut heading = false;
    for (path, resolved) in resolve_paths(cfg, "delete", value) {
        if resolved.is_empty() {
            continue;
        }
        if !heading {
            output::ohai("Removing files:");
            heading = true;
        }
        println!("{path}");
        // Homebrew runs `rm -rf` as root for all of these. What the user can
        // remove needs no password, so only the rest is left for `sudo`.
        let left: Vec<PathBuf> = resolved
            .into_iter()
            .filter(|p| super::unpack::remove_path(p).is_err())
            .collect();
        if left.is_empty() {
            continue;
        }
        Tool::new("/usr/bin/xargs")
            .args(["-0", "--", "/bin/rm", "-r", "-f", "--"])
            .input(null_separated(&left))
            .sudo(perms::Sudo::Yes)
            .run()?;
    }
    Ok(())
}

fn null_separated(paths: &[PathBuf]) -> Vec<u8> {
    paths
        .iter()
        .map(|p| p.as_os_str().as_encoded_bytes())
        .collect::<Vec<_>>()
        .join(&0)
}

/// `uninstall_trash`.
fn trash(cfg: &Config, value: &Value) {
    if as_list(value).is_empty() {
        return;
    }
    let resolved = resolve_paths(cfg, "trash", value);
    output::ohai("Trashing files:");
    for (path, _) in &resolved {
        println!("{path}");
    }
    let paths: Vec<PathBuf> = resolved.into_iter().flat_map(|(_, paths)| paths).collect();
    if paths.is_empty() {
        return;
    }
    let untrashable = trash_paths(cfg, &paths);
    if !untrashable.is_empty() {
        output::opoo("The following files could not be trashed, please do so manually:");
        for path in untrashable {
            eprintln!("{}", path.display());
        }
    }
}

/// `Cask::Utils::Trash.trash`: move into the user's Trash, uniquifying the name.
/// Returns the paths that could not be trashed.
pub fn trash_paths(cfg: &Config, paths: &[PathBuf]) -> Vec<PathBuf> {
    let trash = cfg.home.join(".Trash");
    if std::fs::create_dir_all(&trash).is_err() {
        return paths.to_vec();
    }
    let mut failed = Vec::new();
    for path in paths {
        let basename = path.file_name().unwrap_or_default().to_string_lossy();
        let destination = std::iter::once(trash.join(basename.as_ref()))
            .chain((1..=1000).map(|suffix| trash.join(format!("{basename} {suffix}"))))
            .find(|p| !p.exists() && !p.is_symlink());
        let moved = destination.is_some_and(|destination| {
            perms::gain_permissions(path, &["-R"], |p| super::unpack::move_path(p, &destination))
                .is_ok()
        });
        if !moved {
            failed.push(path.clone());
        }
    }
    failed
}

/// `uninstall_rmdir`.
fn rmdir(cfg: &Config, value: &Value) {
    if as_list(value).is_empty() {
        return;
    }
    output::ohai("Removing directories if empty:");
    for (_, resolved) in resolve_paths(cfg, "rmdir", value) {
        if resolved.iter().all(|p| p.is_dir()) {
            recursive_rmdir(cfg, &resolved);
        }
    }
}

/// `AbstractUninstall#recursive_rmdir`: remove directory trees that hold
/// nothing but directories and `.DS_Store` files.
fn recursive_rmdir(cfg: &Config, directories: &[PathBuf]) -> bool {
    directories.iter().all(|path| {
        println!("{}", super::artifacts::printable(cfg, path));
        if path.is_symlink() {
            return false;
        }
        let Some(children) = list_children(path) else {
            return false;
        };
        let ds_store = path.join(".DS_Store");
        if !children.iter().all(|c| c.is_dir() || *c == ds_store) {
            return false;
        }
        if children.contains(&ds_store) && perms::remove(&ds_store).is_err() {
            return false;
        }
        let rest: Vec<PathBuf> = children.into_iter().filter(|c| *c != ds_store).collect();
        recursive_rmdir(cfg, &rest) && perms::rmdir(path).is_ok()
    })
}

/// The entries of a directory, through `sudo ls` when it cannot be read.
fn list_children(path: &Path) -> Option<Vec<PathBuf>> {
    if let Ok(entries) = std::fs::read_dir(path) {
        return Some(entries.flatten().map(|e| e.path()).collect());
    }
    let out = Tool::new("/bin/ls")
        .args(["-A", "--"])
        .args([path])
        .sudo(perms::Sudo::Yes)
        .quiet()
        .run()
        .ok()?;
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| path.join(l))
            .collect(),
    )
}

// -------------------------------------------------------------- scripts

/// `uninstall_script` and `uninstall_early_script`.
fn script(cfg: &Config, value: &Value, ctx: &CaskContext, opts: ArtifactOptions) -> Result<()> {
    let script = ScriptArguments::read(value)
        .ok_or_else(|| Error::user("uninstall :script without :executable.".to_string()))?;
    output::ohai(&format!("Running uninstall script {}", script.executable));
    let path = super::artifacts::staged_path_join_executable(cfg, ctx, &script.executable);
    let missing = if path.is_absolute() {
        !path.exists()
    } else {
        !on_path(&path)
    };
    if missing {
        let message = format!("uninstall script {} does not exist", script.executable);
        if !opts.force {
            return Err(Error::user(format!("{message}.")));
        }
        output::opoo(&format!("{message}; skipping."));
        return Ok(());
    }
    let tool = script.tool(&path);
    if script.must_succeed {
        tool.run()?;
    } else {
        tool.output()?;
    }
    pause(1);
    Ok(())
}

fn on_path(program: &Path) -> bool {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// `AbstractArtifact.read_script_arguments`.
pub struct ScriptArguments {
    pub executable: String,
    pub args: Vec<String>,
    pub input: Option<String>,
    pub sudo: bool,
    pub must_succeed: bool,
    pub print_stderr: bool,
}

impl ScriptArguments {
    pub fn read(value: &Value) -> Option<ScriptArguments> {
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        match value {
            Value::String(s) => Some(ScriptArguments {
                executable: s.clone(),
                args: vec![],
                input: None,
                sudo: false,
                must_succeed: true,
                print_stderr: true,
            }),
            Value::Object(map) => Some(ScriptArguments {
                executable: map.get("executable")?.as_str()?.to_string(),
                args: map
                    .get("args")
                    .map(|a| as_list(a).iter().map(text).collect())
                    .unwrap_or_default(),
                input: map
                    .get("input")
                    .map(|input| as_list(input).iter().map(text).collect::<Vec<_>>().join("")),
                sudo: map.get("sudo") == Some(&Value::Bool(true)),
                must_succeed: map.get("must_succeed") != Some(&Value::Bool(false)),
                print_stderr: map.get("print_stderr") != Some(&Value::Bool(false)),
            }),
            _ => None,
        }
    }

    /// The command for the resolved executable, its output shown.
    pub fn tool(&self, path: &Path) -> Tool {
        let mut tool = Tool::new(path).args(&self.args).show_stdout();
        if self.sudo {
            tool = tool.sudo(perms::Sudo::Yes);
        }
        if !self.print_stderr {
            tool = tool.quiet();
        }
        if let Some(input) = &self.input {
            tool = tool.input(input.clone().into_bytes());
        }
        tool
    }
}

/// Ruby's `sleep` after a change the system needs a moment for.
fn pause(seconds: u64) {
    if !cfg!(test) {
        std::thread::sleep(Duration::from_secs(seconds));
    }
}

// ------------------------------------------------------------ launchctl

/// `wildcard_pattern`.
fn wildcard_pattern(search: &str) -> String {
    regex::escape(search).replace("\\*", ".*")
}

fn launchctl_list() -> String {
    Tool::new("/bin/launchctl")
        .args(["list"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// `find_launchctl_with_wildcard`: running services whose label matches.
fn services_matching(listing: &str, search: &str) -> Vec<String> {
    let Ok(regex) = Regex::new(&wildcard_pattern(search)) else {
        return vec![];
    };
    listing
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid: i64 = fields.next()?.parse().unwrap_or(0);
            let id = fields.nth(1)?;
            (pid != 0 && regex.is_match(id)).then(|| id.to_string())
        })
        .collect()
}

/// `uninstall_launchctl`.
fn launchctl(cfg: &Config, services: &[String]) {
    let mut all: Vec<String> = Vec::new();
    for service in services {
        if service.contains('*') {
            all.extend(services_matching(&launchctl_list(), service));
        } else {
            all.push(service.clone());
        }
    }
    for service in all {
        output::ohai(&format!("Removing launchctl service {service}"));
        // Labels are shared with the host's own launchd, so a run that may not
        // touch the host leaves them alone.
        if !automation_allowed() {
            continue;
        }
        remove_service(cfg, &service, false);
        remove_service(cfg, &service, true);
    }
}

/// `remove_launchctl_service`. Nothing here is fatal: `must_succeed: false`.
fn remove_service(cfg: &Config, service: &str, sudo: bool) {
    let base = if sudo {
        PathBuf::from("/")
    } else {
        cfg.home.clone()
    };
    let paths = ["LaunchAgents", "LaunchDaemons"].map(|dir| {
        base.join("Library")
            .join(dir)
            .join(format!("{service}.plist"))
    });
    let as_path = Path::new(service);
    let is_file = as_path.is_absolute() && as_path.exists();
    let tool = |program: &str| {
        let tool = Tool::new(program);
        if sudo { tool.root() } else { tool }
    };
    if sudo {
        if perms::env_flag("HOMEBREW_NO_SUDO") {
            return;
        }
        // A service that is neither loaded nor on disk needs no password.
        if !is_file
            && paths.iter().all(|p| !p.exists())
            && Tool::new("/bin/launchctl")
                .args(["print", &format!("system/{service}")])
                .quiet()
                .output()
                .is_ok_and(|o| o.status.code() == Some(LAUNCHCTL_SERVICE_NOT_FOUND))
        {
            return;
        }
        if !perms::sudo_available() {
            return;
        }
    }
    let succeeded = |tool: Tool| tool.output().is_ok_and(|o| o.status.success());
    let found = service_domains()
        .iter()
        .map(|domain| vec!["print".to_string(), format!("{domain}/{service}")])
        .chain([vec!["list".to_string(), service.to_string()]])
        .any(|args| succeeded(tool("/bin/launchctl").args(args).quiet()));
    if found {
        if !succeeded(tool("/bin/launchctl").args(["remove", service])) {
            return;
        }
        pause(1);
    }
    for path in paths.iter().filter(|p| p.exists()) {
        let _ = tool("/bin/rm").args(["-f", "--"]).args([path]).output();
    }
    if !is_file {
        return;
    }
    let _ = tool("/bin/launchctl")
        .args(["unload", "-w", "--", service])
        .output();
    let _ = tool("/bin/rm").args(["-f", "--", service]).output();
    pause(1);
}

/// `Services::System.candidate_domain_targets`.
fn service_domains() -> Vec<String> {
    let uid = nix::unistd::getuid().as_raw();
    vec![format!("gui/{uid}"), format!("user/{uid}")]
}

// ------------------------------------------------- quit, signal, login_item

const RUNNING_BUNDLE_IDS_SCRIPT: &str = "'use strict';
ObjC.import('AppKit')
function run() {
  var apps = $.NSWorkspace.sharedWorkspace.runningApplications
  var bundleIds = []
  for (var i = 0; i < apps.count; i++) {
    var bundleId = apps.objectAtIndex(i).bundleIdentifier
    if (!bundleId.isNil()) {
      bundleIds.push(ObjC.unwrap(bundleId))
    }
  }
  return bundleIds.join(\"\\n\")
}
";

const RUNNING_SCRIPT: &str = "'use strict';
ObjC.import('stdlib')
function run(argv) {
  try {
    var app = Application(argv[0])
    if (app.running()) {
      $.exit(0)
    }
  } catch (err) { }
  $.exit(1)
}
";

const QUIT_SCRIPT: &str = "'use strict';
ObjC.import('stdlib')
function run(argv) {
  var app = Application(argv[0])
  try {
    app.quit()
  } catch (err) {
    if (app.running()) {
      $.exit(1)
    }
  }
  $.exit(0)
}
";

/// Whether fastbrew may drive the host's applications and services.
/// `FASTBREW_NO_CASK_AUTOMATION=1` suppresses it so tests never raise a TCC
/// prompt, and neither unit tests nor a sandbox run ever do it.
pub fn automation_allowed() -> bool {
    !cfg!(test)
        && !perms::env_flag("FASTBREW_NO_CASK_AUTOMATION")
        && !perms::env_flag("FASTBREW_REQUIRE_SANDBOX")
}

/// `User#gui?`: the current user owns a console login session.
fn gui_session() -> bool {
    let user = perms::current_user();
    Command::new("/usr/bin/who")
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).lines().any(|line| {
                let mut fields = line.split_whitespace();
                fields.next() == Some(user.as_str()) && fields.next() == Some("console")
            })
        })
        .unwrap_or(false)
}

fn javascript(script: &str, args: &[&str]) -> Option<std::process::Output> {
    Command::new("/usr/bin/osascript")
        .args(["-l", "JavaScript", "-e", script])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()
}

fn application_running(bundle_id: &str) -> bool {
    javascript(RUNNING_SCRIPT, &[bundle_id]).is_some_and(|o| o.status.success())
}

/// `expand_bundle_id`: `com.example.*` against the running applications.
fn expand_bundle_id(bundle_id: &str) -> Vec<String> {
    if !bundle_id.contains('*') {
        return vec![bundle_id.to_string()];
    }
    if !gui_session() {
        output::opoo(&format!(
            "Not logged into a GUI; skipping applications matching '{bundle_id}'."
        ));
        return vec![];
    }
    let running = javascript(RUNNING_BUNDLE_IDS_SCRIPT, &[])
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    matching_bundle_ids(&running, bundle_id)
}

fn matching_bundle_ids(running: &str, pattern: &str) -> Vec<String> {
    let Ok(regex) = Regex::new(&format!("(?i)^(?:{})$", wildcard_pattern(pattern))) else {
        return vec![];
    };
    running
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty() && regex.is_match(id))
        .map(str::to_string)
        .collect()
}

/// `uninstall_quit`.
fn quit(bundle_ids: &[String], transition: &Transition) {
    if !automation_allowed() {
        return;
    }
    for bundle_id in bundle_ids.iter().flat_map(|id| expand_bundle_id(id)) {
        if !application_running(&bundle_id) {
            continue;
        }
        if !gui_session() {
            output::opoo(&format!(
                "Not logged into a GUI; skipping quitting application ID '{bundle_id}'."
            ));
            continue;
        }
        if super::processes::hosts_this_process(&bundle_id) {
            output::opoo(&format!(
                "Skipping quitting application '{bundle_id}' as `brew` is running inside it."
            ));
            continue;
        }
        output::ohai(&format!("Quitting application '{bundle_id}'..."));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let quit = loop {
            let _ = javascript(QUIT_SCRIPT, &[&bundle_id]);
            if !application_running(&bundle_id) {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if quit {
            println!("Application '{bundle_id}' quit successfully.");
            if transition.upgrade {
                transition.reopen.borrow_mut().push(bundle_id);
            }
        } else {
            output::opoo(&format!("Application '{bundle_id}' did not quit."));
        }
    }
}

/// `Cask::Upgrade.reopen_apps_after_upgrade`: open what [`quit`] closed, once
/// LaunchServices knows the new version.
pub(super) fn reopen(bundle_ids: &[String], apps: &[PathBuf]) {
    if bundle_ids.is_empty() || !automation_allowed() {
        return;
    }
    const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
    for app in apps.iter().filter(|app| app.exists()) {
        let _ = Tool::new(LSREGISTER).args(["-f"]).args([app]).output();
    }
    output::ohai(&format!(
        "Reopening {} closed during upgrade:",
        output::plural(bundle_ids.len() as u64, "application")
    ));
    for bundle_id in bundle_ids {
        println!("{bundle_id}");
        // A clean environment: the app must not inherit this one.
        let _ = Command::new("/usr/bin/open")
            .args(["-b", bundle_id])
            .env_clear()
            .status();
    }
}

/// `directives[:signal] = Array(directives[:signal]).flatten.each_slice(2)`.
fn signal_pairs(value: &Value) -> Vec<(String, String)> {
    fn flatten(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Array(items) => items.iter().for_each(|v| flatten(v, out)),
            Value::String(s) => out.push(s.clone()),
            _ => {}
        }
    }
    let mut flat: Vec<String> = Vec::new();
    flatten(value, &mut flat);
    flat.chunks(2)
        .filter(|c| c.len() == 2)
        .map(|c| (c[0].clone(), c[1].clone()))
        .collect()
}

/// `running_processes`: pids of the `launchctl list` entries of a bundle id.
fn pids_of(listing: &str, bundle_id: &str) -> Vec<i32> {
    let Ok(regex) = Regex::new(&format!(
        r"^(?:application\.)?{}(?:\.\d+){{0,2}}$",
        regex::escape(bundle_id)
    )) else {
        return vec![];
    };
    listing
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let pid: i32 = fields.next()?.trim().parse().ok()?;
            let label = fields.nth(1)?;
            (pid != 0 && regex.is_match(label)).then_some(pid)
        })
        .collect()
}

/// `uninstall_signal`.
fn signal(value: &Value) {
    if !automation_allowed() {
        return;
    }
    let pairs = signal_pairs(value).into_iter().flat_map(|(signal, id)| {
        expand_bundle_id(&id)
            .into_iter()
            .map(move |id| (signal.clone(), id))
            .collect::<Vec<_>>()
    });
    for (signal, bundle_id) in pairs {
        let mut pids = pids_of(&launchctl_list(), &bundle_id);
        if pids.is_empty() {
            continue;
        }
        if super::processes::hosts_this_process(&bundle_id) {
            output::opoo(&format!(
                "Skipping signalling application '{bundle_id}' as `brew` is running inside it."
            ));
            continue;
        }
        // A pid that belongs to somebody else, or that has already gone, is
        // not this application any more.
        let uid = nix::unistd::getuid().as_raw();
        pids.retain(|pid| super::processes::real_uid(*pid) == Some(uid));
        if pids.is_empty() {
            continue;
        }
        output::ohai(&format!(
            "Signalling '{signal}' to application ID '{bundle_id}'"
        ));
        let number = format!("SIG{}", signal.trim_start_matches("SIG"))
            .parse::<nix::sys::signal::Signal>()
            .ok();
        for pid in &pids {
            let target = nix::unistd::Pid::from_raw(*pid);
            if let Err(error) = nix::sys::signal::kill(target, number) {
                let listed: Vec<String> = pids.iter().map(i32::to_string).collect();
                output::opoo(&format!(
                    "Failed to kill {bundle_id} PIDs {} with signal {signal}: {}",
                    listed.join(", "),
                    error.desc()
                ));
                break;
            }
        }
        pause(3);
    }
}

/// `uninstall_login_item`'s `(type, id)` pairs: one for each app the cask
/// installs, then the declared ones.
fn login_item_targets(apps: &[PathBuf], value: &Value) -> Vec<(&'static str, String)> {
    let declared = match value {
        Value::Object(_) => vec![value.clone()],
        other => as_list(other),
    };
    apps.iter()
        .map(|app| ("path", app.to_string_lossy().into_owned()))
        .chain(declared.iter().filter_map(|item| {
            match item {
                Value::String(name) => Some(("name", name.clone())),
                Value::Object(map) => map
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|path| ("path", path.to_string())),
                _ => None,
            }
        }))
        .collect()
}

fn login_items(items: &[(&'static str, String)]) {
    for (kind, id) in items {
        output::ohai(&format!("Removing login item {id}"));
        if !automation_allowed() {
            continue;
        }
        let script = format!(
            "tell application \"System Events\" to delete every login item whose {kind} is \"{}\"",
            id.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let removed = Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !removed {
            output::opoo(&format!(
                "Removal of login item {id} failed. Enable Automation access for \"Terminal → System Events\" in:\n  System Settings → Privacy & Security → Automation\nif you haven't already."
            ));
        }
        pause(1);
    }
}

// ------------------------------------------------------------- kext, pkg

/// `uninstall_kext`.
fn kext(kexts: &[String]) -> Result<()> {
    let root = |program: &str, args: &[&str]| Tool::new(program).args(args).root().run();
    for kext in kexts {
        output::ohai(&format!("Unloading kernel extension {kext}"));
        let loaded = root("/usr/sbin/kextstat", &["-l", "-b", kext])?;
        if loaded.stdout.len() > 1 {
            root("/sbin/kextunload", &["-b", kext])?;
            pause(1);
        }
        let found = root("/usr/sbin/kextfind", &["-b", kext])?;
        for path in String::from_utf8_lossy(&found.stdout).lines() {
            output::ohai(&format!("Removing kernel extension {path}"));
            root("/bin/rm", &["-rf", path])?;
        }
    }
    Ok(())
}

/// `uninstall_pkgutil`.
fn pkgutil(cfg: &Config, patterns: &[String]) -> Result<()> {
    output::ohai("Uninstalling packages with `sudo` (which may request your password)...");
    for pattern in patterns {
        let listed = Tool::new("/usr/sbin/pkgutil")
            .args([format!("--pkgs={pattern}")])
            .output()?;
        for id in String::from_utf8_lossy(&listed.stdout).lines() {
            println!("{id}");
            uninstall_pkg(cfg, id)?;
        }
    }
    Ok(())
}

/// What `pkgutil --files` lists for a package, by how it has to be removed.
#[derive(Debug, Default, PartialEq)]
struct PkgContents {
    files: Vec<PathBuf>,
    /// Symlinks and device nodes.
    specials: Vec<PathBuf>,
    /// Deepest first.
    directories: Vec<PathBuf>,
}

/// `Cask::Pkg#pkgutil_bom_*`: the package's paths that macOS can spare.
fn pkg_contents(cfg: &Config, root: &Path, listing: &str) -> PkgContents {
    use std::os::unix::fs::FileTypeExt;
    let mut contents = PkgContents::default();
    for path in listing.lines().map(|l| root.join(l)) {
        if super::macos::undeletable(cfg, &path) {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let kind = metadata.file_type();
        if kind.is_symlink() || kind.is_char_device() || kind.is_block_device() {
            contents.specials.push(path);
        } else if kind.is_file() {
            contents.files.push(path);
        } else if kind.is_dir() {
            contents.directories.push(path);
        }
    }
    contents
        .directories
        .sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    contents
}

/// `cask/utils/rmdir.sh`: remove each directory that is empty once its
/// `.DS_Store` and broken symlinks are gone.
const RMDIR_SH: &str = r#"
set -euo pipefail
if rmdir -- "${@}" &>/dev/null
then
  exit
fi
for path in "${@}"
do
  if [[ -L "${path}" ]]
  then
    /bin/rm -- "${path}"
  elif [[ -d "${path}" ]]
  then
    if [[ -e "${path}/.DS_Store" ]]
    then
      /bin/rm -- "${path}/.DS_Store"
    fi
    /usr/bin/find "${path}" -mindepth 1 -maxdepth 1 -type l ! -exec test -e {} \; -delete || true
    /usr/bin/find "${path}" -maxdepth 0 -type d -empty -exec rmdir -- {} \;
  elif [[ -e "${path}" ]]
  then
    rmdir -- "${path}"
  fi
done
"#;

fn rmdir_tool(directories: &[PathBuf]) -> Tool {
    let args: Vec<OsString> = ["-0", "--", "/bin/bash", "-c", RMDIR_SH, "rmdir.sh"]
        .map(OsString::from)
        .to_vec();
    Tool::new("/usr/bin/xargs")
        .args(args)
        .input(null_separated(directories))
}

/// `Cask::Pkg#uninstall`: delete the package's files, then forget the receipt.
fn uninstall_pkg(cfg: &Config, package_id: &str) -> Result<()> {
    let pkgutil = "/usr/sbin/pkgutil";
    let info = Tool::new(pkgutil)
        .args(["--pkg-info-plist", package_id])
        .run()?;
    let root = pkg_root(&info.stdout).ok_or_else(|| {
        Error::user(format!(
            "Could not read the install location of {package_id}."
        ))
    })?;
    let listing = Tool::new(pkgutil).args(["--files", package_id]).run()?;
    let contents = pkg_contents(cfg, &root, &String::from_utf8_lossy(&listing.stdout));
    for paths in [&contents.files, &contents.specials] {
        if !paths.is_empty() {
            Tool::new("/usr/bin/xargs")
                .args(["-0", "--", "/bin/rm", "--"])
                .input(null_separated(paths))
                .root()
                .run()?;
        }
    }
    if !contents.directories.is_empty() {
        rmdir_tool(&contents.directories).root().run()?;
    }
    if !super::macos::undeletable(cfg, &root) {
        rmdir_tool(std::slice::from_ref(&root)).root().run()?;
    }
    Tool::new(pkgutil)
        .args(["--forget", package_id])
        .root()
        .run()
        .map(drop)
}

/// `Cask::Pkg#root`: `volume` joined with `install-location`.
fn pkg_root(info: &[u8]) -> Option<PathBuf> {
    let value = plist::Value::from_reader_xml(std::io::Cursor::new(info)).ok()?;
    let dict = value.as_dictionary()?;
    let volume = dict.get("volume")?.as_string()?;
    let location = dict.get("install-location")?.as_string()?;
    Some(PathBuf::from(volume).join(location))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (tempfile::TempDir, Config) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let cfg = crate::cask::tests_support::config(&root);
        std::fs::create_dir_all(&cfg.home).unwrap();
        (tmp, cfg)
    }

    fn context(cfg: &Config) -> CaskContext {
        CaskContext {
            token: "demo".into(),
            name: "Demo".into(),
            version: "1.0".into(),
            staged_path: cfg.caskroom().join("demo/1.0"),
            caskroom_path: cfg.caskroom().join("demo"),
            only_path: None,
            auto_updates: false,
            temp: cfg.temp.join("cask-demo-test"),
        }
    }

    fn stanza(kind: &str, args: Value) -> ArtifactSpec {
        ArtifactSpec {
            kind: kind.into(),
            args: vec![args],
        }
    }

    #[test]
    fn signal_pairs_flatten() {
        assert_eq!(
            signal_pairs(&json!([["TERM", "com.a"], ["KILL", "com.b"]])),
            vec![
                ("TERM".to_string(), "com.a".to_string()),
                ("KILL".to_string(), "com.b".to_string())
            ]
        );
        assert_eq!(
            signal_pairs(&json!(["TERM", "com.a"])),
            vec![("TERM".to_string(), "com.a".to_string())]
        );
    }

    /// Ruby's glob leaves dotfiles out of `*`: a cask that deletes
    /// `~/Library/Demo/*` does not delete what is hidden there.
    #[test]
    fn globs_like_ruby() {
        let (_tmp, cfg) = fixture();
        let dir = cfg.home.join("Library/Demo");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a.log", "b.log", "c.txt", ".hidden"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        assert_eq!(
            resolve_paths(&cfg, "delete", &json!("~/Library/Demo/*")),
            vec![(
                "~/Library/Demo/*".to_string(),
                vec![dir.join("a.log"), dir.join("b.log"), dir.join("c.txt")]
            )]
        );
        assert_eq!(
            glob_paths(&format!("{}/{{a,b}}.log", dir.display())),
            vec![dir.join("a.log"), dir.join("b.log")]
        );
        assert_eq!(expand_braces("x{a,{b,c}d}y"), ["xay", "xbdy", "xcdy"]);
    }

    #[test]
    fn refuses_paths_no_cask_may_delete() {
        let (_tmp, cfg) = fixture();
        let library = cfg.home.join("Library");
        std::fs::create_dir_all(library.join("Demo")).unwrap();
        std::fs::create_dir_all(library.join("Keychains")).unwrap();
        let resolved = resolve_paths(
            &cfg,
            "delete",
            &json!([
                "relative/path",
                "/tmp/../etc",
                "/tmp/./x",
                "~/Library",
                "~/Library/*"
            ]),
        );
        assert_eq!(
            resolved,
            vec![
                ("~/Library".to_string(), vec![]),
                ("~/Library/*".to_string(), vec![library.join("Demo")]),
            ]
        );
    }

    /// `delete` runs before the artifacts go, `rmdir` after them; a `zap`
    /// stanza defers everything that removes files.
    #[test]
    fn deferred_directives() {
        let (_tmp, cfg) = fixture();
        let ctx = context(&cfg);
        let make = |name: &str| {
            let dir = cfg.home.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let (deleted, removed, zapped) = (make("deleted"), make("removed"), make("zapped"));
        let uninstall = stanza(
            "uninstall",
            json!({"delete": ["~/deleted"], "rmdir": "~/removed"}),
        );
        let zap = stanza("zap", json!({"delete": "~/zapped"}));
        let stanzas = [&uninstall, &zap];
        let transition = Transition::default();
        let opts = ArtifactOptions::default();

        dispatch(&cfg, &stanzas, &[], &ctx, opts, &transition, false).unwrap();
        assert!(!deleted.exists());
        assert!(removed.exists() && zapped.exists());

        dispatch(&cfg, &stanzas, &[], &ctx, opts, &transition, true).unwrap();
        assert!(!removed.exists() && !zapped.exists());
    }

    #[test]
    fn rmdir_keeps_directories_with_files() {
        let (_tmp, cfg) = fixture();
        let empty = cfg.home.join("empty");
        std::fs::create_dir_all(empty.join("a/b")).unwrap();
        std::fs::write(empty.join("a/.DS_Store"), "").unwrap();
        let full = cfg.home.join("full");
        std::fs::create_dir_all(full.join("a")).unwrap();
        std::fs::write(full.join("a/keep"), "").unwrap();
        rmdir(&cfg, &json!(["~/empty", "~/full"]));
        assert!(!empty.exists());
        assert!(full.join("a/keep").exists());
    }

    #[test]
    fn trash_keeps_both_files_of_one_name() {
        let (_tmp, cfg) = fixture();
        for dir in ["one", "two"] {
            std::fs::create_dir_all(cfg.home.join(dir)).unwrap();
            std::fs::write(cfg.home.join(dir).join("prefs"), dir).unwrap();
        }
        trash(&cfg, &json!(["~/one/prefs", "~/two/prefs"]));
        let read = |name: &str| std::fs::read_to_string(cfg.home.join(".Trash").join(name));
        assert_eq!(read("prefs").unwrap(), "one");
        assert_eq!(read("prefs 1").unwrap(), "two");
    }

    #[test]
    fn missing_script_is_an_error_unless_forced() {
        let (_tmp, cfg) = fixture();
        let ctx = context(&cfg);
        let value = json!({"executable": "no-such-uninstaller"});
        let run = |force| {
            script(
                &cfg,
                &value,
                &ctx,
                ArtifactOptions {
                    force,
                    ..ArtifactOptions::default()
                },
            )
        };
        assert_eq!(
            run(false).unwrap_err().to_string(),
            "uninstall script no-such-uninstaller does not exist."
        );
        run(true).unwrap();
        // A bare name on the PATH is a command, not a missing file.
        script(&cfg, &json!("true"), &ctx, ArtifactOptions::default()).unwrap();
        // `must_succeed: false` lets the script fail.
        let failing = json!({"executable": "false", "must_succeed": false});
        script(&cfg, &failing, &ctx, ArtifactOptions::default()).unwrap();
        assert!(script(&cfg, &json!("false"), &ctx, ArtifactOptions::default()).is_err());
    }

    #[test]
    fn launchctl_listing() {
        let listing = "PID\tStatus\tLabel\n\
            501\t0\tapplication.com.example.app.123.456\n\
            -\t0\tcom.example.agent\n\
            77\t0\tcom.example.app.helper\n\
            78\t0\tcom.example.app\n";
        assert_eq!(pids_of(listing, "com.example.app"), [501, 78]);
        assert_eq!(
            services_matching(listing, "com.example.app.*"),
            [
                "application.com.example.app.123.456",
                "com.example.app.helper"
            ]
        );
        assert!(services_matching(listing, "com.example.ag*").is_empty());
    }

    #[test]
    fn wildcard_bundle_ids() {
        let running = "com.Adobe.Reader\ncom.adobe.acrobat\norg.other\n";
        assert_eq!(
            matching_bundle_ids(running, "com.adobe.*"),
            ["com.Adobe.Reader", "com.adobe.acrobat"]
        );
        assert!(matching_bundle_ids(running, "adobe.*").is_empty());
    }

    #[test]
    fn login_items_cover_the_installed_apps() {
        let apps = [PathBuf::from("/Applications/Demo.app")];
        assert_eq!(
            login_item_targets(&apps, &json!(["Demo", {"path": "/x/Helper.app"}])),
            [
                ("path", "/Applications/Demo.app".to_string()),
                ("name", "Demo".to_string()),
                ("path", "/x/Helper.app".to_string())
            ]
        );
    }

    #[test]
    fn package_contents_are_sorted_out() {
        let (_tmp, cfg) = fixture();
        let root = cfg.home.join("Library");
        std::fs::create_dir_all(root.join("Demo/deep/er")).unwrap();
        std::fs::create_dir_all(root.join("Preferences")).unwrap();
        std::fs::write(root.join("Demo/file"), "").unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("Demo/link")).unwrap();
        let listing = "Demo\nDemo/deep\nDemo/deep/er\nDemo/file\nDemo/link\nPreferences\ngone\n";
        assert_eq!(
            pkg_contents(&cfg, &root, listing),
            PkgContents {
                files: vec![root.join("Demo/file")],
                specials: vec![root.join("Demo/link")],
                directories: vec![
                    root.join("Demo/deep/er"),
                    root.join("Demo/deep"),
                    root.join("Demo")
                ],
            }
        );
    }

    /// `rmdir.sh` leaves a directory that still holds somebody else's files.
    #[test]
    fn package_directories_go_only_when_empty() {
        let (_tmp, cfg) = fixture();
        let empty = cfg.home.join("empty");
        let shared = cfg.home.join("shared");
        for dir in [&empty, &shared] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(".DS_Store"), "").unwrap();
            std::os::unix::fs::symlink("nowhere", dir.join("broken")).unwrap();
        }
        std::fs::write(shared.join("other"), "").unwrap();
        rmdir_tool(&[empty.clone(), shared.clone()]).run().unwrap();
        assert!(!empty.exists());
        assert!(shared.join("other").exists());
        assert!(!shared.join("broken").is_symlink());
    }

    #[test]
    fn package_root() {
        let info = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>volume</key><string>/</string>
<key>install-location</key><string>Applications</string></dict></plist>"#;
        assert_eq!(pkg_root(info), Some(PathBuf::from("/Applications")));
    }
}

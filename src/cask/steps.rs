//! Declarative cask install steps (`preflight_steps`, `postflight_steps`,
//! `uninstall_preflight_steps`, `uninstall_postflight_steps`).
//!
//! Port of the cask-relevant subset of `Library/Homebrew/install_steps.rb`
//! (`Homebrew::InstallSteps::Runner`). Steps arrive from the API with Ruby
//! symbol keys (`":type"`, `":path"`); [`normalise`] strips the colons so the
//! executor sees the same string keys the Ruby runner does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::output;

use super::config::CaskDirs;
use super::perms::{self, Sudo, Tool};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// `preflight_steps` and `postflight_steps` of an install.
    Install,
    /// The same steps as the cask is removed: undo their symlinks.
    Uninstall,
    /// `uninstall_preflight_steps` and `uninstall_postflight_steps`.
    UninstallSteps,
}

/// Everything a step can resolve a path or template token against.
pub struct StepContext<'a> {
    pub cfg: &'a Config,
    pub dirs: &'a CaskDirs,
    pub token: String,
    pub name: String,
    pub version: String,
    pub arch: String,
    pub staged_path: PathBuf,
    pub caskroom_path: PathBuf,
    /// `Cask#temp`: a directory of this run's own, shared by the two versions
    /// of an upgrade.
    pub temp: PathBuf,
    /// An upgrade or reinstall is running, so the cask comes back.
    pub replaced: bool,
}

/// One normalised step: string keys, no leading colons.
pub type Step = Map<String, Value>;

/// Strip Ruby symbol colons from every hash key, recursively.
pub fn normalise(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (crate::model::sym(k).to_string(), normalise(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(normalise).collect()),
        other => other.clone(),
    }
}

/// Normalise the `{":steps": [..]}` argument of a `*_steps` artifact.
pub fn steps_from_args(args: &[Value]) -> Vec<Step> {
    args.iter()
        .filter_map(|arg| {
            let normalised = normalise(arg);
            normalised
                .get("steps")
                .and_then(Value::as_array)
                .map(|a| a.to_vec())
        })
        .flatten()
        .filter_map(|s| s.as_object().cloned())
        .collect()
}

impl StepContext<'_> {
    /// `Runner#template_token_value`.
    fn token_value(&self, token: &str) -> Option<String> {
        let path = |p: &Path| Some(p.to_string_lossy().into_owned());
        match token {
            "HOMEBREW_PREFIX" => path(&self.cfg.prefix),
            "HOMEBREW_CELLAR" => path(&self.cfg.cellar),
            "HOMEBREW_BREW_FILE" => path(&self.cfg.prefix.join("bin/brew")),
            "name" | "formula_name" => Some(self.name.clone()),
            "token" => Some(self.token.clone()),
            "arch" => Some(self.arch.clone()),
            "user" => std::env::var("USER").ok(),
            "version" => Some(self.version.clone()),
            "version.major" => Some(version_major(&self.version)),
            "version.major_minor" => Some(version_major_minor(&self.version)),
            "staged_path" => path(&self.staged_path),
            "caskroom_path" => path(&self.caskroom_path),
            "temp" => path(&self.temp),
            "appdir" => path(&self.dirs.appdir),
            "bash_completion" => path(&self.dirs.bash_completion),
            "zsh_completion" => path(&self.dirs.zsh_completion),
            "fish_completion" => path(&self.dirs.fish_completion),
            "pwsh_completion" => path(&self.dirs.pwsh_completion),
            _ => None,
        }
    }

    /// `Runner#expand_template_tokens`: `{{token}}`, leaving unknown tokens alone.
    pub fn expand_tokens(&self, content: &str) -> String {
        let mut out = String::with_capacity(content.len());
        let bytes = content.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'{'
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'{'
                && let Some(end) = content[i + 2..].find("}}")
            {
                let token = &content[i + 2..i + 2 + end];
                let valid = !token.is_empty()
                    && token.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && token
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
                if valid {
                    match self.token_value(token) {
                        Some(value) => out.push_str(&value),
                        None => out.push_str(&content[i..i + 4 + end]),
                    }
                    i += 4 + end;
                    continue;
                }
            }
            out.push(content[i..].chars().next().unwrap_or('{'));
            i += content[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        }
        out
    }

    /// `Runner#root_path`: the directory a `base:` value names.
    fn root_path(&self, base: &str) -> Result<PathBuf> {
        match base {
            "home" => Ok(self.cfg.home.clone()),
            "temp" => Ok(self.temp.clone()),
            "homebrew_prefix" => Ok(self.cfg.prefix.clone()),
            "staged_path" => Ok(self.staged_path.clone()),
            "caskroom_path" => Ok(self.caskroom_path.clone()),
            other => self
                .dirs
                .base_for(other)
                .map(Path::to_path_buf)
                .ok_or_else(|| Error::user(format!("unknown install step base: {other}"))),
        }
    }

    /// `Runner#resolve_path`.
    pub fn resolve_path(&self, spec: &Value) -> Result<PathBuf> {
        let (raw, base) = path_spec(spec)?;
        let expanded = self.expand_tokens(&raw);
        match base.as_deref() {
            None | Some("") | Some("absolute") => Ok(expand_user(self.cfg, &expanded)),
            Some("relative") => Ok(PathBuf::from(expanded)),
            Some(base) => Ok(self.root_path(base)?.join(expanded)),
        }
    }

    /// `Runner#link_source`: a `relative` base keeps the literal link target.
    fn link_source(&self, spec: &Value) -> Result<String> {
        let (raw, base) = path_spec(spec)?;
        if base.as_deref() == Some("relative") {
            return Ok(self.expand_tokens(&raw));
        }
        Ok(self.resolve_path(spec)?.to_string_lossy().into_owned())
    }

    /// `Runner#expand_path_glob`.
    pub fn expand_glob(&self, spec: &Value) -> Result<Vec<PathBuf>> {
        let (raw, base) = path_spec(spec)?;
        if matches!(base.as_deref(), Some("search_path") | Some("path")) {
            let path = self.expand_tokens(&raw);
            let mut out = Vec::new();
            for dir in std::env::var("PATH").unwrap_or_default().split(':') {
                let candidate = Path::new(dir).join(&path);
                out.extend(glob_or_literal(&candidate));
            }
            return Ok(out);
        }
        Ok(glob_or_literal(&self.resolve_path(spec)?))
    }

    fn path_spec_exists(&self, spec: &Value) -> bool {
        self.expand_glob(spec)
            .map(|paths| paths.iter().any(|p| p.exists()))
            .unwrap_or(false)
    }
}

fn glob_or_literal(path: &Path) -> Vec<PathBuf> {
    let text = path.to_string_lossy();
    if !text.contains(['?', '*', '[', '{']) {
        return vec![path.to_path_buf()];
    }
    super::directives::glob_paths(&text)
}

/// `DSL.normalise_path_value`: a string, or `{path:, base:}`.
fn path_spec(spec: &Value) -> Result<(String, Option<String>)> {
    match spec {
        Value::String(s) => Ok((s.clone(), None)),
        Value::Object(map) => {
            let path = map
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::user("install step path spec without a path".to_string()))?;
            Ok((
                path.to_string(),
                map.get("base").and_then(Value::as_str).map(str::to_string),
            ))
        }
        _ => Err(Error::user(
            "install step path spec must be a string or object".to_string(),
        )),
    }
}

/// `Pathname#expand_path` on an already token-expanded string.
fn expand_user(cfg: &Config, value: &str) -> PathBuf {
    super::config::expand_path(cfg, value)
}

/// Leading numeric token of a version (`Version#major`).
pub fn version_major(version: &str) -> String {
    version
        .split(|c: char| !c.is_ascii_digit())
        .find(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

/// `major.minor` (`Version#major_minor`).
pub fn version_major_minor(version: &str) -> String {
    let mut parts = version.split('.');
    let major = parts
        .next()
        .map(|p| {
            p.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .unwrap_or_default();
    match parts.next() {
        Some(minor) => {
            let minor: String = minor.chars().take_while(char::is_ascii_digit).collect();
            if minor.is_empty() {
                major
            } else {
                format!("{major}.{minor}")
            }
        }
        None => major,
    }
}

/// Run every step of a `*_steps` artifact for `phase`.
pub fn run(ctx: &StepContext<'_>, steps: &[Step], phase: Phase) -> Result<()> {
    if steps.is_empty() {
        return Ok(());
    }
    make_temp(&ctx.temp)?;
    let mut guard_cache: BTreeMap<String, bool> = BTreeMap::new();
    for step in steps {
        if phase == Phase::Uninstall {
            run_uninstall_step(ctx, step)?;
            continue;
        }
        let kind = step.get("type").and_then(Value::as_str).unwrap_or_default();
        // `uninstall_steps`: a cask that comes back keeps its certificate.
        if phase == Phase::UninstallSteps && ctx.replaced && kind == "delete_keychain_certificate" {
            continue;
        }
        if kind == "move" {
            // A guard would skip the step that restores a lost backup, and
            // nothing would say that the user's files are gone.
            let source = ctx.resolve_path(field(step, "source")?)?;
            if backup_marker(ctx, &source).is_some_and(|m| m.exists())
                && !source.exists()
                && !source.is_symlink()
            {
                return Err(Error::user(format!(
                    "Expected cask backup is missing:\n{}",
                    source.display()
                )));
            }
        }
        if guards_match(ctx, step, &mut guard_cache) {
            run_install_step(ctx, step)?;
        }
    }
    Ok(())
}

/// `Dir.mktmpdir`: a directory only this user can enter.
fn make_temp(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

/// `Runner#temporary_backup_marker`: the file that says something of the
/// user's was moved to `path` inside the run's temporary directory.
fn backup_marker(ctx: &StepContext<'_>, path: &Path) -> Option<PathBuf> {
    use sha2::{Digest, Sha256};
    if !path.starts_with(&ctx.temp) {
        return None;
    }
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    Some(ctx.temp.join(".homebrew-backups").join(hex::encode(digest)))
}

/// `Runner#sudo_required?` with `include_optional: false`: a step that cannot
/// run at all without `sudo`.
pub fn sudo_required(steps: &[Step]) -> bool {
    steps.iter().any(|step| {
        flag(step, "sudo")
            || step.get("type").and_then(Value::as_str) == Some("delete_keychain_certificate")
    })
}

fn guards_match(ctx: &StepContext<'_>, step: &Step, cache: &mut BTreeMap<String, bool>) -> bool {
    let Some(guards) = step.get("guards").and_then(Value::as_array) else {
        return true;
    };
    guards.iter().all(|guard| {
        let key = guard.to_string();
        if let Some(cached) = cache.get(&key) {
            return *cached;
        }
        let condition = guard.get("condition").and_then(Value::as_str).unwrap_or("");
        let matches = match condition {
            "if_exists" => ctx.path_spec_exists(guard),
            "unless_exists" => !ctx.path_spec_exists(guard),
            "on" => match guard.get("value").and_then(Value::as_str) {
                Some("macos") => cfg!(target_os = "macos"),
                Some("linux") => cfg!(target_os = "linux"),
                _ => false,
            },
            _ => false,
        };
        cache.insert(key, matches);
        matches
    })
}

fn field<'a>(step: &'a Step, key: &str) -> Result<&'a Value> {
    step.get(key)
        .ok_or_else(|| Error::user(format!("install step is missing '{key}'")))
}

fn flag(step: &Step, key: &str) -> bool {
    step.get(key) == Some(&Value::Bool(true))
}

fn needs_sudo(step: &Step, target_dir: &Path) -> bool {
    match step.get("sudo") {
        Some(Value::Bool(true)) => true,
        Some(Value::String(s)) if s == "if_needed" => !perms::is_writable(target_dir),
        _ => false,
    }
}

fn run_install_step(ctx: &StepContext<'_>, step: &Step) -> Result<()> {
    let kind = field(step, "type")?.as_str().unwrap_or_default();
    match kind {
        "mkdir" => {
            std::fs::create_dir(ctx.resolve_path(field(step, "path")?)?)?;
        }
        "mkdir_p" => {
            std::fs::create_dir_all(ctx.resolve_path(field(step, "path")?)?)?;
        }
        "touch" => {
            let path = ctx.resolve_path(field(step, "path")?)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if !path.exists() {
                std::fs::File::create(&path)?;
            } else {
                crate::fsutil::set_mtime(&path, std::time::SystemTime::now())?;
            }
        }
        "move" => {
            let source = resolve_source(ctx, step)?;
            let target = ctx.resolve_path(field(step, "target")?)?;
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let destination = destination(&source, &target);
            let exists = || Error::user(format!("File exists - {}", destination.display()));
            if step.contains_key("overwrite") {
                let overwrite = flag(step, "overwrite") || flag(step, "force");
                if destination.exists() && !overwrite {
                    return Err(exists());
                }
            } else if destination.is_dir() {
                // `FileUtils.mv` replaces a file but not a directory.
                return Err(exists());
            }
            if !source.exists() && !source.is_symlink() {
                return Err(Error::user(format!(
                    "No such file or directory - {}",
                    source.display()
                )));
            }
            if destination != source {
                super::unpack::move_path(&source, &destination)?;
            }
            if let Some(marker) = backup_marker(ctx, &destination) {
                std::fs::create_dir_all(marker.parent().unwrap_or(&ctx.temp))?;
                std::fs::write(marker, "")?;
            }
            if let Some(marker) = backup_marker(ctx, &source) {
                let _ = std::fs::remove_file(marker);
            }
        }
        "move_children" | "move_contents" => {
            let source = ctx.resolve_path(field(step, "source")?)?;
            let target = ctx.resolve_path(field(step, "target")?)?;
            std::fs::create_dir_all(&target)?;
            let children: Vec<PathBuf> = std::fs::read_dir(&source)?
                .flatten()
                .map(|e| e.path())
                .filter(|p| *p != target)
                .collect();
            for child in children {
                let dst = target.join(child.file_name().unwrap_or_default());
                super::unpack::move_path(&child, &dst)?;
            }
        }
        "copy" => {
            let source = resolve_source(ctx, step)?;
            let target = ctx.resolve_path(field(step, "target")?)?;
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let destination = destination(&source, &target);
            let overwrite = step.get("overwrite") != Some(&Value::Bool(false));
            if destination.exists() && !overwrite {
                return Err(Error::user(format!(
                    "File exists - {}",
                    destination.display()
                )));
            }
            // `copy source/. target` copies the contents, like `FileUtils.cp_r`.
            let source = if source.file_name().map(|n| n == ".").unwrap_or(false) {
                source.parent().unwrap_or(&source).to_path_buf()
            } else {
                source
            };
            if source.is_dir() && !flag(step, "recursive") {
                return Err(Error::user(format!(
                    "Is a directory - {}",
                    source.display()
                )));
            }
            copy_over(&source, &destination)?;
        }
        "remove" => {
            let mut paths: Vec<PathBuf> = Vec::new();
            for spec in field(step, "paths")?.as_array().unwrap_or(&vec![]) {
                paths.extend(ctx.expand_glob(spec)?);
            }
            if let Some(needle) = step.get("symlink_target_contains").and_then(Value::as_str) {
                paths.retain(|p| {
                    p.is_symlink()
                        && std::fs::read_link(p)
                            .map(|t| t.to_string_lossy().contains(needle))
                            .unwrap_or(false)
                });
            }
            if let Some(needle) = step.get("content_contains").and_then(Value::as_str) {
                paths.retain(|p| {
                    std::fs::read_to_string(p)
                        .map(|t| t.contains(needle))
                        .unwrap_or(false)
                });
            }
            for path in paths {
                let parent = path.parent().unwrap_or(Path::new("/")).to_path_buf();
                if needs_sudo(step, &parent) {
                    perms::remove(&path)?;
                } else if flag(step, "recursive") {
                    super::unpack::remove_path(&path)?;
                } else {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        "symlink" => {
            let target = ctx.resolve_path(field(step, "target")?)?;
            if flag(step, "source_glob") {
                let sources = ctx.expand_glob(field(step, "source")?)?;
                if sources.is_empty() {
                    return Ok(());
                }
                if sources.len() > 1 || target.is_dir() {
                    std::fs::create_dir_all(&target)?;
                    for source in sources {
                        let link = target.join(source.file_name().unwrap_or_default());
                        create_symlink(&source.to_string_lossy(), &link, step)?;
                    }
                } else {
                    create_symlink(&sources[0].to_string_lossy(), &target, step)?;
                }
            } else {
                let source = ctx.link_source(field(step, "source")?)?;
                create_symlink(&source, &target, step)?;
            }
        }
        "write" => {
            let content = step
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| Error::user("install step write requires content".to_string()))?;
            let path = ctx.resolve_path(field(step, "path")?)?;
            if flag(step, "overwrite") || !path.exists() {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                crate::keg::atomic_write(&path, ctx.expand_tokens(content).as_bytes())?;
            }
        }
        "inreplace" => {
            let path = ctx.resolve_path(field(step, "path")?)?;
            let before = ctx.expand_tokens(field(step, "before")?.as_str().unwrap_or_default());
            let after = ctx.expand_tokens(field(step, "after")?.as_str().unwrap_or_default());
            inreplace(step, &path, &before, &after)?;
        }
        "link_dir" => {
            let source = ctx.resolve_path(field(step, "source")?)?;
            let target = ctx.resolve_path(field(step, "target")?)?;
            link_tree(&source, &target)?;
        }
        "link_children" => {
            let source = ctx.resolve_path(field(step, "source")?)?;
            let target = ctx.resolve_path(field(step, "target")?)?;
            let affix = |key: &str| {
                ctx.expand_tokens(step.get(key).and_then(Value::as_str).unwrap_or_default())
            };
            let (prefix, suffix) = (affix("prefix"), affix("suffix"));
            std::fs::create_dir_all(&target)?;
            for child in std::fs::read_dir(&source)?.flatten() {
                let name = child.file_name();
                let link = target.join(format!("{prefix}{}{suffix}", name.to_string_lossy()));
                replace_link(&child.path(), &link)?;
            }
        }
        "run" => run_command_step(ctx, step)?,
        "terminate_process" => terminate_process(ctx, step)?,
        "set_permissions" => {
            let paths = existing_paths(ctx, step)?;
            if paths.is_empty() {
                return Ok(());
            }
            let mut args: Vec<String> = Vec::new();
            if !flag(step, "non_recursive") {
                args.push("-R".to_string());
            }
            args.push("--".to_string());
            args.push(
                field(step, "permissions")?
                    .as_str()
                    .unwrap_or("u+w")
                    .to_string(),
            );
            Tool::new("/bin/chmod").args(args).args(&paths).run()?;
        }
        "set_ownership" => {
            let paths = existing_paths(ctx, step)?;
            if paths.is_empty() {
                return Ok(());
            }
            for path in &paths {
                perms::check_app_management(path, "change the ownership of")?;
            }
            output::ohai(&format!(
                "Changing ownership of paths required by {}...",
                ctx.token
            ));
            let user = step
                .get("user")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(perms::current_user);
            let group = step.get("group").and_then(Value::as_str).unwrap_or("staff");
            let mut args: Vec<String> = Vec::new();
            if !flag(step, "non_recursive") {
                args.push("-R".to_string());
            }
            args.push("--".to_string());
            args.push(format!("{user}:{group}"));
            Tool::new("/usr/sbin/chown")
                .args(args)
                .args(&paths)
                .sudo(Sudo::IfNeeded)
                .run()?;
        }
        "warn" => {
            output::opoo(&ctx.expand_tokens(field(step, "message")?.as_str().unwrap_or_default()));
        }
        "delete_keychain_certificate" => delete_keychain_certificate(ctx, step)?,
        other => {
            return Err(Error::user(format!(
                "Unknown cask install step '{other}'; use `brew install --cask` for this cask."
            )));
        }
    }
    Ok(())
}

/// `Runner#run_uninstall_step`: only `symlink` steps flagged `uninstall: true`.
fn run_uninstall_step(ctx: &StepContext<'_>, step: &Step) -> Result<()> {
    if field(step, "type")?.as_str() != Some("symlink") || !flag(step, "uninstall") {
        return Ok(());
    }
    let target = ctx.resolve_path(field(step, "target")?)?;
    if !target.is_symlink() {
        return Ok(());
    }
    let source = ctx.link_source(field(step, "source")?)?;
    let links_to_source = std::fs::read_link(&target)
        .map(|t| t.as_os_str() == std::ffi::OsStr::new(&source))
        .unwrap_or(false);
    if !links_to_source {
        return Ok(());
    }
    let parent = target.parent().unwrap_or(Path::new("/")).to_path_buf();
    if needs_sudo(step, &parent) {
        perms::remove(&target)?;
    } else {
        let _ = std::fs::remove_file(&target);
    }
    Ok(())
}

fn resolve_source(ctx: &StepContext<'_>, step: &Step) -> Result<PathBuf> {
    let spec = field(step, "source")?;
    let source = ctx.resolve_path(spec)?;
    if !flag(step, "source_glob") {
        return Ok(source);
    }
    let mut matches: Vec<PathBuf> = ctx
        .expand_glob(spec)?
        .into_iter()
        .filter(|p| p.exists() || p.is_symlink())
        .collect();
    matches.dedup();
    if matches.len() != 1 {
        return Err(Error::user(format!(
            "install step source glob must match exactly one path: {}",
            source.display()
        )));
    }
    Ok(matches.remove(0))
}

/// `Runner#step_destination`: a directory target keeps the source basename.
fn destination(source: &Path, target: &Path) -> PathBuf {
    if target.is_dir() {
        target.join(source.file_name().unwrap_or_default())
    } else {
        target.to_path_buf()
    }
}

fn existing_paths(ctx: &StepContext<'_>, step: &Step) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for spec in field(step, "paths")?.as_array().unwrap_or(&vec![]) {
        out.extend(ctx.expand_glob(spec)?.into_iter().filter(|p| p.exists()));
    }
    Ok(out)
}

/// `FileUtils.cp_r(source, target, remove_destination: true)`: files and
/// symlinks are replaced, directories are merged into what is there.
fn copy_over(source: &Path, destination: &Path) -> Result<()> {
    if destination.is_symlink() || destination.is_file() {
        std::fs::remove_file(destination)?;
    }
    if source.is_symlink() || !source.is_dir() {
        return super::unpack::copy_path(source, destination);
    }
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)?.flatten() {
        copy_over(&entry.path(), &destination.join(entry.file_name()))?;
    }
    Ok(())
}

/// The `link_dir` step: mirror the directories of `source` under `target` and
/// link its files.
fn link_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(source).follow_links(false) {
        let entry = entry.map_err(|e| Error::user(e.to_string()))?;
        let relative = entry.path().strip_prefix(source).unwrap_or(Path::new(""));
        let link = if relative.as_os_str().is_empty() {
            target.to_path_buf()
        } else {
            target.join(relative)
        };
        if entry.file_name() == ".DS_Store" || (link.is_dir() && !link.is_symlink()) {
            continue;
        }
        if entry.file_type().is_dir() {
            if link.is_symlink() || link.exists() {
                std::fs::remove_file(&link)?;
            }
            std::fs::create_dir_all(&link)?;
        } else {
            replace_link(entry.path(), &link)?;
        }
    }
    Ok(())
}

/// `Pathname#install_symlink`: a relative symlink, replacing what is there.
fn replace_link(source: &Path, link: &Path) -> Result<()> {
    if link.is_symlink() || link.exists() {
        std::fs::remove_file(link)?;
    }
    crate::keg::make_relative_symlink(link, source)?;
    Ok(())
}

/// `Utils::Inreplace.inreplace`: replacing nothing is an error, because it
/// means the file is not the one the cask was written for.
fn inreplace(step: &Step, path: &Path, before: &str, after: &str) -> Result<()> {
    let text = std::fs::read_to_string(path)?;
    let first_only = flag(step, "first_only");
    let replaced = if flag(step, "regexp") {
        let options = step
            .get("regexp_options")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let regex = regex::RegexBuilder::new(before)
            // `^` and `$` always match at line ends in Ruby.
            .multi_line(true)
            .case_insensitive(options & 1 != 0)
            .ignore_whitespace(options & 2 != 0)
            .dot_matches_new_line(options & 4 != 0)
            .build()
            .map_err(|e| Error::user(format!("invalid install step pattern: {e}")))?;
        regex
            .replacen(
                &text,
                usize::from(first_only),
                |captures: &regex::Captures<'_>| ruby_replacement(after, captures),
            )
            .into_owned()
    } else if first_only {
        text.replacen(before, after, 1)
    } else {
        text.replace(before, after)
    };
    if replaced == text && !flag(step, "skip_audit") {
        return Err(Error::user(format!(
            "inreplace failed\n{}:\n  expected replacement of {before:?} with {after:?}",
            path.display()
        )));
    }
    crate::keg::atomic_write(path, replaced.as_bytes())?;
    Ok(())
}

/// The replacement string of `String#gsub`: `\\1` is a group, `\\0` and `\\&`
/// the whole match, and `\\\\` a backslash.
fn ruby_replacement(after: &str, captures: &regex::Captures<'_>) -> String {
    let mut out = String::new();
    let mut chars = after.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(d) if d.is_ascii_digit() => {
                let group = d.to_digit(10).unwrap_or(0) as usize;
                out.push_str(captures.get(group).map_or("", |m| m.as_str()));
            }
            Some('&') => out.push_str(captures.get(0).map_or("", |m| m.as_str())),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn create_symlink(source: &str, target: &Path, step: &Step) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let parent = target.parent().unwrap_or(Path::new("/")).to_path_buf();
    if needs_sudo(step, &parent) {
        let mut args = vec!["-s".to_string()];
        if flag(step, "force") {
            args.push("-f".to_string());
        }
        args.push(source.to_string());
        args.push(target.to_string_lossy().into_owned());
        return Tool::new("/bin/ln")
            .args(args)
            .sudo(Sudo::Yes)
            .run()
            .map(drop);
    }
    if flag(step, "force") {
        let _ = std::fs::remove_file(target);
    }
    std::os::unix::fs::symlink(source, target)?;
    Ok(())
}

/// The `run` step: `Runner#run_serialised_command`.
fn run_command_step(ctx: &StepContext<'_>, step: &Step) -> Result<()> {
    let spec = field(step, "command")?;
    let (raw, base) = path_spec(spec)?;
    let program = match base.as_deref() {
        None | Some("") | Some("relative") => ctx.expand_tokens(&raw),
        _ => ctx.resolve_path(spec)?.to_string_lossy().into_owned(),
    };

    let args: Vec<String> = step
        .get("args")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|s| ctx.expand_tokens(s))
                .collect()
        })
        .unwrap_or_default();

    let mut tool = Tool::new(program).args(args);
    if flag(step, "sudo") {
        tool = tool.sudo(Sudo::Yes);
    }
    for (key, value) in step
        .get("env")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let value = match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        tool = tool.env(key, &ctx.expand_tokens(&value));
    }
    if let Some(chdir) = step.get("chdir") {
        tool = tool.dir(ctx.resolve_path(chdir)?);
    }
    if let Some(stdin_path) = step.get("stdin_path") {
        tool = tool.input(std::fs::read(ctx.resolve_path(stdin_path)?)?);
    }
    if flag(step, "suppress_stderr") {
        tool = tool.quiet();
    }
    let output = if flag(step, "allow_failure") {
        tool.output()?
    } else {
        tool.run()?
    };
    if flag(step, "print_stdout") {
        print!("{}", String::from_utf8_lossy(&output.stdout));
    }
    if let Some(stdout_path) = step.get("stdout_path")
        && output.status.success()
    {
        let path = ctx.resolve_path(stdout_path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &output.stdout)?;
    }
    Ok(())
}

fn terminate_process(ctx: &StepContext<'_>, step: &Step) -> Result<()> {
    if let Some(notices) = step.get("notices").and_then(Value::as_array) {
        for notice in notices.iter().filter_map(Value::as_str) {
            output::ohai(&ctx.expand_tokens(notice));
        }
    }
    let name = ctx.expand_tokens(field(step, "name")?.as_str().unwrap_or_default());
    let (program, args) = if step.get("match").and_then(Value::as_str) == Some("full") {
        ("/usr/bin/pkill", vec!["-f".to_string(), name])
    } else {
        ("/usr/bin/killall", vec![name])
    };
    let mut tool = Tool::new(program).args(args).show_stdout();
    if flag(step, "sudo") {
        tool = tool.sudo(Sudo::Yes);
    }
    let mut attempts = step.get("attempts").and_then(Value::as_u64).unwrap_or(1);
    loop {
        let Err(error) = tool.run() else {
            return Ok(());
        };
        attempts = attempts.saturating_sub(1);
        if attempts > 0 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }
        if let Some(message) = step.get("failure_message").and_then(Value::as_str) {
            output::opoo(&ctx.expand_tokens(message));
        }
        return if flag(step, "must_succeed") {
            Err(error)
        } else {
            Ok(())
        };
    }
}

fn delete_keychain_certificate(ctx: &StepContext<'_>, step: &Step) -> Result<()> {
    let name = field(step, "name")?.as_str().unwrap_or_default();
    let mut wanted: Option<String> = None;
    if let Some(spec) = step.get("matching_certificate") {
        let certificate = ctx.resolve_path(spec)?;
        if !certificate.exists() {
            return Ok(());
        }
        let out = Tool::new("/usr/bin/openssl")
            .args(["x509", "-fingerprint", "-sha256", "-noout", "-in"])
            .args([&certificate])
            .run()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let hash = text
            .lines()
            .next()
            .and_then(|l| l.split_once('='))
            .map(|(_, v)| v.replace(':', "").trim().to_ascii_uppercase())
            .unwrap_or_default();
        if hash.is_empty() {
            return Ok(());
        }
        wanted = Some(hash);
    }

    let security = |args: &[&str]| {
        Tool::new("/usr/bin/security")
            .args(args)
            .sudo(Sudo::Yes)
            .run()
    };
    let listed = security(&["find-certificate", "-a", "-c", name, "-Z"])?;
    let hashes: Vec<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("SHA-256 hash:"))
        .map(|h| h.trim().to_ascii_uppercase())
        .collect();

    for hash in hashes {
        if wanted.as_ref().is_some_and(|w| *w != hash) {
            continue;
        }
        security(&["delete-certificate", "-Z", &hash])?;
    }
    Ok(())
}

/// Run `program` with `args` followed by `paths`, optionally under `sudo`.
/// Shared with the formula runner in `crate::ops::steps`.
pub fn run_tool(program: &str, args: &[String], paths: &[PathBuf], sudo: bool) -> Result<()> {
    let tool = Tool::new(program).args(args).args(paths).show_stdout();
    let tool = if sudo { tool.sudo(Sudo::Yes) } else { tool };
    tool.run().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context<'a>(cfg: &'a Config, dirs: &'a CaskDirs, staged: PathBuf) -> StepContext<'a> {
        StepContext {
            cfg,
            dirs,
            token: "demo".into(),
            name: "Demo".into(),
            version: "1.2.3".into(),
            arch: "arm64".into(),
            caskroom_path: staged.parent().unwrap_or(Path::new("/")).to_path_buf(),
            staged_path: staged,
            temp: cfg.temp.join("cask-demo-test"),
            replaced: false,
        }
    }

    #[test]
    fn strips_symbol_keys() {
        let raw = serde_json::json!({":type": "mkdir_p", ":path": {":base": "home", ":path": "x"}});
        assert_eq!(
            normalise(&raw),
            serde_json::json!({"type": "mkdir_p", "path": {"base": "home", "path": "x"}})
        );
    }

    #[test]
    fn expands_tokens_and_bases() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let dirs = CaskDirs::resolve(&cfg, &[]);
        let ctx = context(&cfg, &dirs, tmp.path().join("Caskroom/demo/1.2.3"));

        assert_eq!(
            ctx.expand_tokens("{{HOMEBREW_PREFIX}}/share/x"),
            format!("{}/share/x", cfg.prefix.display())
        );
        assert_eq!(ctx.expand_tokens("v{{version.major}}"), "v1");
        assert_eq!(ctx.expand_tokens("v{{version.major_minor}}"), "v1.2");
        assert_eq!(ctx.expand_tokens("{{token}}"), "demo");
        // Unknown tokens survive untouched.
        assert_eq!(ctx.expand_tokens("{{nope}}"), "{{nope}}");

        let spec = serde_json::json!({"base": "homebrew_prefix", "path": "share/x"});
        assert_eq!(ctx.resolve_path(&spec).unwrap(), cfg.prefix.join("share/x"));
        let spec = serde_json::json!({"base": "staged_path", "path": "a/b"});
        assert_eq!(
            ctx.resolve_path(&spec).unwrap(),
            ctx.staged_path.join("a/b")
        );
        let spec = serde_json::json!({"base": "home", "path": "Library/X"});
        assert_eq!(ctx.resolve_path(&spec).unwrap(), cfg.home.join("Library/X"));
        let spec = serde_json::json!({"path": "~/abs"});
        assert_eq!(ctx.resolve_path(&spec).unwrap(), cfg.home.join("abs"));
    }

    #[test]
    fn runs_mkdir_copy_symlink_and_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let dirs = CaskDirs::resolve(&cfg, &[]);
        let staged = tmp.path().join("Caskroom/demo/1.2.3");
        std::fs::create_dir_all(staged.join("payload")).unwrap();
        std::fs::write(staged.join("payload/file.txt"), b"hi").unwrap();
        let ctx = context(&cfg, &dirs, staged.clone());

        let steps: Vec<Step> = serde_json::from_value::<Vec<Value>>(serde_json::json!([
            {"type": "mkdir_p", "path": {"base": "homebrew_prefix", "path": "share/demo"}},
            {"type": "copy", "source": {"base": "staged_path", "path": "payload/file.txt"},
             "target": {"base": "homebrew_prefix", "path": "share/demo/file.txt"}},
            {"type": "symlink", "source": {"base": "homebrew_prefix", "path": "share/demo/file.txt"},
             "target": {"base": "homebrew_prefix", "path": "share/demo/link.txt"}, "uninstall": true},
            {"type": "remove", "paths": [{"base": "staged_path", "path": "payload/file.txt"}]}
        ]))
        .unwrap()
        .into_iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect();

        run(&ctx, &steps, Phase::Install).unwrap();
        assert!(cfg.prefix.join("share/demo/file.txt").is_file());
        assert!(cfg.prefix.join("share/demo/link.txt").is_symlink());
        assert!(!staged.join("payload/file.txt").exists());

        run(&ctx, &steps, Phase::Uninstall).unwrap();
        assert!(!cfg.prefix.join("share/demo/link.txt").is_symlink());
        assert!(cfg.prefix.join("share/demo/file.txt").is_file());
    }

    #[test]
    fn guards_skip_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let dirs = CaskDirs::resolve(&cfg, &[]);
        let ctx = context(&cfg, &dirs, tmp.path().join("Caskroom/demo/1.2.3"));

        let steps: Vec<Step> = serde_json::from_value::<Vec<Value>>(serde_json::json!([
            {"type": "mkdir_p", "path": {"base": "homebrew_prefix", "path": "skipped"},
             "guards": [{"condition": "if_exists", "path": "/definitely/not/here"}]},
            {"type": "mkdir_p", "path": {"base": "homebrew_prefix", "path": "made"},
             "guards": [{"condition": "unless_exists", "path": "/definitely/not/here"}]}
        ]))
        .unwrap()
        .into_iter()
        .map(|v| v.as_object().unwrap().clone())
        .collect();

        run(&ctx, &steps, Phase::Install).unwrap();
        assert!(!cfg.prefix.join("skipped").exists());
        assert!(cfg.prefix.join("made").is_dir());
    }

    #[test]
    fn version_parts() {
        assert_eq!(version_major("1.2.3"), "1");
        assert_eq!(version_major_minor("1.2.3"), "1.2");
        assert_eq!(version_major_minor("2025.0308"), "2025.0308");
        assert_eq!(version_major("v3"), "3");
    }

    fn run_steps(
        cfg: &Config,
        dirs: &CaskDirs,
        staged: &Path,
        phase: Phase,
        json: Value,
    ) -> Result<()> {
        let ctx = context(cfg, dirs, staged.to_path_buf());
        run(
            &ctx,
            &steps_from_args(&[serde_json::json!({":steps": [json]})]),
            phase,
        )
    }

    fn sandbox() -> (tempfile::TempDir, Config, CaskDirs, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let dirs = CaskDirs::resolve(&cfg, &[]);
        let staged = cfg.caskroom().join("demo/1.2.3");
        std::fs::create_dir_all(&staged).unwrap();
        (tmp, cfg, dirs, staged)
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn inreplace_takes_ruby_regexps() {
        let (_tmp, cfg, dirs, staged) = sandbox();
        let file = staged.join("run.sh");
        let go = |options: Value| {
            let mut step = serde_json::json!({
                ":type": "inreplace", ":path": {":base": "staged_path", ":path": "run.sh"}
            });
            step.as_object_mut()
                .unwrap()
                .extend(options.as_object().unwrap().clone());
            run_steps(&cfg, &dirs, &staged, Phase::Install, step)
        };
        write(&file, "a='`dirname \"$0\"`/../bin'\nb=1 b=2\n");
        go(serde_json::json!({
            ":before": "'`dirname \"\\$0\"`.*?/bin'", ":after": "'/opt/j/bin'", ":regexp": true
        }))
        .unwrap();
        go(serde_json::json!({
            ":before": "b=(\\d)", ":after": "<\\1>", ":regexp": true, ":first_only": true
        }))
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "a='/opt/j/bin'\n<1> b=2\n"
        );
        // Replacing nothing means the file is not the expected one.
        let missing = serde_json::json!({":before": "absent", ":after": "x"});
        let error = go(missing.clone()).unwrap_err().to_string();
        assert!(error.starts_with("inreplace failed"), "{error}");
        let mut tolerated = missing;
        tolerated[":skip_audit"] = Value::Bool(true);
        go(tolerated).unwrap();
    }

    #[test]
    fn links_directories_and_children() {
        let (_tmp, cfg, dirs, staged) = sandbox();
        write(&staged.join("src/sub/a"), "a");
        write(&staged.join("src/.DS_Store"), "x");
        write(&staged.join("bin/tool"), "t");
        let target = cfg.prefix.join("lib/demo");
        write(&target.join("sub/kept"), "k");
        run_steps(
            &cfg,
            &dirs,
            &staged,
            Phase::Install,
            serde_json::json!({
                ":type": "link_dir",
                ":source": {":base": "staged_path", ":path": "src"},
                ":target": {":base": "homebrew_prefix", ":path": "lib/demo"}
            }),
        )
        .unwrap();
        let link = target.join("sub/a");
        assert!(std::fs::read_link(&link).unwrap().is_relative());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "a");
        assert!(target.join("sub/kept").is_file());
        assert!(!target.join(".DS_Store").is_symlink());

        run_steps(
            &cfg,
            &dirs,
            &staged,
            Phase::Install,
            serde_json::json!({
                ":type": "link_children", ":prefix": "x-", ":suffix": "-y",
                ":source": {":base": "staged_path", ":path": "bin"},
                ":target": {":base": "homebrew_prefix", ":path": "bin"}
            }),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(cfg.prefix.join("bin/x-tool-y")).unwrap(),
            "t"
        );
    }

    /// What `miniconda` does across an upgrade: the environments are parked in
    /// the run's temporary directory and must never be lost silently.
    #[test]
    fn a_lost_backup_is_an_error() {
        let (_tmp, cfg, dirs, staged) = sandbox();
        let envs = staged.join("envs");
        write(&envs.join("mine"), "1");
        let step = |from: &str, to: &str| {
            serde_json::json!({
                ":type": "move",
                ":source": {":base": from, ":path": "envs"},
                ":target": {":base": to, ":path": "envs"},
                ":guards": [{":condition": "if_exists", ":base": from, ":path": "envs"}]
            })
        };
        let out = step("staged_path", "temp");
        let back = step("temp", "staged_path");
        let go = |json: &Value| run_steps(&cfg, &dirs, &staged, Phase::Install, json.clone());
        go(&out).unwrap();
        assert!(!envs.exists());
        go(&back).unwrap();
        assert!(envs.join("mine").is_file());
        // Restored, so there is nothing to miss any more.
        go(&back).unwrap();

        go(&out).unwrap();
        let ctx = context(&cfg, &dirs, staged.clone());
        std::fs::remove_dir_all(ctx.temp.join("envs")).unwrap();
        let error = go(&back).unwrap_err().to_string();
        assert!(
            error.starts_with("Expected cask backup is missing:\n"),
            "{error}"
        );
    }

    #[test]
    fn move_does_not_overwrite_unless_told_to() {
        let (_tmp, cfg, dirs, staged) = sandbox();
        write(&staged.join("new"), "new");
        write(&staged.join("old"), "old");
        let go = |overwrite: bool| {
            run_steps(
                &cfg,
                &dirs,
                &staged,
                Phase::Install,
                serde_json::json!({
                    ":type": "move", ":overwrite": overwrite,
                    ":source": {":base": "staged_path", ":path": "new"},
                    ":target": {":base": "staged_path", ":path": "old"}
                }),
            )
        };
        assert!(
            go(false)
                .unwrap_err()
                .to_string()
                .starts_with("File exists")
        );
        assert_eq!(std::fs::read_to_string(staged.join("old")).unwrap(), "old");
        go(true).unwrap();
        assert_eq!(std::fs::read_to_string(staged.join("old")).unwrap(), "new");
    }

    #[test]
    fn copy_replaces_a_symlink_instead_of_following_it() {
        let (tmp, cfg, dirs, staged) = sandbox();
        let outside = tmp.path().join("outside");
        write(&outside, "keep");
        write(&staged.join("new"), "new");
        std::os::unix::fs::symlink(&outside, staged.join("link")).unwrap();
        run_steps(
            &cfg,
            &dirs,
            &staged,
            Phase::Install,
            serde_json::json!({
                ":type": "copy",
                ":source": {":base": "staged_path", ":path": "new"},
                ":target": {":base": "staged_path", ":path": "link"}
            }),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(staged.join("link")).unwrap(), "new");
    }

    #[test]
    fn a_cask_that_comes_back_keeps_its_certificate() {
        let (_tmp, cfg, dirs, staged) = sandbox();
        let steps = steps_from_args(&[serde_json::json!({
            ":steps": [{":type": "delete_keychain_certificate", ":name": "Demo CA"}]
        })]);
        let mut ctx = context(&cfg, &dirs, staged);
        ctx.replaced = true;
        run(&ctx, &steps, Phase::UninstallSteps).unwrap();
        // Without `sudo` a real uninstall cannot remove it.
        ctx.replaced = false;
        assert!(run(&ctx, &steps, Phase::UninstallSteps).is_err());
        assert!(sudo_required(&steps));
    }
}

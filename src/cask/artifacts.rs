//! Cask artifact install/uninstall phases (port of `Library/Homebrew/cask/artifact/*`).
//!
//! Supported kinds are listed in `docs/DESIGN.md` 5. `uninstall_artifacts_json`
//! produces the v2-style list written into the cask receipt.
//!
//! Artifacts are handled as [`ArtifactSpec`]s: the kind plus its raw API
//! arguments with Ruby symbol keys stripped and the `$APPDIR`,
//! `$HOMEBREW_PREFIX`, `$HOMEBREW_CELLAR` and `/$HOME` placeholders expanded,
//! which is exactly the form Homebrew stores in `uninstall_artifacts`. The same
//! representation therefore drives an install from the API and an uninstall
//! from an installed receipt.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Map, Value};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::model::{CaskEntry, sym};
use crate::output;

use super::auto_updates::BundleVersion;
use super::config::CaskDirs;
use super::directives::{self, ScriptArguments};
use super::perms::{self, Sudo, Tool};
use super::steps::{self, Phase, StepContext};

pub use super::directives::{ORDERED_DIRECTIVES, ordered_directives, trash_paths};

#[derive(Debug, Clone, Copy, Default)]
pub struct ArtifactOptions {
    pub force: bool,
    pub adopt: bool,
    pub verbose: bool,
    pub dry_run: bool,
    pub skip_binaries: bool,
}

/// How an install or uninstall phase relates to the other version of the cask
/// in the same run. The default is a plain install or uninstall.
#[derive(Debug, Default)]
pub struct Transition {
    pub upgrade: bool,
    pub reinstall: bool,
    /// `clear:`: an artifact that is already gone is not an error.
    pub skip_missing: bool,
    /// The moved artifacts of the other version, as `(kind, target)`: the
    /// `successor:` of an uninstall, the `predecessor:` of an install.
    pub counterpart: Option<Vec<(String, PathBuf)>>,
    /// `quit: false`: leave running applications alone.
    pub no_quit: bool,
    /// `#bundle_ids_to_reopen`: what an upgrade quit.
    pub reopen: RefCell<Vec<String>>,
}

impl Transition {
    /// `Moved#matching_artifact?`.
    fn matches(&self, kind: &str, target: &Path) -> bool {
        self.counterpart
            .iter()
            .flatten()
            .any(|(k, t)| k == kind && t == target)
    }
}

/// `(kind, target)` of every moved artifact in `specs`.
pub fn moved_targets(
    cfg: &Config,
    dirs: &CaskDirs,
    ctx: &CaskContext,
    specs: &[ArtifactSpec],
) -> Vec<(String, PathBuf)> {
    specs
        .iter()
        .filter(|s| MOVED_KINDS.contains(&s.kind.as_str()))
        .filter_map(|s| Some((s.kind.clone(), artifact_target(cfg, dirs, ctx, s).ok()?)))
        .collect()
}

/// One artifact stanza, normalised.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactSpec {
    pub kind: String,
    pub args: Vec<Value>,
}

/// Identity of the cask an artifact belongs to.
#[derive(Debug, Clone)]
pub struct CaskContext {
    pub token: String,
    pub name: String,
    pub version: String,
    pub staged_path: PathBuf,
    pub caskroom_path: PathBuf,
    /// `url only_path:`: the subdirectory of the staged container holding the artifacts.
    pub only_path: Option<String>,
    pub auto_updates: bool,
    /// `Cask#temp`: created by the first install step that runs, and removed
    /// by the [`CaskTemp`] that handed it out.
    pub temp: PathBuf,
}

/// `Cask#temp` and `#cleanup_temp`: a temporary directory the two versions of
/// an upgrade share. Install steps park the user's files in it, so a run that
/// fails keeps it.
pub struct CaskTemp {
    path: PathBuf,
    completed: bool,
}

impl CaskTemp {
    pub fn new(cfg: &Config, token: &str) -> CaskTemp {
        CaskTemp {
            path: temp_path(cfg, token),
            completed: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for CaskTemp {
    fn drop(&mut self) {
        // An empty one has nothing worth keeping.
        if std::fs::remove_dir(&self.path).is_ok() || !self.path.exists() {
            return;
        }
        if self.completed {
            let _ = std::fs::remove_dir_all(&self.path);
        } else {
            output::opoo(&format!(
                "Temporary files retained at:\n{}",
                self.path.display()
            ));
        }
    }
}

pub(super) fn temp_path(cfg: &Config, token: &str) -> PathBuf {
    cfg.temp
        .join(format!("cask-{token}-{}", uuid::Uuid::new_v4().simple()))
}

impl CaskContext {
    pub fn from_entry(cfg: &Config, cask: &CaskEntry) -> CaskContext {
        let version = cask.version.clone().unwrap_or_else(|| "latest".to_string());
        CaskContext {
            token: cask.token.clone(),
            name: cask.display_name().to_string(),
            caskroom_path: super::caskroom_path(cfg, &cask.token),
            staged_path: super::staged_path(cfg, &cask.token, &version),
            version,
            only_path: super::download::UrlKwargs::from_value(cask.url_kwargs.as_ref()).only_path,
            auto_updates: cask.auto_updates,
            temp: temp_path(cfg, &cask.token),
        }
    }

    /// `Relocated#source`'s base: the staged path, plus `only_path`.
    fn source_base(&self) -> PathBuf {
        match &self.only_path {
            Some(only) if !only.is_empty() => self.staged_path.join(only),
            _ => self.staged_path.clone(),
        }
    }
}

// --------------------------------------------------------------- kinds

/// Artifacts moved into a configured directory (`Cask::Artifact::Moved`).
pub const MOVED_KINDS: &[&str] = &[
    "app",
    "app_image",
    "appimage",
    "suite",
    "artifact",
    "colorpicker",
    "prefpane",
    "qlplugin",
    "mdimporter",
    "dictionary",
    "font",
    "service",
    "input_method",
    "internet_plugin",
    "keyboard_layout",
    "audio_unit_plugin",
    "vst_plugin",
    "vst3_plugin",
    "screen_saver",
];

/// Artifacts symlinked into the prefix (`Cask::Artifact::Symlinked`).
pub const SYMLINKED_KINDS: &[&str] = &[
    "binary",
    "command_wrapper",
    "manpage",
    "bash_completion",
    "zsh_completion",
    "fish_completion",
    "pwsh_completion",
];

/// Declarative install-step artifacts.
pub const STEP_KINDS: &[&str] = &[
    "preflight_steps",
    "postflight_steps",
    "uninstall_preflight_steps",
    "uninstall_postflight_steps",
];

/// `AbstractArtifact#sort_order`: artifacts run in this order, ties keeping
/// their declaration order.
pub fn sort_index(kind: &str) -> u32 {
    match kind {
        "preflight_steps" => 0,
        "uninstall_preflight_steps" => 1,
        "preflight" => 2,
        "uninstall" => 3,
        "generated_script" => 4,
        "installer" => 5,
        "pkg" => 6,
        k if MOVED_KINDS.contains(&k) => 7,
        "binary" | "command_wrapper" => 8,
        "manpage" => 9,
        "bash_completion" | "fish_completion" | "pwsh_completion" | "zsh_completion" => 10,
        "generate_completions_from_executable" => 11,
        "postflight_steps" => 12,
        "uninstall_postflight_steps" => 13,
        "postflight" => 14,
        "zap" => 15,
        _ => 16,
    }
}

/// `AbstractArtifact.english_name`, used in Homebrew's messages.
pub fn english_name(kind: &str) -> String {
    match kind {
        "app" => "App".into(),
        "suite" => "App Suite".into(),
        "artifact" => "Generic Artifact".into(),
        "qlplugin" => "Quick Look Plugin".into(),
        "mdimporter" => "Spotlight metadata importer".into(),
        "prefpane" => "Preference Pane".into(),
        "vst_plugin" => "VST Plugin".into(),
        "vst3_plugin" => "VST3 Plugin".into(),
        "app_image" | "appimage" => "App Image".into(),
        "generate_completions_from_executable" => "Generated Completion".into(),
        other => other
            .split('_')
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// `AbstractArtifact.english_article`.
fn english_article(name: &str) -> &'static str {
    if name.starts_with(['a', 'e', 'i', 'o', 'u', 'A', 'E', 'I', 'O', 'U']) {
        "an"
    } else {
        "a"
    }
}

/// Whether the kind runs during uninstall (and so belongs in the receipt's
/// `uninstall_artifacts`).
pub fn has_uninstall_phase(kind: &str) -> bool {
    MOVED_KINDS.contains(&kind)
        || SYMLINKED_KINDS.contains(&kind)
        || STEP_KINDS.contains(&kind)
        || matches!(
            kind,
            "uninstall" | "zap" | "generate_completions_from_executable"
        )
}

// --------------------------------------------------- spec construction

/// Expand `$APPDIR`, `$HOMEBREW_PREFIX`, `$HOMEBREW_CELLAR` and `/$HOME` and
/// drop Ruby symbol colons from hash keys (`CaskStruct#deep_remove_placeholders`).
pub fn normalise_value(cfg: &Config, dirs: &CaskDirs, value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(
            cfg.expand_placeholders(s)
                .replace("$APPDIR", &dirs.appdir.to_string_lossy()),
        ),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| normalise_value(cfg, dirs, v))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (sym(k).to_string(), normalise_value(cfg, dirs, v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `[":app", ["Demo.app", {..}]]` carries its arguments in one nested array
/// (Ruby splats them into `Artifact.from_args`); a hash payload such as
/// `[":uninstall", {..}]` is a single argument.
///
/// The API also serializes the keyword arguments as a third element, next to
/// the positional array: `[":app", ["Thorium.app"], {":target": "..."}]` and
/// `[":generate_completions_from_executable", ["op", "completion"], {..}]`.
/// Those trailing hashes belong in the same flat argument list, which is the
/// shape `arg_str` and `target_option` read and the v2 JSON prints.
pub fn spread(args: &[Value]) -> Vec<Value> {
    match args {
        [Value::Array(items), rest @ ..] => {
            let mut out = items.clone();
            out.extend_from_slice(rest);
            out
        }
        other => other.to_vec(),
    }
}

/// Artifacts of an API cask entry, in Homebrew's run order.
pub fn artifact_specs(cfg: &Config, dirs: &CaskDirs, cask: &CaskEntry) -> Vec<ArtifactSpec> {
    let mut specs: Vec<ArtifactSpec> = cask
        .artifacts()
        .into_iter()
        .map(|a| ArtifactSpec {
            kind: a.kind,
            args: spread(&a.args)
                .iter()
                .map(|v| normalise_value(cfg, dirs, v))
                .collect(),
        })
        .collect();
    specs.sort_by_key(|s| sort_index(&s.kind));
    specs
}

/// Artifacts recovered from a receipt's `uninstall_artifacts` list
/// (`[{"app": ["Demo.app"]}, ...]`), in Homebrew's run order.
pub fn artifact_specs_from_receipt(
    cfg: &Config,
    dirs: &CaskDirs,
    list: &[Value],
) -> Vec<ArtifactSpec> {
    let mut specs: Vec<ArtifactSpec> = list
        .iter()
        .filter_map(Value::as_object)
        .flat_map(|entry| {
            entry
                .iter()
                .filter(|(key, _)| sym(key) != "target")
                .map(|(key, value)| ArtifactSpec {
                    kind: sym(key).to_string(),
                    args: match normalise_value(cfg, dirs, value) {
                        Value::Array(items) => items,
                        Value::Null => vec![],
                        other => vec![other],
                    },
                })
                .collect::<Vec<_>>()
        })
        .collect();
    specs.sort_by_key(|s| sort_index(&s.kind));
    specs
}

/// `Cask#artifacts_list(uninstall_only: true)`: what the receipt records.
pub fn specs_to_json(specs: &[ArtifactSpec]) -> Vec<Value> {
    specs
        .iter()
        .filter(|s| has_uninstall_phase(&s.kind))
        .map(|s| Value::Object(stanza_json(s)))
        .collect()
}

fn stanza_json(spec: &ArtifactSpec) -> Map<String, Value> {
    let mut args: Vec<Value> = spec
        .args
        .iter()
        .filter(|v| !is_blank(v))
        .map(|arg| match (spec.kind.as_str(), arg) {
            ("generate_completions_from_executable", Value::Object(options)) => {
                completion_options_json(options)
            }
            ("uninstall" | "zap", Value::Object(directives)) => Value::Object(
                directives
                    .iter()
                    .map(|(key, value)| match key.as_str() {
                        "on_upgrade" => (key.clone(), without_symbols(value)),
                        _ => (key.clone(), value.clone()),
                    })
                    .collect(),
            ),
            _ => arg.clone(),
        })
        .collect();
    if spec.kind == "generate_completions_from_executable" && !args.iter().any(Value::is_object) {
        args.push(completion_options_json(&Map::new()));
    }
    Map::from_iter([(spec.kind.clone(), Value::Array(args))])
}

/// A Ruby symbol, or a list of them, as `JSON.generate` writes it.
fn without_symbols(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(sym(s).to_string()),
        Value::Array(items) => items.iter().map(without_symbols).collect(),
        other => other.clone(),
    }
}

/// `Artifact::GeneratedCompletion#to_args` keeps every option, given or not,
/// with the shells it resolved.
fn completion_options_json(options: &Map<String, Value>) -> Value {
    let given = |key: &str| options.get(key).map_or(Value::Null, without_symbols);
    let format = given("shell_parameter_format");
    let shells = match given("shells") {
        Value::Null => default_completion_shells(format.as_str()).into(),
        shells => shells,
    };
    serde_json::json!({
        "base_name": given("base_name"),
        "shell_parameter_format": format,
        "shells": shells,
    })
}

/// One entry of `Cask#artifacts_list`, with the resolved target that list
/// gives every relocated artifact.
pub(super) fn spec_json(
    cfg: &Config,
    dirs: &CaskDirs,
    ctx: &CaskContext,
    spec: &ArtifactSpec,
) -> Value {
    let mut map = stanza_json(spec);
    let kind = spec.kind.as_str();
    if (MOVED_KINDS.contains(&kind) || SYMLINKED_KINDS.contains(&kind))
        && let Ok(target) = artifact_target(cfg, dirs, ctx, spec)
    {
        map.insert(
            "target".into(),
            Value::String(target.to_string_lossy().into_owned()),
        );
    }
    Value::Object(map)
}

/// `Object#blank?` for the values `compact_blank` drops.
fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::Bool(b) => !b,
        _ => false,
    }
}

// -------------------------------------------------- source and target

/// Positional string argument `index` of an artifact.
fn arg_str(spec: &ArtifactSpec, index: usize) -> Option<&str> {
    spec.args.get(index).and_then(Value::as_str)
}

/// The `{target: ..}` option hash of a relocated artifact.
fn target_option(spec: &ArtifactSpec) -> Option<&str> {
    spec.args
        .iter()
        .filter_map(Value::as_object)
        .find_map(|m| m.get("target"))
        .and_then(Value::as_str)
}

/// `Relocated#source`.
fn artifact_source(ctx: &CaskContext, spec: &ArtifactSpec) -> Result<PathBuf> {
    let source = arg_str(spec, 0).ok_or_else(|| {
        Error::user(format!(
            "No source provided for {}.",
            english_name(&spec.kind)
        ))
    })?;
    let base = ctx.source_base();
    // `CommandWrapper` links the script it writes, not a file of the download.
    Ok(if spec.kind == "command_wrapper" {
        base.join(".homebrew-command-wrappers").join(source)
    } else {
        base.join(source)
    })
}

/// `Relocated#resolve_target` and the per-kind overrides of `manpage` and the
/// shell completions.
fn artifact_target(
    cfg: &Config,
    dirs: &CaskDirs,
    ctx: &CaskContext,
    spec: &ArtifactSpec,
) -> Result<PathBuf> {
    let source = artifact_source(ctx, spec)?;
    let basename = source
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let target = target_option(spec)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or(basename);

    match spec.kind.as_str() {
        "manpage" => {
            let source_name = arg_str(spec, 0).unwrap_or_default();
            let section = manpage_section(source_name).ok_or_else(|| {
                Error::user(format!("'{source_name}' is not a valid man page name"))
            })?;
            Ok(dirs.manpagedir.join(format!("man{section}")).join(target))
        }
        "bash_completion" => Ok(dirs.bash_completion.join(strip_extension(&target))),
        "zsh_completion" => Ok(dirs.zsh_completion.join(if target.starts_with('_') {
            target.clone()
        } else {
            format!("_{}", strip_extension(&target))
        })),
        "fish_completion" => Ok(dirs.fish_completion.join(if target.ends_with(".fish") {
            target.clone()
        } else {
            format!("{}.fish", strip_extension(&target))
        })),
        "pwsh_completion" => Ok(dirs.pwsh_completion.join(pwsh_name(&target))),
        _ => {
            let path = PathBuf::from(&target);
            if path.is_absolute() {
                return Ok(path);
            }
            if target == "~" || target.starts_with("~/") {
                return Ok(super::config::expand_path(cfg, &target));
            }
            match dirs.dir_for_kind(&spec.kind) {
                Some(base) => Ok(base.join(path)),
                // `artifact` has no default directory and keeps a relative target.
                None => Ok(path),
            }
        }
    }
}

/// `Manpage.from_args`: the section from a `.1`/`.5`/`.n`/`.l` suffix.
pub fn manpage_section(source: &str) -> Option<char> {
    let trimmed = source.strip_suffix(".gz").unwrap_or(source);
    let last = trimmed.rsplit('.').next()?;
    let mut chars = last.chars();
    let section = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    matches!(section, '1'..='8' | 'n' | 'l').then_some(section)
}

/// `PwshCompletion#resolve_target`.
fn pwsh_name(target: &str) -> String {
    if target.starts_with('_') && target.ends_with(".ps1") {
        target.to_string()
    } else {
        format!("_{}.ps1", strip_extension(target))
    }
}

fn strip_extension(name: &str) -> String {
    match name.rfind('.') {
        Some(0) | None => name.to_string(),
        Some(idx) => name[..idx].to_string(),
    }
}

/// `Relocated#printable_target`: `$HOME` shortened back to `~`.
pub(super) fn printable(cfg: &Config, path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    let home = cfg.home.to_string_lossy();
    if text == home.as_ref() {
        return "~".to_string();
    }
    match text.strip_prefix(&format!("{home}/")) {
        Some(rest) => format!("~/{rest}"),
        None => text,
    }
}

// ------------------------------------------------------------ install

/// Install the artifacts of an API cask entry.
pub fn install_artifacts(
    cfg: &Config,
    dirs: &CaskDirs,
    cask: &CaskEntry,
    staged: &Path,
    opts: ArtifactOptions,
) -> Result<()> {
    let mut ctx = CaskContext::from_entry(cfg, cask);
    ctx.staged_path = staged.to_path_buf();
    install_specs(cfg, dirs, &artifact_specs(cfg, dirs, cask), &ctx, opts)
}

/// `Cask::Installer#install_artifacts`: `--no-binaries` installs no
/// `Artifact::Binary`, and `command_wrapper` subclasses it.
///
/// An artifact the options skip is never installed, so it is neither recorded
/// in the receipt nor reversed by an uninstall.
pub fn skipped_by_options(spec: &ArtifactSpec, opts: ArtifactOptions) -> bool {
    opts.skip_binaries && matches!(spec.kind.as_str(), "binary" | "command_wrapper")
}

/// Install `specs` in order, reverting the ones already installed on failure
/// (`Cask::Installer#install_artifacts`).
pub fn install_specs(
    cfg: &Config,
    dirs: &CaskDirs,
    specs: &[ArtifactSpec],
    ctx: &CaskContext,
    opts: ArtifactOptions,
) -> Result<()> {
    install_specs_with(cfg, dirs, specs, ctx, opts, &Transition::default(), |_| {
        Ok(())
    })
}

/// `install_specs` as one version of a cask replaces another. `record` writes
/// the install records: it gets the targets that were adopted rather than
/// moved, and when it fails the artifacts are taken back out as well.
pub fn install_specs_with(
    cfg: &Config,
    dirs: &CaskDirs,
    specs: &[ArtifactSpec],
    ctx: &CaskContext,
    opts: ArtifactOptions,
    transition: &Transition,
    record: impl FnOnce(&[PathBuf]) -> Result<()>,
) -> Result<()> {
    let mut installed: Vec<&ArtifactSpec> = Vec::new();
    let mut adopted: Vec<PathBuf> = Vec::new();
    let outcome = specs
        .iter()
        // `respond_to?(:install_phase)`: an `uninstall` stanza is not
        // installed, so a failed install does not dispatch it either.
        .filter(|spec| has_install_phase(&spec.kind) && !skipped_by_options(spec, opts))
        .try_for_each(|spec| {
            if install_one(cfg, dirs, spec, ctx, opts, transition)? {
                // The artifact was here before this install and stays.
                adopted.push(artifact_target(cfg, dirs, ctx, spec)?);
            } else {
                installed.push(spec);
            }
            Ok(())
        })
        .and_then(|()| record(&adopted));
    if let Err(error) = outcome {
        let revert = Transition {
            skip_missing: true,
            ..Transition::default()
        };
        for done in installed.iter().rev() {
            if let Err(error) = uninstall_one(cfg, dirs, done, ctx, opts, &revert) {
                output::opoo(&format!(
                    "Reversing the artifacts of {} after a failed install also failed: {error}",
                    ctx.token
                ));
            }
        }
        return Err(error);
    }
    Ok(())
}

/// Whether the artifact class responds to `install_phase`.
pub(super) fn has_install_phase(kind: &str) -> bool {
    !matches!(
        kind,
        "uninstall"
            | "zap"
            | "uninstall_preflight_steps"
            | "uninstall_postflight_steps"
            | "stage_only"
            | "preflight"
            | "postflight"
    )
}

/// Run one artifact's `install_phase`; true when an existing artifact was
/// adopted instead of being moved into place.
fn install_one(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
    opts: ArtifactOptions,
    transition: &Transition,
) -> Result<bool> {
    let kind = spec.kind.as_str();
    if MOVED_KINDS.contains(&kind) {
        let adopted = move_artifact(cfg, dirs, spec, ctx, opts, transition)?;
        after_move(cfg, dirs, spec, ctx)?;
        return Ok(adopted);
    }
    if kind == "command_wrapper" && !opts.dry_run {
        write_command_wrapper(spec, ctx)?;
    }
    if SYMLINKED_KINDS.contains(&kind) {
        return link_artifact(cfg, dirs, spec, ctx, opts).map(|()| false);
    }
    match kind {
        "pkg" => run_pkg(spec, ctx, opts),
        "installer" => run_installer(cfg, spec, ctx, opts),
        "generated_script" => write_generated_script(spec, ctx),
        "preflight_steps" | "postflight_steps" => {
            run_steps(cfg, dirs, spec, ctx, Phase::Install, transition)
        }
        "generate_completions_from_executable" => generate_completions(cfg, dirs, spec, ctx),
        other => Err(Error::user(format!(
            "Cask artifact '{other}' is not supported by fastbrew."
        ))),
    }
    .map(|()| false)
}

// ------------------------------------------------------- moved (app, font, ..)

/// `Moved#move`; true when the existing artifact was adopted.
fn move_artifact(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
    opts: ArtifactOptions,
    transition: &Transition,
) -> Result<bool> {
    let name = english_name(&spec.kind);
    let source = artifact_source(ctx, spec)?;
    let target = artifact_target(cfg, dirs, ctx, spec)?;

    if !source.exists() {
        return Err(Error::user(format!(
            "It seems the {name} source '{}' is not there.",
            source.display()
        )));
    }

    if path_occupied(&target) {
        if is_empty_dir(&target) && transition.matches(&spec.kind, &target) {
            // The directory the predecessor left behind; it is filled again
            // below unless a file takes its place.
            if !source.is_dir() {
                perms::remove(&target)?;
            }
        } else if opts.adopt {
            output::ohai(&format!(
                "Adopting existing {name} at '{}'",
                target.display()
            ));
            if !ctx.auto_updates && !same_bundle(&source, &target)? {
                return Err(Error::user(format!(
                    "It seems the existing {name} is different from the one being installed."
                )));
            }
            super::unpack::remove_path(&source)?;
            post_move(&source, &target)?;
            return Ok(true);
        } else {
            let message = format!(
                "It seems there is already {} {name} at '{}'",
                english_article(&name),
                target.display()
            );
            if !opts.force {
                return Err(Error::user(format!("{message}.")));
            }
            output::opoo(&format!("{message}; overwriting."));
            delete_target(cfg, &spec.kind, &target, transition)?;
        }
    }

    output::ohai(&format!(
        "Moving {name} '{}' to '{}'",
        source.file_name().unwrap_or_default().to_string_lossy(),
        target.display()
    ));
    let parent = target.parent().unwrap_or(Path::new("/"));
    perms::mkpath(parent)?;
    if target.is_dir() && perms::app_management_granted(&target)? {
        fill_directory(&source, &target)?;
    } else if perms::is_writable(parent) {
        super::unpack::move_path(&source, &target)?;
    } else {
        copy_tool(false)
            .args([&source, &target])
            .sudo(Sudo::IfNeeded)
            .run()?;
        super::unpack::remove_path(&source)?;
    }
    post_move(&source, &target)?;
    Ok(false)
}

fn is_empty_dir(path: &Path) -> bool {
    path.is_dir() && std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

/// Move the contents of `source` into the directory the predecessor left at
/// `target`. Keeping that directory is what keeps the Dock position and the
/// permissions macOS granted the app.
fn fill_directory(source: &Path, target: &Path) -> Result<()> {
    let children: Vec<PathBuf> = std::fs::read_dir(source)?
        .flatten()
        .map(|e| e.path())
        .collect();
    if perms::is_writable(target) {
        for child in &children {
            super::unpack::move_path(child, &target.join(child.file_name().unwrap_or_default()))?;
        }
    } else {
        copy_tool(false)
            .args(&children)
            .args([target])
            .sudo(Sudo::IfNeeded)
            .run()?;
    }
    copy_xattrs(source, target);
    super::unpack::remove_path(source)
}

/// `Quarantine.copy_xattrs`. An attribute the system reserves for itself
/// (`com.apple.provenance`) cannot be written and is left as it is.
fn copy_xattrs(source: &Path, target: &Path) {
    for name in xattr::list(source).into_iter().flatten() {
        if let Ok(Some(value)) = xattr::get(source, &name) {
            let _ = xattr::set(target, &name, &value);
        }
    }
}

/// `/bin/cp -pR`, cloning when asked to.
fn copy_tool(clone: bool) -> Tool {
    let tool = Tool::new("/bin/cp");
    if clone { tool.args(["-c"]) } else { tool }.args(["-pR"])
}

/// `Moved#post_move`: leave a symlink where the artifact was staged.
fn post_move(source: &Path, target: &Path) -> Result<()> {
    if let Some(parent) = source.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(source);
    std::os::unix::fs::symlink(target, source)?;
    add_altname_metadata(target, source);
    Ok(())
}

/// What the `install_phase` of an app, a Quick Look plugin, a Spotlight
/// importer and a keyboard layout do after the move.
fn after_move(cfg: &Config, dirs: &CaskDirs, spec: &ArtifactSpec, ctx: &CaskContext) -> Result<()> {
    match spec.kind.as_str() {
        "app" => fix_app_permissions(cfg, &artifact_target(cfg, dirs, ctx, spec)?),
        "mdimporter" if directives::automation_allowed() => {
            let target = artifact_target(cfg, dirs, ctx, spec)?;
            Tool::new("/usr/bin/mdimport")
                .args(["-r"])
                .args([&target])
                .run()
                .map(drop)
        }
        kind => refresh_caches(kind),
    }
}

/// `Qlplugin#reload_quicklook` and `KeyboardLayout#delete_keyboard_layout_cache`,
/// which run after an install and after an uninstall.
fn refresh_caches(kind: &str) -> Result<()> {
    if !directives::automation_allowed() {
        return Ok(());
    }
    match kind {
        "qlplugin" => Tool::new("/usr/bin/qlmanage").args(["-r"]).run().map(drop),
        "keyboard_layout" => Tool::new("/bin/rm")
            .args([
                "-f",
                "--",
                "/System/Library/Caches/com.apple.IntlDataCache.le*",
            ])
            .root()
            .run()
            .map(drop),
        _ => Ok(()),
    }
}

/// `App#install_phase`: nobody else may write to the app, and one in a system
/// directory such as `/Applications` is readable by, and in the group of, the
/// other administrators.
fn fix_app_permissions(cfg: &Config, target: &Path) -> Result<()> {
    let system_dir = in_system_dir(cfg, target);
    Tool::new("/bin/chmod")
        .args(["-R", if system_dir { "a+rX,go-w" } else { "go-w" }])
        .args([target])
        .sudo(Sudo::IfNeeded)
        .run()?;
    let chgrp = Tool::new("/usr/bin/chgrp")
        .args(["-hR", &super::expected_group()])
        .args([target]);
    if system_dir {
        chgrp.sudo(Sudo::IfNeeded).run()?;
    } else {
        // Best effort: a personal app directory may be on any file system.
        let _ = chgrp.quiet().output();
    }
    Ok(())
}

/// Whether `target` is in a directory that belongs to macOS, looking no
/// further up than the home directory.
fn in_system_dir(cfg: &Config, target: &Path) -> bool {
    target
        .ancestors()
        .take_while(|p| *p != cfg.home && (*p != Path::new("/") || Some(*p) == target.parent()))
        .any(super::macos::system_dir)
}

/// `Relocated#add_altname_metadata`: make the artifact searchable under the
/// name it had inside the container.
fn add_altname_metadata(file: &Path, source: &Path) {
    let altname = source.file_name().unwrap_or_default().to_string_lossy();
    add_altname(file, &altname);
}

fn add_altname(file: &Path, altname: &str) {
    const ALT_NAME_ATTRIBUTE: &str = "com.apple.metadata:kMDItemAlternateNames";
    let basename = file.file_name().unwrap_or_default().to_string_lossy();
    if altname.eq_ignore_ascii_case(basename.as_ref()) {
        return;
    }
    let existing = xattr::get(file, ALT_NAME_ATTRIBUTE)
        .ok()
        .flatten()
        .map(|v| String::from_utf8_lossy(&v).into_owned())
        .unwrap_or_default();
    let inner = existing
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(&existing)
        .to_string();
    let mut value = inner;
    if !value.is_empty() {
        value.push_str(", ");
    }
    value.push_str(&format!("\"{altname}\""));
    let _ = xattr::set(file, ALT_NAME_ATTRIBUTE, format!("({value})").as_bytes());
}

/// `--adopt`: compare `CFBundleShortVersionString`/`CFBundleVersion`, falling
/// back to a recursive diff.
fn same_bundle(source: &Path, target: &Path) -> Result<bool> {
    let versions = BundleVersion::of_app(source).zip(BundleVersion::of_app(target));
    if let Some((ours, theirs)) = versions {
        for (kind, ours, theirs) in [
            ("short version", ours.short, theirs.short),
            ("version", ours.long, theirs.long),
        ] {
            if ours != theirs {
                output::onoe(&format!(
                    "The bundle {kind} of {} is {} but is {} for {}!",
                    source.display(),
                    ours.unwrap_or_default(),
                    theirs.unwrap_or_default(),
                    target.display()
                ));
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let status = Command::new("/usr/bin/diff")
        .arg("--recursive")
        .arg("--brief")
        .arg(source)
        .arg(target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(status.success())
}

/// `Moved#move_back`: restore the artifact into the staged directory, then
/// delete the target. The copy is complete before anything is deleted, and a
/// deletion that fails halfway is filled up again from it.
fn move_back(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
    opts: ArtifactOptions,
    transition: &Transition,
) -> Result<()> {
    let name = english_name(&spec.kind);
    let source = artifact_source(ctx, spec)?;
    let target = artifact_target(cfg, dirs, ctx, spec)?;
    let parent = source.parent().unwrap_or(Path::new("/")).to_path_buf();

    // The symlink the install left in the staged directory.
    let linked = std::fs::read_link(&source).is_ok_and(|link| parent.join(link) == target);

    if !linked && path_occupied(&source) {
        let message = format!(
            "It seems there is already {} {name} at '{}'",
            english_article(&name),
            source.display()
        );
        if !opts.force && !opts.adopt {
            return Err(Error::user(format!("{message}.")));
        }
        output::opoo(&format!("{message}; overwriting."));
        delete_target(cfg, &spec.kind, &source, transition)?;
    }

    if !target.exists() {
        if linked {
            std::fs::remove_file(&source)?;
        }
        if transition.skip_missing || opts.force {
            return Ok(());
        }
        return Err(Error::user(format!(
            "It seems the {name} source '{}' is not there.",
            target.display()
        )));
    }

    output::ohai(&format!(
        "Backing up {name} '{}' to '{}'",
        target.file_name().unwrap_or_default().to_string_lossy(),
        source.display()
    ));
    std::fs::create_dir_all(&parent)?;
    // `Dir.mktmpdir`: removed by hand, because the directory itself becomes
    // the restored artifact.
    let backup_dir = tempfile::Builder::new()
        .prefix(".homebrew-backup-")
        .tempdir_in(&parent)?
        .keep();
    let is_dir = target.is_dir() && !target.is_symlink();
    let backup = if is_dir {
        backup_dir.clone()
    } else {
        backup_dir.join(target.file_name().unwrap_or_default())
    };
    let clone = clones(&target, &parent);
    let copy = |tool: Tool, from: &Path, to: &Path| {
        // `dir/.` copies the contents into the directory that is there.
        let from = if is_dir {
            from.join(".")
        } else {
            from.to_path_buf()
        };
        tool.args([from.as_path(), to])
            .sudo(Sudo::IfNeeded)
            .run()
            .map(drop)
    };

    let mut copied = false;
    let outcome = (|| -> Result<()> {
        copy(copy_tool(clone), &target, &backup)?;
        copied = true;
        delete_target(cfg, &spec.kind, &target, transition)?;
        if linked {
            std::fs::remove_file(&source)?;
        }
        std::fs::rename(&backup, &source)?;
        Ok(())
    })();
    let Err(error) = outcome else {
        if backup != backup_dir {
            let _ = std::fs::remove_dir(&backup_dir);
        }
        return Ok(());
    };
    let rollback = (|| -> Result<()> {
        if copied && !target.is_symlink() {
            if is_dir {
                std::fs::create_dir_all(&target)?;
            }
            copy(copy_tool(clone).args(["-n"]), &backup, &target)?;
        }
        if linked && !path_occupied(&source) {
            std::os::unix::fs::symlink(&target, &source)?;
        }
        perms::remove(&backup_dir)
    })();
    if let Err(rollback) = rollback {
        output::opoo(&format!(
            "Could not roll back the backup at '{}': {rollback}",
            backup.display()
        ));
    }
    Err(error)
}

/// `backup_copy_args`: clone on Sonoma and later when both ends are on one
/// file system.
fn clones(target: &Path, destination: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let device = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    crate::platform::Host::detect()
        .macos
        .is_some_and(|v| v.major >= 14)
        && device(target).is_some()
        && device(target) == device(destination)
}

/// `Moved#delete`. When the other version of the cask puts the same artifact
/// at the same place, only the contents go: the directory is reused.
fn delete_target(cfg: &Config, kind: &str, target: &Path, transition: &Transition) -> Result<()> {
    output::ohai(&format!(
        "Removing {} '{}'",
        english_name(kind),
        target.display()
    ));
    if super::macos::undeletable(cfg, target) {
        return Err(Error::user(format!(
            "Cannot remove {}: it is a standard macOS path or its parent directory is not writable.",
            target.display()
        )));
    }
    let removed = (|| -> Result<()> {
        if target.is_dir()
            && transition.matches(kind, target)
            && perms::app_management_granted(target)?
        {
            for child in std::fs::read_dir(target)?.flatten() {
                perms::remove(&child.path())?;
            }
            return Ok(());
        }
        perms::remove(target)
    })();
    let Err(error) = removed else {
        return Ok(());
    };
    let text = error.to_string();
    let ventura = crate::platform::Host::detect()
        .macos
        .is_some_and(|v| v.major >= 13);
    if kind == "app"
        && ventura
        && (text.contains("Operation not permitted") || text.contains("Permission denied"))
    {
        perms::check_app_management(target, "remove")?;
    }
    Err(error)
}

/// `Utils.path_occupied?`.
fn path_occupied(path: &Path) -> bool {
    path.exists() || path.is_symlink()
}

// ------------------------------------------------- symlinked (binary, manpage, ..)

/// `Symlinked#link`.
fn link_artifact(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
    opts: ArtifactOptions,
) -> Result<()> {
    let name = english_name(&spec.kind);
    let source = artifact_source(ctx, spec)?;
    let target = artifact_target(cfg, dirs, ctx, spec)?;

    if !opts.dry_run && !source.exists() {
        return Err(Error::user(format!(
            "It seems the symlink source '{}' is not there.",
            source.display()
        )));
    }

    // `Symlinked#link_action`. A link that leads nowhere is replaced.
    if target.exists() {
        let ours = target_links_to_source(&target, &source);
        let message = format!(
            "It seems there is already {} {name} at '{}'",
            english_article(&name),
            target.display()
        );
        if (opts.force || opts.adopt)
            && target.is_symlink()
            && (ours || target_links_into_caskroom(&target, ctx))
        {
            if !opts.dry_run {
                output::opoo(&format!("{message}; overwriting."));
                perms::remove(&target)?;
            }
        } else if ours {
            if !opts.dry_run {
                output::ohai(&format!(
                    "{name} '{}' is already linked to '{}'",
                    source.file_name().unwrap_or_default().to_string_lossy(),
                    target.display()
                ));
            }
            return finish_link(spec, &source, opts);
        } else if let Some(formula) = conflicting_formula(cfg, &target) {
            output::opoo(&format!("{message} from formula {formula}; skipping link."));
            return finish_link(spec, &source, opts);
        } else {
            // Not even `--force` deletes a file this cask does not own.
            return Err(Error::user(format!("{message}.")));
        }
    }

    if opts.dry_run {
        println!("{}", target.display());
        return Ok(());
    }

    output::ohai(&format!(
        "Linking {name} '{}' to '{}'",
        source.file_name().unwrap_or_default().to_string_lossy(),
        target.display()
    ));
    perms::mkpath(target.parent().unwrap_or(Path::new("/")))?;
    Tool::new("/bin/ln")
        .args(["-h", "-f", "-s", "--"])
        .args([&source, &target])
        .sudo(Sudo::IfNeeded)
        .run()?;
    add_altname(
        &source,
        &target.file_name().unwrap_or_default().to_string_lossy(),
    );
    finish_link(spec, &source, opts)
}

/// `Binary#link`: make the staged executable executable.
fn finish_link(spec: &ArtifactSpec, source: &Path, opts: ArtifactOptions) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if opts.dry_run || !matches!(spec.kind.as_str(), "binary" | "command_wrapper") {
        return Ok(());
    }
    let Ok(metadata) = std::fs::metadata(source) else {
        return Ok(());
    };
    let mode = metadata.permissions().mode();
    if mode & 0o111 == 0 {
        let _ = std::fs::set_permissions(source, std::fs::Permissions::from_mode(mode | 0o755));
    }
    Ok(())
}

/// `Symlinked#conflicting_formula`: a symlink into the Cellar belongs to a formula.
fn conflicting_formula(cfg: &Config, target: &Path) -> Option<String> {
    if !target.is_symlink() {
        return None;
    }
    let resolved = std::fs::canonicalize(target).ok()?;
    let relative = resolved
        .strip_prefix(std::fs::canonicalize(&cfg.cellar).ok()?)
        .ok()?;
    relative
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
}

/// `Symlinked#target_links_to_source?`: whether the link at `target` is the one
/// this cask's install created. A dangling link still counts, because the
/// source going away is exactly what an uninstall in progress looks like.
fn target_links_to_source(target: &Path, source: &Path) -> bool {
    let Ok(link) = std::fs::read_link(target) else {
        return false;
    };
    if link == source {
        return true;
    }
    match (std::fs::canonicalize(target), std::fs::canonicalize(source)) {
        (Ok(resolved), Ok(source)) => resolved == source,
        _ => false,
    }
}

/// `(source, target)` of the prefix symlinks among `specs` that still lead
/// where the install pointed them. The staged directory need not exist.
pub(super) fn owned_symlinks(
    cfg: &Config,
    dirs: &CaskDirs,
    ctx: &CaskContext,
    specs: &[ArtifactSpec],
) -> Vec<(PathBuf, PathBuf)> {
    specs
        .iter()
        .filter(|s| SYMLINKED_KINDS.contains(&s.kind.as_str()))
        .filter_map(|s| {
            let source = artifact_source(ctx, s).ok()?;
            let target = artifact_target(cfg, dirs, ctx, s).ok()?;
            let link = std::fs::read_link(&target).ok()?;
            (target.parent()?.join(link) == source).then_some((source, target))
        })
        .collect()
}

/// Put the artifacts of a version back after its replacement failed
/// (`Cask::Installer#revert_upgrade`). `whole` is false when the version was
/// not completely taken out: then its installers and steps have not been
/// undone and must not run again.
pub(super) fn reinstate_specs(
    cfg: &Config,
    dirs: &CaskDirs,
    specs: &[ArtifactSpec],
    ctx: &CaskContext,
    opts: ArtifactOptions,
    transition: &Transition,
    whole: bool,
) -> Result<()> {
    for spec in specs {
        let kind = spec.kind.as_str();
        let moved = MOVED_KINDS.contains(&kind);
        if !has_install_phase(kind)
            || skipped_by_options(spec, opts)
            || !(whole || moved || SYMLINKED_KINDS.contains(&kind))
        {
            continue;
        }
        // Still installed: the staged copy is the link that was left behind,
        // and moving that over the artifact would destroy the artifact.
        if moved && still_installed(cfg, dirs, spec, ctx)? {
            continue;
        }
        install_one(cfg, dirs, spec, ctx, opts, transition)?;
    }
    Ok(())
}

fn still_installed(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
) -> Result<bool> {
    let source = artifact_source(ctx, spec)?;
    let target = artifact_target(cfg, dirs, ctx, spec)?;
    Ok(std::fs::read_link(&source).is_ok_and(|link| link == target))
}

/// Every prefix symlink an installed cask still owns, by target path
/// (`Keg#record_cask_symlink`'s table).
pub fn installed_symlinks(cfg: &Config) -> HashMap<PathBuf, String> {
    let mut links = HashMap::new();
    for installed in super::installed_casks(cfg) {
        let dirs = CaskDirs::read_or_resolve(cfg, &installed.config_path(), &[]);
        let ctx = super::install::installed_context(cfg, &installed);
        for spec in super::install::installed_specs(cfg, &dirs, &installed, None) {
            if !SYMLINKED_KINDS.contains(&spec.kind.as_str()) {
                continue;
            }
            let (Ok(source), Ok(target)) = (
                artifact_source(&ctx, &spec),
                artifact_target(cfg, &dirs, &ctx, &spec),
            ) else {
                continue;
            };
            if target_links_to_source(&target, &source) {
                links.insert(target, installed.token.clone());
            }
        }
    }
    links
}

/// `Symlinked#link_action`'s second ownership test: the link resolves into this
/// cask's own Caskroom entry, so an older version's staged path counts too.
fn target_links_into_caskroom(target: &Path, ctx: &CaskContext) -> bool {
    std::fs::canonicalize(target)
        .ok()
        .is_some_and(|resolved| resolved.starts_with(&ctx.caskroom_path))
}

fn unlink_artifact(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
    opts: ArtifactOptions,
) -> Result<()> {
    let target = artifact_target(cfg, dirs, ctx, spec)?;
    if !target.is_symlink() {
        return Ok(());
    }
    if conflicting_formula(cfg, &target).is_some() {
        return Ok(());
    }
    // The link at the target is not necessarily ours: `--no-binaries` never
    // created one, and a target name as generic as `bin/tool` is easy for
    // something else to own. Only a link this cask points at goes.
    let source = artifact_source(ctx, spec)?;
    if !target_links_to_source(&target, &source) && !target_links_into_caskroom(&target, ctx) {
        return Ok(());
    }
    if opts.dry_run {
        println!("{}", target.display());
        return Ok(());
    }
    let name = english_name(&spec.kind);
    output::ohai(&format!("Unlinking {name} '{}'", target.display()));
    perms::remove(&target)
}

/// `CommandWrapper#install_phase`: write the wrapper script that gets linked.
fn write_command_wrapper(spec: &ArtifactSpec, ctx: &CaskContext) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let options = spec
        .args
        .iter()
        .filter_map(Value::as_object)
        .next()
        .cloned()
        .unwrap_or_default();
    let name = arg_str(spec, 0).unwrap_or_default();
    if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
        return Err(Error::user(format!(
            "Cask '{}' definition is invalid: 'command_wrapper' requires a command name without path components",
            ctx.token
        )));
    }
    let source = artifact_source(ctx, spec)?;
    std::fs::create_dir_all(source.parent().unwrap_or(Path::new("/")))?;
    let _ = std::fs::remove_file(&source);

    if let Some(content) = options.get("content").and_then(Value::as_str) {
        // `Binary#link` makes it executable.
        std::fs::write(&source, content)?;
        return Ok(());
    }
    let executable = options
        .get("executable")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::user("'command_wrapper' requires content or executable".to_string())
        })?;
    std::fs::write(&source, env_script(executable, &options))?;
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o555))?;
    Ok(())
}

/// `Pathname#write_env_script`.
fn env_script(executable: &str, options: &Map<String, Value>) -> String {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let args: Vec<String> = match options.get("args") {
        Some(Value::Array(items)) => items.iter().map(text).collect(),
        Some(Value::Null) | None => vec![],
        Some(other) => vec![text(other)],
    };
    let args: Vec<String> = args.iter().map(|a| perms::shell_escape(a)).collect();
    let env: String = options
        .get("env")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(key, value)| format!("{key}=\"{}\" ", text(value)))
        .collect();
    format!(
        "#!/bin/bash\n{env}exec \"{executable}\" {} \"$@\"\n",
        args.join(" ")
    )
}

/// `GeneratedScript#install_phase`.
fn write_generated_script(spec: &ArtifactSpec, ctx: &CaskContext) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let invalid = |reason: &str| {
        Error::user(format!(
            "Cask '{}' definition is invalid: 'generated_script' {reason}",
            ctx.token
        ))
    };
    let path = arg_str(spec, 0).ok_or_else(|| invalid("requires a path"))?;
    let content = spec
        .args
        .iter()
        .filter_map(Value::as_object)
        .find_map(|m| m.get("content"))
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("requires content"))?;
    if path.starts_with('/') || path.split('/').any(|part| part == "..") {
        return Err(invalid("requires a path within the staged cask"));
    }
    let target = ctx.staged_path.join(path);
    // A symlink in the download could lead the script out of the Caskroom.
    if target
        .ancestors()
        .take_while(|p| *p != ctx.staged_path)
        .any(Path::is_symlink)
    {
        return Err(invalid("path contains a symlink"));
    }
    std::fs::create_dir_all(target.parent().unwrap_or(Path::new("/")))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&target)?;
    file.write_all(content.as_bytes())?;
    file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

// ---------------------------------------------------------------- pkg

/// The exact `installer` invocation Homebrew builds for a `pkg` artifact.
///
/// Returns `(program, args)`; the caller prepends `sudo`.
pub fn pkg_command(
    pkg_path: &Path,
    choices_path: Option<&Path>,
    allow_untrusted: bool,
    verbose: bool,
) -> (String, Vec<String>) {
    let mut args = vec![
        "-pkg".to_string(),
        pkg_path.to_string_lossy().into_owned(),
        "-target".to_string(),
        "/".to_string(),
    ];
    if verbose {
        args.push("-verboseR".to_string());
    }
    if allow_untrusted {
        args.push("-allowUntrusted".to_string());
    }
    if let Some(choices) = choices_path {
        args.push("-applyChoiceChangesXML".to_string());
        args.push(choices.to_string_lossy().into_owned());
    }
    ("/usr/sbin/installer".to_string(), args)
}

/// Serialize a `pkg choices:` array as the XML plist `installer` expects.
pub fn choices_xml(choices: &Value) -> Result<String> {
    let value = json_to_plist(choices);
    let mut buffer: Vec<u8> = Vec::new();
    plist::to_writer_xml(&mut buffer, &value)
        .map_err(|e| Error::user(format!("Could not build the pkg choices XML: {e}")))?;
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

fn json_to_plist(value: &Value) -> plist::Value {
    match value {
        Value::Null => plist::Value::String(String::new()),
        Value::Bool(b) => plist::Value::Boolean(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => plist::Value::Integer(i.into()),
            None => plist::Value::Real(n.as_f64().unwrap_or_default()),
        },
        Value::String(s) => plist::Value::String(s.clone()),
        Value::Array(a) => plist::Value::Array(a.iter().map(json_to_plist).collect()),
        Value::Object(o) => {
            let mut dict = plist::Dictionary::new();
            for (k, v) in o {
                dict.insert(sym(k).to_string(), json_to_plist(v));
            }
            plist::Value::Dictionary(dict)
        }
    }
}

fn run_pkg(spec: &ArtifactSpec, ctx: &CaskContext, opts: ArtifactOptions) -> Result<()> {
    let relative =
        arg_str(spec, 0).ok_or_else(|| Error::user("'pkg' stanza requires a path.".to_string()))?;
    let path = ctx.staged_path.join(relative);
    let options = spec
        .args
        .iter()
        .filter_map(Value::as_object)
        .next()
        .cloned()
        .unwrap_or_default();

    output::ohai(&format!(
        "Running installer for {} with `sudo` (which may request your password)...",
        ctx.token
    ));
    if !path.exists() {
        let found: Vec<String> = walkdir::WalkDir::new(&ctx.staged_path)
            .sort_by_file_name()
            .into_iter()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "pkg"))
            .filter_map(|e| Some(e.path().strip_prefix(&ctx.staged_path).ok()?.to_path_buf()))
            .map(|p| format!("'{}'", p.display()))
            .collect();
        let instead = if found.is_empty() {
            String::new()
        } else {
            format!(
                ", found {} instead",
                crate::resolve::to_sentence(&found, "and")
            )
        };
        return Err(Error::user(format!(
            "Could not find PKG source file '{relative}'{instead}."
        )));
    }

    let choices_file = match options.get("choices") {
        Some(choices) if !is_blank(choices) => {
            let mut file = tempfile::Builder::new()
                .prefix("choices")
                .suffix(".xml")
                .tempfile()?;
            std::io::Write::write_all(&mut file, choices_xml(choices)?.as_bytes())?;
            Some(file)
        }
        _ => None,
    };
    let allow_untrusted = options.get("allow_untrusted") == Some(&Value::Bool(true));
    let (program, args) = pkg_command(
        &path,
        choices_file.as_ref().map(|f| f.path()),
        allow_untrusted,
        opts.verbose,
    );
    if opts.dry_run {
        println!("sudo {program} {}", args.join(" "));
        return Ok(());
    }
    let user = perms::current_user();
    Tool::new(program)
        .args(args)
        .env("LOGNAME", &user)
        .env("USER", &user)
        .env("USERNAME", &user)
        .root()
        .show_stdout()
        .run()
        .map(drop)
}

// ---------------------------------------------------------- installer

fn run_installer(
    cfg: &Config,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
    opts: ArtifactOptions,
) -> Result<()> {
    let args = spec
        .args
        .iter()
        .filter_map(Value::as_object)
        .next()
        .cloned()
        .unwrap_or_default();

    if let Some(manual) = args.get("manual").and_then(Value::as_str) {
        println!(
            "Cask {} only provides a manual installer. To run it and complete the installation:\n  open {}",
            ctx.token,
            perms::shell_escape(&ctx.staged_path.join(manual).to_string_lossy())
        );
        return Ok(());
    }

    let script = args
        .get("script")
        .ok_or_else(|| Error::user("'installer' stanza requires an argument.".to_string()))?;
    let script = ScriptArguments::read(script)
        .ok_or_else(|| Error::user("installer missing executable".to_string()))?;

    output::ohai(&format!("Running installer script '{}'", script.executable));
    let path = staged_path_join_executable(cfg, ctx, &script.executable);
    if opts.dry_run {
        println!(
            "{}{} {}",
            if script.sudo { "sudo " } else { "" },
            path.display(),
            script.args.join(" ")
        );
        return Ok(());
    }
    let path_env = format!(
        "{}:{}:{}",
        cfg.prefix.join("bin").display(),
        cfg.prefix.join("sbin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let tool = script.tool(&path).env("PATH", &path_env);
    if script.must_succeed {
        tool.run().map(drop)
    } else {
        tool.output().map(drop)
    }
}

/// `AbstractArtifact#staged_path_join_executable`.
pub(super) fn staged_path_join_executable(cfg: &Config, ctx: &CaskContext, path: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let candidate = if path.starts_with('~') {
        super::config::expand_path(cfg, path)
    } else {
        PathBuf::from(path)
    };
    let absolute = if candidate.is_absolute() {
        candidate.clone()
    } else {
        ctx.staged_path.join(&candidate)
    };
    if absolute.exists() {
        if let Ok(metadata) = std::fs::metadata(&absolute) {
            let mode = metadata.permissions().mode();
            if mode & 0o111 == 0 {
                let _ = std::fs::set_permissions(
                    &absolute,
                    std::fs::Permissions::from_mode(mode | 0o755),
                );
            }
        }
        return absolute;
    }
    candidate
}

// ------------------------------------------------------ declarative steps

fn step_context<'a>(
    cfg: &'a Config,
    dirs: &'a CaskDirs,
    ctx: &CaskContext,
    transition: &Transition,
) -> StepContext<'a> {
    StepContext {
        cfg,
        dirs,
        token: ctx.token.clone(),
        name: ctx.name.clone(),
        version: ctx.version.clone(),
        arch: crate::platform::Host::detect().arch.as_str().to_string(),
        staged_path: ctx.staged_path.clone(),
        caskroom_path: ctx.caskroom_path.clone(),
        temp: ctx.temp.clone(),
        replaced: transition.upgrade || transition.counterpart.is_some(),
    }
}

fn run_steps(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
    phase: Phase,
    transition: &Transition,
) -> Result<()> {
    let steps = steps::steps_from_args(&spec.args);
    let step_ctx = step_context(cfg, dirs, ctx, transition);
    steps::run(&step_ctx, &steps, phase)
}

/// The arguments of `generate_completions_from_executable`.
struct GeneratedCompletions {
    commands: Vec<String>,
    /// `#resolved_base_name`.
    base_name: String,
    format: Option<String>,
    shells: Vec<String>,
}

impl GeneratedCompletions {
    fn read(spec: &ArtifactSpec, ctx: &CaskContext) -> Result<GeneratedCompletions> {
        let commands: Vec<String> = spec
            .args
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let Some(first) = commands.first() else {
            return Err(Error::user(format!(
                "'generate_completions_from_executable' requires at least one command in {}",
                ctx.token
            )));
        };
        let options = spec.args.iter().find_map(Value::as_object);
        let text = |key: &str| options.and_then(|o| o.get(key)).and_then(Value::as_str);
        let base_name = text("base_name")
            .map(str::to_string)
            .or_else(|| {
                Path::new(first)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| ctx.token.clone());
        let format = text("shell_parameter_format").map(|s| sym(s).to_string());
        let shells = options
            .and_then(|o| o.get("shells"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(|s| sym(s).to_string())
                    .collect()
            })
            .unwrap_or_else(|| default_completion_shells(format.as_deref()));
        Ok(GeneratedCompletions {
            commands,
            base_name,
            format,
            shells,
        })
    }
}

/// `Utils::ShellCompletion.default_completion_shells`.
fn default_completion_shells(format: Option<&str>) -> Vec<String> {
    let mut shells = vec!["bash".to_string(), "zsh".to_string(), "fish".to_string()];
    if matches!(format, Some("cobra" | "typer")) {
        shells.push("pwsh".to_string());
    }
    shells
}

/// `generate_completions_from_executable`: run the executable once per shell
/// and write the output where the matching completion artifact would link it.
fn generate_completions(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
) -> Result<()> {
    let completions = GeneratedCompletions::read(spec, ctx)?;
    let executable = staged_path_join_executable(cfg, ctx, &completions.commands[0]);
    for shell in &completions.shells {
        let Some(output_path) = completion_path(dirs, shell, &completions.base_name) else {
            return Err(Error::user(format!(
                "'generate_completions_from_executable' does not support shell(s): {shell}"
            )));
        };
        let (parameters, env) = shell_parameter(
            completions.format.as_deref(),
            shell,
            &executable.to_string_lossy(),
        );
        let written = (|| -> Result<()> {
            let out = Command::new(&executable)
                .args(&completions.commands[1..])
                .args(parameters)
                .env("SHELL", shell)
                .envs(env)
                .stdin(Stdio::null())
                .output()?;
            if !out.status.success() {
                return Err(Error::user(format!(
                    "Failure while executing; `{}` exited with {}.",
                    executable.display(),
                    out.status.code().unwrap_or(-1)
                )));
            }
            std::fs::create_dir_all(output_path.parent().unwrap_or(Path::new("/")))?;
            std::fs::write(&output_path, out.stdout)?;
            Ok(())
        })();
        // Completions are a convenience: the install goes on without them.
        if let Err(error) = written {
            output::opoo(&format!(
                "Failed to generate {shell} completions from {}: {error}",
                executable.display()
            ));
        }
    }
    Ok(())
}

/// Where the completion artifact of `shell` puts a script called `base_name`.
fn completion_path(dirs: &CaskDirs, shell: &str, base_name: &str) -> Option<PathBuf> {
    match shell {
        "bash" => Some(dirs.bash_completion.join(strip_extension(base_name))),
        "zsh" => Some(dirs.zsh_completion.join(if base_name.starts_with('_') {
            base_name.to_string()
        } else {
            format!("_{}", strip_extension(base_name))
        })),
        "fish" => Some(dirs.fish_completion.join(if base_name.ends_with(".fish") {
            base_name.to_string()
        } else {
            format!("{}.fish", strip_extension(base_name))
        })),
        "pwsh" => Some(dirs.pwsh_completion.join(pwsh_name(base_name))),
        _ => None,
    }
}

/// `Utils::ShellCompletion.completion_shell_parameter`: the arguments that ask
/// for a shell's completions, and the variables some generators want instead.
fn shell_parameter(
    format: Option<&str>,
    shell: &str,
    executable: &str,
) -> (Vec<String>, Vec<(String, String)>) {
    let name = if shell == "pwsh" { "powershell" } else { shell };
    match format {
        None => (vec![name.to_string()], vec![]),
        Some("arg") => (vec![format!("--shell={name}")], vec![]),
        Some("clap") => (vec![], vec![("COMPLETE".into(), name.to_string())]),
        Some("click") => {
            let program = Path::new(executable)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_uppercase()
                .replace('-', "_");
            (
                vec![],
                vec![(format!("_{program}_COMPLETE"), format!("{name}_source"))],
            )
        }
        Some("cobra") => (vec!["completion".into(), name.to_string()], vec![]),
        Some("flag") => (vec![format!("--{name}")], vec![]),
        Some("none") => (vec![], vec![]),
        Some("typer") => (
            vec!["--show-completion".into(), name.to_string()],
            vec![(
                "_TYPER_COMPLETE_TEST_DISABLE_SHELL_DETECTION".into(),
                "1".into(),
            )],
        ),
        Some(prefix) => (vec![format!("{prefix}{shell}")], vec![]),
    }
}

// ----------------------------------------------------------- uninstall

/// Reverse the artifacts of an API cask entry.
pub fn uninstall_artifacts(
    cfg: &Config,
    dirs: &CaskDirs,
    cask: &CaskEntry,
    staged: &Path,
    zap: bool,
    opts: ArtifactOptions,
) -> Result<()> {
    let mut ctx = CaskContext::from_entry(cfg, cask);
    ctx.staged_path = staged.to_path_buf();
    uninstall_specs(cfg, dirs, &artifact_specs(cfg, dirs, cask), &ctx, zap, opts)
}

/// Reverse `specs`; `zap` additionally dispatches the `zap` stanza.
pub fn uninstall_specs(
    cfg: &Config,
    dirs: &CaskDirs,
    specs: &[ArtifactSpec],
    ctx: &CaskContext,
    zap: bool,
    opts: ArtifactOptions,
) -> Result<()> {
    let transition = Transition {
        skip_missing: true,
        ..Transition::default()
    };
    uninstall_specs_with(cfg, dirs, specs, ctx, zap, opts, &transition)
}

/// `Cask::Installer#uninstall_artifacts`: the preflight steps, the `uninstall`
/// and `zap` directives, the other artifacts, and last the directives that
/// clean up behind them. The first failure stops the run, so the records that
/// allow another attempt stay.
pub fn uninstall_specs_with(
    cfg: &Config,
    dirs: &CaskDirs,
    specs: &[ArtifactSpec],
    ctx: &CaskContext,
    zap: bool,
    opts: ArtifactOptions,
    transition: &Transition,
) -> Result<()> {
    let stanzas = |kind: &'static str| specs.iter().filter(move |s| s.kind == kind);
    if zap && stanzas("zap").next().is_none() {
        output::opoo(&format!("No zap stanza present for Cask '{}'", ctx.token));
    }
    let mut directive_specs: Vec<&ArtifactSpec> = stanzas("uninstall").collect();
    if zap {
        directive_specs.extend(stanzas("zap"));
    }
    let apps: Vec<PathBuf> = moved_targets(cfg, dirs, ctx, specs)
        .into_iter()
        .filter(|(kind, _)| kind == "app")
        .map(|(_, target)| target)
        .collect();
    let dispatch = |deferred: bool| {
        directives::dispatch(
            cfg,
            &directive_specs,
            &apps,
            ctx,
            opts,
            transition,
            deferred,
        )
    };

    let (before, after): (Vec<&ArtifactSpec>, Vec<&ArtifactSpec>) = specs
        .iter()
        .filter(|s| !matches!(s.kind.as_str(), "uninstall" | "zap"))
        .partition(|s| sort_index(&s.kind) < sort_index("uninstall"));
    for spec in before {
        uninstall_one(cfg, dirs, spec, ctx, opts, transition)?;
    }
    dispatch(false)?;
    for spec in after {
        uninstall_one(cfg, dirs, spec, ctx, opts, transition)?;
    }
    dispatch(true)
}

/// One artifact's `uninstall_phase`.
fn uninstall_one(
    cfg: &Config,
    dirs: &CaskDirs,
    spec: &ArtifactSpec,
    ctx: &CaskContext,
    opts: ArtifactOptions,
    transition: &Transition,
) -> Result<()> {
    let kind = spec.kind.as_str();
    if MOVED_KINDS.contains(&kind) {
        move_back(cfg, dirs, spec, ctx, opts, transition)?;
        return refresh_caches(kind);
    }
    if SYMLINKED_KINDS.contains(&kind) {
        return unlink_artifact(cfg, dirs, spec, ctx, opts);
    }
    match kind {
        "preflight_steps" | "postflight_steps" => {
            run_steps(cfg, dirs, spec, ctx, Phase::Uninstall, transition)
        }
        "uninstall_preflight_steps" | "uninstall_postflight_steps" => {
            run_steps(cfg, dirs, spec, ctx, Phase::UninstallSteps, transition)
        }
        "generate_completions_from_executable" => {
            let completions = GeneratedCompletions::read(spec, ctx)?;
            for shell in &completions.shells {
                let Some(path) = completion_path(dirs, shell, &completions.base_name) else {
                    continue;
                };
                if path.exists()
                    && let Err(error) = perms::remove(&path)
                {
                    output::opoo(&format!(
                        "Failed to remove {shell} generated completions: {error}"
                    ));
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

// --------------------------------------------------------------- receipt

pub fn uninstall_artifacts_json(
    cfg: &Config,
    dirs: &CaskDirs,
    cask: &CaskEntry,
    _staged: &Path,
) -> Vec<Value> {
    specs_to_json(&artifact_specs(cfg, dirs, cask))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Config, CaskDirs) {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = crate::cask::tests_support::config(tmp.path());
        cfg.cask_opts = vec![format!(
            "--appdir={}/home/Applications",
            tmp.path().display()
        )];
        let dirs = CaskDirs::resolve(&cfg, &[]);
        (tmp, cfg, dirs)
    }

    /// Symbols are plain strings in a receipt, and generated completions
    /// record every option.
    #[test]
    fn receipt_arguments_match_homebrew() {
        let spec = |kind: &str, args: Value| ArtifactSpec {
            kind: kind.into(),
            args: args.as_array().unwrap().clone(),
        };
        let json = specs_to_json(&[
            spec(
                "generate_completions_from_executable",
                serde_json::json!(["op", "completion", {"shells": [":bash", ":zsh"]}]),
            ),
            spec(
                "generate_completions_from_executable",
                serde_json::json!(["x", {"shell_parameter_format": ":cobra"}]),
            ),
            spec(
                "generate_completions_from_executable",
                serde_json::json!(["y"]),
            ),
            spec(
                "uninstall",
                serde_json::json!([{"quit": "a.b", "on_upgrade": [":quit"]}]),
            ),
        ]);
        assert_eq!(
            Value::Array(json),
            serde_json::json!([
                {"generate_completions_from_executable": ["op", "completion", {
                    "base_name": null, "shell_parameter_format": null, "shells": ["bash", "zsh"]
                }]},
                {"generate_completions_from_executable": ["x", {
                    "base_name": null, "shell_parameter_format": "cobra",
                    "shells": ["bash", "zsh", "fish", "pwsh"]
                }]},
                {"generate_completions_from_executable": ["y", {
                    "base_name": null, "shell_parameter_format": null,
                    "shells": ["bash", "zsh", "fish"]
                }]},
                {"uninstall": [{"quit": "a.b", "on_upgrade": ["quit"]}]}
            ])
        );
    }

    fn ghostty() -> CaskEntry {
        let mut cask: CaskEntry = serde_json::from_value(serde_json::json!({
            "version": "1.3.1",
            "tap_string": "homebrew/cask",
            "url_args": ["https://release.files.ghostty.org/1.3.1/Ghostty.dmg"],
            "sha256": "abc",
            "raw_artifacts": [
                [":app", ["Ghostty.app"]],
                [":manpage", ["$APPDIR/Ghostty.app/Contents/Resources/man/man1/ghostty.1"]],
                [":bash_completion", ["$APPDIR/Ghostty.app/Contents/Resources/bash-completion/completions/ghostty.bash"]],
                [":zsh_completion", ["$APPDIR/Ghostty.app/Contents/Resources/zsh/site-functions/_ghostty"]],
                [":binary", ["$APPDIR/Ghostty.app/Contents/MacOS/ghostty"]],
                [":zap", {":trash": ["~/.config/ghostty"]}]
            ]
        }))
        .unwrap();
        cask.token = "ghostty".into();
        cask
    }

    #[test]
    fn sorts_artifacts_like_homebrew() {
        let (_tmp, cfg, dirs) = fixture();
        let specs = artifact_specs(&cfg, &dirs, &ghostty());
        let kinds: Vec<&str> = specs.iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "app",
                "binary",
                "manpage",
                "bash_completion",
                "zsh_completion",
                "zap"
            ]
        );
    }

    #[test]
    fn expands_appdir_and_home_placeholders() {
        let (_tmp, cfg, dirs) = fixture();
        let specs = artifact_specs(&cfg, &dirs, &ghostty());
        let binary = specs.iter().find(|s| s.kind == "binary").unwrap();
        assert_eq!(
            binary.args[0].as_str().unwrap(),
            format!(
                "{}/Ghostty.app/Contents/MacOS/ghostty",
                dirs.appdir.display()
            )
        );
    }

    #[test]
    fn resolves_targets() {
        let (_tmp, cfg, dirs) = fixture();
        let cask = ghostty();
        let ctx = CaskContext::from_entry(&cfg, &cask);
        let specs = artifact_specs(&cfg, &dirs, &cask);
        let target = |kind: &str| {
            let spec = specs.iter().find(|s| s.kind == kind).unwrap();
            artifact_target(&cfg, &dirs, &ctx, spec).unwrap()
        };
        assert_eq!(target("app"), dirs.appdir.join("Ghostty.app"));
        assert_eq!(target("binary"), cfg.prefix.join("bin/ghostty"));
        assert_eq!(
            target("manpage"),
            cfg.prefix.join("share/man/man1/ghostty.1")
        );
        assert_eq!(
            target("bash_completion"),
            cfg.prefix.join("etc/bash_completion.d/ghostty")
        );
        assert_eq!(
            target("zsh_completion"),
            cfg.prefix.join("share/zsh/site-functions/_ghostty")
        );

        // `$APPDIR`-relative sources resolve outside the staged directory.
        let spec = specs.iter().find(|s| s.kind == "binary").unwrap();
        assert_eq!(
            artifact_source(&ctx, spec).unwrap(),
            dirs.appdir.join("Ghostty.app/Contents/MacOS/ghostty")
        );
    }

    #[test]
    fn target_option_and_tilde_targets() {
        let (_tmp, cfg, dirs) = fixture();
        let mut cask: CaskEntry = serde_json::from_value(serde_json::json!({
            "version": "1.0",
            "raw_artifacts": [
                [":app", ["Src.app", {":target": "Renamed.app"}]],
                [":artifact", ["thing", {":target": "~/Library/Thing"}]],
                [":artifact", ["abs", {":target": "/Library/Abs"}]]
            ]
        }))
        .unwrap();
        cask.token = "demo".into();
        let ctx = CaskContext::from_entry(&cfg, &cask);
        let specs = artifact_specs(&cfg, &dirs, &cask);
        assert_eq!(
            artifact_target(&cfg, &dirs, &ctx, &specs[0]).unwrap(),
            dirs.appdir.join("Renamed.app")
        );
        assert_eq!(
            artifact_target(&cfg, &dirs, &ctx, &specs[1]).unwrap(),
            cfg.home.join("Library/Thing")
        );
        assert_eq!(
            artifact_target(&cfg, &dirs, &ctx, &specs[2]).unwrap(),
            PathBuf::from("/Library/Abs")
        );
    }

    /// The API serializes keyword arguments as a third element next to the
    /// positional array (`[":app", ["Thorium.app"], {":target": ".."}]`), which
    /// has to end up in the same flat argument list as the inline
    /// `["Src.app", {":target": ".."}]` form.
    #[test]
    fn keyword_arguments_after_the_positional_array_are_splatted() {
        let (_tmp, cfg, dirs) = fixture();
        let mut cask: CaskEntry = serde_json::from_value(serde_json::json!({
            "version": "1.0",
            "raw_artifacts": [
                [":app", ["Thorium.app"], {":target": "Thorium Browser.app"}],
                [":generate_completions_from_executable", ["op", "completion"],
                 {":shells": [":bash", ":zsh", ":fish"]}]
            ]
        }))
        .unwrap();
        cask.token = "demo".into();
        let ctx = CaskContext::from_entry(&cfg, &cask);
        let specs = artifact_specs(&cfg, &dirs, &cask);

        let app = specs.iter().find(|s| s.kind == "app").unwrap();
        assert_eq!(app.args[0].as_str(), Some("Thorium.app"));
        assert_eq!(target_option(app), Some("Thorium Browser.app"));
        assert_eq!(
            artifact_target(&cfg, &dirs, &ctx, app).unwrap(),
            dirs.appdir.join("Thorium Browser.app")
        );

        let completions = specs
            .iter()
            .find(|s| s.kind == "generate_completions_from_executable")
            .unwrap();
        let commands: Vec<&str> = completions.args.iter().filter_map(Value::as_str).collect();
        assert_eq!(commands, ["op", "completion"]);
        assert!(completions.args.iter().any(|v| v.get("shells").is_some()));
    }

    #[test]
    fn receipt_artifacts_round_trip() {
        let (_tmp, cfg, dirs) = fixture();
        let cask = ghostty();
        let json = uninstall_artifacts_json(&cfg, &dirs, &cask, Path::new("/tmp"));
        assert_eq!(json[0], serde_json::json!({"app": ["Ghostty.app"]}));
        assert_eq!(
            json[1],
            serde_json::json!({"binary": [format!("{}/Ghostty.app/Contents/MacOS/ghostty", dirs.appdir.display())]})
        );
        assert_eq!(
            json.last().unwrap(),
            &serde_json::json!({"zap": [{"trash": ["~/.config/ghostty"]}]})
        );

        // Reconstructing from the receipt gives the same specs back.
        let from_receipt = artifact_specs_from_receipt(&cfg, &dirs, &json);
        let direct = artifact_specs(&cfg, &dirs, &cask);
        assert_eq!(from_receipt.len(), direct.len());
        for (a, b) in from_receipt.iter().zip(direct.iter()) {
            assert_eq!(a.kind, b.kind);
        }
    }

    #[test]
    fn uninstall_directive_ordering() {
        let (_tmp, cfg, dirs) = fixture();
        let mut cask: CaskEntry = serde_json::from_value(serde_json::json!({
            "version": "1.0",
            "raw_artifacts": [[":uninstall", {
                ":rmdir": ["/tmp/x"],
                ":delete": ["/tmp/y"],
                ":quit": "com.example.app",
                ":launchctl": ["com.example.agent"],
                ":pkgutil": "com.example.pkg",
                ":script": {":executable": "u.sh"},
                ":signal": [["TERM", "com.example.app"]],
                ":early_script": {":executable": "e.sh"},
                ":trash": ["/tmp/z"],
                ":login_item": "Example",
                ":kext": "com.example.kext"
            }]]
        }))
        .unwrap();
        cask.token = "demo".into();
        let specs = artifact_specs(&cfg, &dirs, &cask);
        let names: Vec<String> = ordered_directives(&specs[0])
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(names, ORDERED_DIRECTIVES);
    }

    #[test]
    fn pkg_command_construction() {
        let (program, args) =
            pkg_command(Path::new("/Caskroom/demo/1.0/Demo.pkg"), None, false, false);
        assert_eq!(program, "/usr/sbin/installer");
        assert_eq!(
            args,
            ["-pkg", "/Caskroom/demo/1.0/Demo.pkg", "-target", "/"]
        );

        let (_, args) = pkg_command(
            Path::new("/Caskroom/demo/1.0/Demo.pkg"),
            Some(Path::new("/tmp/choices.xml")),
            true,
            true,
        );
        assert_eq!(
            args,
            [
                "-pkg",
                "/Caskroom/demo/1.0/Demo.pkg",
                "-target",
                "/",
                "-verboseR",
                "-allowUntrusted",
                "-applyChoiceChangesXML",
                "/tmp/choices.xml"
            ]
        );
    }

    #[test]
    fn choices_xml_is_a_plist_array() {
        let xml = choices_xml(&serde_json::json!([
            {":choiceIdentifier": "org.example.x", ":choiceAttribute": "selected", ":attributeSetting": 1}
        ]))
        .unwrap();
        assert!(xml.contains("<array>"));
        assert!(xml.contains("<key>choiceIdentifier</key>"));
        assert!(xml.contains("<string>org.example.x</string>"));
        assert!(xml.contains("<integer>1</integer>"));
    }

    #[test]
    fn manpage_sections() {
        assert_eq!(manpage_section("ghostty.1"), Some('1'));
        assert_eq!(manpage_section("a/b/ghostty.5.gz"), Some('5'));
        assert_eq!(manpage_section("foo.n"), Some('n'));
        assert_eq!(manpage_section("foo.txt"), None);
    }

    #[test]
    fn moves_an_app_and_leaves_a_symlink() {
        let (_tmp, cfg, dirs) = fixture();
        let mut cask: CaskEntry = serde_json::from_value(serde_json::json!({
            "version": "1.0",
            "raw_artifacts": [[":app", ["Demo.app"]]]
        }))
        .unwrap();
        cask.token = "demo".into();
        let ctx = CaskContext::from_entry(&cfg, &cask);
        std::fs::create_dir_all(ctx.staged_path.join("Demo.app/Contents")).unwrap();
        std::fs::write(ctx.staged_path.join("Demo.app/Contents/Info.plist"), b"x").unwrap();
        std::fs::create_dir_all(&dirs.appdir).unwrap();

        let specs = artifact_specs(&cfg, &dirs, &cask);
        install_specs(&cfg, &dirs, &specs, &ctx, ArtifactOptions::default()).unwrap();
        assert!(dirs.appdir.join("Demo.app/Contents/Info.plist").is_file());
        assert!(ctx.staged_path.join("Demo.app").is_symlink());
        assert_eq!(
            std::fs::read_link(ctx.staged_path.join("Demo.app")).unwrap(),
            dirs.appdir.join("Demo.app")
        );

        // Installing again over the moved app is refused without `--force`.
        let err = move_artifact(
            &cfg,
            &dirs,
            &specs[0],
            &ctx,
            ArtifactOptions::default(),
            &Transition::default(),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            format!(
                "It seems there is already an App at '{}'.",
                dirs.appdir.join("Demo.app").display()
            )
        );

        uninstall_specs(&cfg, &dirs, &specs, &ctx, false, ArtifactOptions::default()).unwrap();
        assert!(!dirs.appdir.join("Demo.app").exists());
        assert!(
            ctx.staged_path
                .join("Demo.app/Contents/Info.plist")
                .is_file()
        );
    }

    #[test]
    fn already_present_app_errors_without_force() {
        let (_tmp, cfg, dirs) = fixture();
        let mut cask: CaskEntry = serde_json::from_value(serde_json::json!({
            "version": "1.0",
            "raw_artifacts": [[":app", ["Demo.app"]]]
        }))
        .unwrap();
        cask.token = "demo".into();
        let ctx = CaskContext::from_entry(&cfg, &cask);
        std::fs::create_dir_all(ctx.staged_path.join("Demo.app")).unwrap();
        std::fs::create_dir_all(dirs.appdir.join("Demo.app")).unwrap();

        let specs = artifact_specs(&cfg, &dirs, &cask);
        let err = install_specs(&cfg, &dirs, &specs, &ctx, ArtifactOptions::default())
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "It seems there is already an App at '{}'.",
                dirs.appdir.join("Demo.app").display()
            )
        );

        // `--force` overwrites.
        let opts = ArtifactOptions {
            force: true,
            ..ArtifactOptions::default()
        };
        install_specs(&cfg, &dirs, &specs, &ctx, opts).unwrap();
        assert!(ctx.staged_path.join("Demo.app").is_symlink());
    }

    fn demo(raw: Value) -> CaskEntry {
        let mut cask: CaskEntry = serde_json::from_value(serde_json::json!({
            "version": "1.0",
            "raw_artifacts": raw
        }))
        .unwrap();
        cask.token = "demo".into();
        cask
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn message(result: Result<()>) -> String {
        result.unwrap_err().to_string()
    }

    /// Only artifacts with an install phase come back out when an install
    /// fails: dispatching the `uninstall` stanza would delete files that the
    /// failed install never put there.
    #[test]
    fn a_failed_install_does_not_dispatch_the_uninstall_stanza() {
        let (tmp, cfg, dirs) = fixture();
        let keep = cfg.home.join("Library/Demo/data");
        write(&keep, "mine");
        let cask = demo(serde_json::json!([
            [":app", ["Demo.app"]],
            [":binary", ["missing"]],
            [":uninstall", {":delete": keep.to_string_lossy()}]
        ]));
        let ctx = CaskContext::from_entry(&cfg, &cask);
        write(&ctx.staged_path.join("Demo.app/Contents/x"), "x");
        let specs = artifact_specs(&cfg, &dirs, &cask);
        let error = message(install_specs(
            &cfg,
            &dirs,
            &specs,
            &ctx,
            ArtifactOptions::default(),
        ));
        assert!(error.contains("symlink source"), "{error}");
        assert!(!dirs.appdir.join("Demo.app").exists());
        assert!(ctx.staged_path.join("Demo.app/Contents/x").is_file());
        assert_eq!(std::fs::read_to_string(&keep).unwrap(), "mine");
        drop(tmp);
    }

    /// The app was there before the install, so an install whose records
    /// cannot be written leaves it there.
    #[test]
    fn an_adopted_app_survives_a_failed_install() {
        let (_tmp, cfg, dirs) = fixture();
        let cask = demo(serde_json::json!([
            [":app", ["Demo.app"]],
            [":font", ["Demo.ttf"]]
        ]));
        let ctx = CaskContext::from_entry(&cfg, &cask);
        let app = dirs.appdir.join("Demo.app");
        write(&ctx.staged_path.join("Demo.app/Contents/x"), "same");
        write(&ctx.staged_path.join("Demo.ttf"), "font");
        write(&app.join("Contents/x"), "same");
        let specs = artifact_specs(&cfg, &dirs, &cask);
        let opts = ArtifactOptions {
            adopt: true,
            ..ArtifactOptions::default()
        };
        let result = install_specs_with(
            &cfg,
            &dirs,
            &specs,
            &ctx,
            opts,
            &Transition::default(),
            |adopted| {
                assert_eq!(adopted, std::slice::from_ref(&app));
                Err(Error::user("no records"))
            },
        );
        assert_eq!(message(result), "no records");
        assert!(app.join("Contents/x").is_file());
        assert!(!dirs.fontdir.join("Demo.ttf").exists());
    }

    /// An upgrade refills the app's own directory, which is what keeps its
    /// Dock position and the permissions macOS granted it.
    #[test]
    fn an_upgrade_keeps_the_directory_of_the_app() {
        use std::os::unix::fs::MetadataExt;
        let (_tmp, cfg, dirs) = fixture();
        let cask = demo(serde_json::json!([[":app", ["Demo.app"]]]));
        let old = CaskContext::from_entry(&cfg, &cask);
        let mut new = old.clone();
        new.staged_path = old.caskroom_path.join("2.0");
        write(&old.staged_path.join("Demo.app/Contents/old"), "1");
        write(&new.staged_path.join("Demo.app/Contents/new"), "2");
        let specs = artifact_specs(&cfg, &dirs, &cask);
        let opts = ArtifactOptions::default();
        install_specs(&cfg, &dirs, &specs, &old, opts).unwrap();
        let app = dirs.appdir.join("Demo.app");
        let inode = std::fs::metadata(&app).unwrap().ino();

        let transition = Transition {
            upgrade: true,
            counterpart: Some(moved_targets(&cfg, &dirs, &new, &specs)),
            ..Transition::default()
        };
        uninstall_specs_with(&cfg, &dirs, &specs, &old, false, opts, &transition).unwrap();
        assert!(old.staged_path.join("Demo.app/Contents/old").is_file());
        assert!(is_empty_dir(&app));
        install_specs_with(&cfg, &dirs, &specs, &new, opts, &transition, |_| Ok(())).unwrap();
        assert_eq!(std::fs::metadata(&app).unwrap().ino(), inode);
        assert!(app.join("Contents/new").is_file());
        assert!(!app.join("Contents/old").exists());
    }

    #[test]
    fn a_deleted_app_is_an_error_only_when_it_has_to_be_there() {
        let (_tmp, cfg, dirs) = fixture();
        let cask = demo(serde_json::json!([[":app", ["Demo.app"]]]));
        let ctx = CaskContext::from_entry(&cfg, &cask);
        write(&ctx.staged_path.join("Demo.app/x"), "x");
        let specs = artifact_specs(&cfg, &dirs, &cask);
        let opts = ArtifactOptions::default();
        install_specs(&cfg, &dirs, &specs, &ctx, opts).unwrap();
        std::fs::remove_dir_all(dirs.appdir.join("Demo.app")).unwrap();

        let strict = Transition::default();
        let error = message(uninstall_specs_with(
            &cfg, &dirs, &specs, &ctx, false, opts, &strict,
        ));
        assert_eq!(
            error,
            format!(
                "It seems the App source '{}' is not there.",
                dirs.appdir.join("Demo.app").display()
            )
        );
        uninstall_specs(&cfg, &dirs, &specs, &ctx, false, opts).unwrap();
    }

    #[test]
    fn nobody_else_may_write_to_an_installed_app() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, cfg, dirs) = fixture();
        let cask = demo(serde_json::json!([[":app", ["Demo.app"]]]));
        let ctx = CaskContext::from_entry(&cfg, &cask);
        let file = ctx.staged_path.join("Demo.app/x");
        write(&file, "x");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        let specs = artifact_specs(&cfg, &dirs, &cask);
        install_specs(&cfg, &dirs, &specs, &ctx, ArtifactOptions::default()).unwrap();
        let mode = std::fs::metadata(dirs.appdir.join("Demo.app/x"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    /// `--force` replaces this cask's own link and nothing else.
    #[test]
    fn links_never_replace_what_something_else_owns() {
        let (_tmp, cfg, dirs) = fixture();
        let cask = demo(serde_json::json!([[":binary", ["tool"]]]));
        let ctx = CaskContext::from_entry(&cfg, &cask);
        write(&ctx.staged_path.join("tool"), "new");
        let specs = artifact_specs(&cfg, &dirs, &cask);
        let bin = cfg.prefix.join("bin/tool");
        let force = ArtifactOptions {
            force: true,
            ..ArtifactOptions::default()
        };
        let link = |opts| link_artifact(&cfg, &dirs, &specs[0], &ctx, opts);

        write(&bin, "someone else's");
        assert_eq!(
            message(link(force)),
            format!("It seems there is already a Binary at '{}'.", bin.display())
        );
        assert_eq!(std::fs::read_to_string(&bin).unwrap(), "someone else's");

        // A formula's link stays, and the install goes on without this one.
        std::fs::remove_file(&bin).unwrap();
        let keg = cfg.cellar.join("tool/1.0/bin/tool");
        write(&keg, "formula");
        std::os::unix::fs::symlink(&keg, &bin).unwrap();
        link(force).unwrap();
        assert_eq!(std::fs::read_link(&bin).unwrap(), keg);

        // A link that leads nowhere is nobody's.
        std::fs::remove_file(&bin).unwrap();
        std::os::unix::fs::symlink("/nonexistent/tool", &bin).unwrap();
        link(ArtifactOptions::default()).unwrap();
        assert_eq!(
            std::fs::read_link(&bin).unwrap(),
            ctx.staged_path.join("tool")
        );
        // Linking again is fine, with and without `--force`.
        link(ArtifactOptions::default()).unwrap();
        link(force).unwrap();
        assert!(bin.exists());
    }

    #[test]
    fn command_wrapper_is_an_env_script() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, cfg, dirs) = fixture();
        let cask = demo(serde_json::json!([
            [":command_wrapper", ["demo"],
             {":executable": "$APPDIR/Demo.app/run me", ":args": ["--a b"], ":env": {"X": "1"}}]
        ]));
        let ctx = CaskContext::from_entry(&cfg, &cask);
        let specs = artifact_specs(&cfg, &dirs, &cask);
        install_specs(&cfg, &dirs, &specs, &ctx, ArtifactOptions::default()).unwrap();
        let script = ctx.staged_path.join(".homebrew-command-wrappers/demo");
        assert_eq!(
            std::fs::read_to_string(&script).unwrap(),
            format!(
                "#!/bin/bash\nX=\"1\" exec \"{}/Demo.app/run me\" --a\\ b \"$@\"\n",
                dirs.appdir.display()
            )
        );
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o555);
        assert_eq!(
            std::fs::read_link(cfg.prefix.join("bin/demo")).unwrap(),
            script
        );
    }

    #[test]
    fn generated_script_stays_inside_the_staged_cask() {
        let (tmp, cfg, dirs) = fixture();
        let run = |path: &str| {
            let cask = demo(serde_json::json!([
                [":generated_script", [path], {":content": "#!/bin/sh\n"}]
            ]));
            let ctx = CaskContext::from_entry(&cfg, &cask);
            std::fs::create_dir_all(&ctx.staged_path).unwrap();
            let _ = std::os::unix::fs::symlink(tmp.path(), ctx.staged_path.join("out"));
            let specs = artifact_specs(&cfg, &dirs, &cask);
            install_specs(&cfg, &dirs, &specs, &ctx, ArtifactOptions::default())
        };
        assert!(message(run("../x.sh")).contains("requires a path within the staged cask"));
        assert!(message(run("/tmp/x.sh")).contains("requires a path within the staged cask"));
        assert!(message(run("out/x.sh")).contains("path contains a symlink"));
        assert!(!tmp.path().join("x.sh").exists());
        run("sub/x.sh").unwrap();
    }

    #[test]
    fn completion_parameters() {
        let of = |format: Option<&str>, shell: &str| shell_parameter(format, shell, "/x/my-tool");
        assert_eq!(of(None, "pwsh").0, ["powershell"]);
        assert_eq!(of(Some("arg"), "zsh").0, ["--shell=zsh"]);
        assert_eq!(of(Some("cobra"), "pwsh").0, ["completion", "powershell"]);
        assert_eq!(of(Some("--completion="), "fish").0, ["--completion=fish"]);
        assert_eq!(
            of(Some("click"), "bash").1,
            [("_MY_TOOL_COMPLETE".to_string(), "bash_source".to_string())]
        );
        assert_eq!(
            of(Some("clap"), "bash").1,
            [("COMPLETE".to_string(), "bash".to_string())]
        );
        assert_eq!(default_completion_shells(None), ["bash", "zsh", "fish"]);
        assert_eq!(
            default_completion_shells(Some("typer")).last().unwrap(),
            "pwsh"
        );
    }

    /// Completions are written where the uninstall removes them, and a
    /// generator that fails does not fail the install.
    #[test]
    fn generated_completions_come_and_go() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, cfg, dirs) = fixture();
        let cask = demo(serde_json::json!([
            [":generate_completions_from_executable", ["tool"],
             {":shell_parameter_format": ":cobra", ":base_name": "tool"}]
        ]));
        let ctx = CaskContext::from_entry(&cfg, &cask);
        let tool = ctx.staged_path.join("tool");
        write(
            &tool,
            "#!/bin/sh\n[ \"$2\" = fish ] && exit 1\necho \"$@\"\n",
        );
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let specs = artifact_specs(&cfg, &dirs, &cask);
        let opts = ArtifactOptions::default();
        install_specs(&cfg, &dirs, &specs, &ctx, opts).unwrap();
        let zsh = dirs.zsh_completion.join("_tool");
        assert_eq!(std::fs::read_to_string(&zsh).unwrap(), "completion zsh\n");
        assert!(dirs.pwsh_completion.join("_tool.ps1").is_file());
        assert!(!dirs.fish_completion.join("tool.fish").exists());
        uninstall_specs(&cfg, &dirs, &specs, &ctx, false, opts).unwrap();
        assert!(!zsh.exists());
        assert!(!dirs.pwsh_completion.join("_tool.ps1").exists());
    }

    #[test]
    fn a_failed_run_keeps_its_temporary_files() {
        let (_tmp, cfg, _dirs) = fixture();
        let mut done = CaskTemp::new(&cfg, "demo");
        let failed = CaskTemp::new(&cfg, "demo");
        let (done_path, failed_path) = (done.path().to_path_buf(), failed.path().to_path_buf());
        write(&done_path.join("envs/x"), "x");
        write(&failed_path.join("envs/x"), "x");
        done.complete();
        drop(done);
        drop(failed);
        assert!(!done_path.exists());
        assert!(failed_path.join("envs/x").is_file());
    }
}

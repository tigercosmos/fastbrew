//! Formula caveats: a port of `Library/Homebrew/caveats.rb`.
//!
//! `Caveats#caveats` joins the formula's own caveat text, the keg-only block
//! and the service block with a blank line; `completions_and_elisp` is built
//! separately by inspecting the installed keg, and Homebrew prints it above the
//! recorded per-formula caveats (`messages.rb#display_caveats`).

use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::keg::Keg;
use crate::model::{FormulaEntry, KegOnly};
use crate::services::launchd;
use crate::services::plist::{ServiceDef, plist_labels};
use crate::shell::Shell;

/// Everything `==> Caveats` shows for one freshly installed formula.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caveats {
    /// Formula caveats, keg-only text and service text, joined with `\n`.
    pub text: Option<String>,
    /// Completion and Emacs Lisp notices, which Homebrew prints once per run.
    pub completions_and_elisp: Vec<String>,
}

impl Caveats {
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.completions_and_elisp.is_empty()
    }
}

/// `Caveats.new(formula)` for a keg that has just been installed.
pub fn caveats(cfg: &Config, formula: &FormulaEntry, keg: &Keg) -> Caveats {
    Caveats {
        text: caveats_text(cfg, formula, true),
        completions_and_elisp: completions_and_elisp(cfg, formula, keg),
    }
}

/// `Caveats#caveats`. `shadowed_path` is false where the caller shows
/// [`shadowed_path_text`] itself (`info --verbose` puts it under `Binaries`).
pub fn caveats_text(cfg: &Config, formula: &FormulaEntry, shadowed_path: bool) -> Option<String> {
    // `Formula#prefix`: the current version's keg, whether or not it exists.
    let keg = Keg::new(cfg, &formula.name, &formula.pkg_version());
    let linked = cfg.linked_record(&formula.name).exists();
    let mut blocks: Vec<String> = Vec::new();
    if let Some(text) = formula_caveats(cfg, formula, &keg) {
        blocks.push(format!("{}\n", text.strip_suffix('\n').unwrap_or(&text)));
    }
    blocks.extend(keg_only_text(cfg, formula, &keg, linked, false));
    if shadowed_path {
        blocks.extend(shadowed_path_text(cfg, formula));
    }
    blocks.extend(service_caveats(cfg, formula));
    (!blocks.is_empty()).then(|| blocks.join("\n"))
}

/// The formula's own `caveats` string with Homebrew's placeholders expanded.
///
/// The internal API serialises the block's result with `#{HOMEBREW_PREFIX}`
/// and friends already interpolated as `$HOMEBREW_PREFIX`-style markers, plus
/// `#{prefix}`/`#{opt_prefix}` for the keg itself.
pub fn formula_caveats(cfg: &Config, formula: &FormulaEntry, keg: &Keg) -> Option<String> {
    let raw = formula.caveats.as_deref()?;
    if raw.trim().is_empty() {
        return None;
    }
    let opt = cfg.opt_record(&formula.name);
    let expanded = cfg
        .expand_placeholders(raw)
        .replace("$HOMEBREW_REPOSITORY", &cfg.repository.to_string_lossy())
        .replace("#{prefix}", &keg.path.to_string_lossy())
        .replace("#{opt_prefix}", &opt.to_string_lossy())
        .replace("#{version}", &keg.version.to_string())
        .replace("#{name}", &formula.name)
        .replace("#{full_name}", &formula.full_name())
        .replace("#{HOMEBREW_PREFIX}", &cfg.prefix.to_string_lossy())
        .replace("#{HOMEBREW_CELLAR}", &cfg.cellar.to_string_lossy())
        .replace("#{etc}", &cfg.prefix.join("etc").to_string_lossy())
        .replace("#{var}", &cfg.prefix.join("var").to_string_lossy());
    Some(expanded)
}

/// `Caveats#keg_only_text`. `skip_reason` leaves only the hints, for
/// `brew link`, which has just given its own reason.
pub fn keg_only_text(
    cfg: &Config,
    formula: &FormulaEntry,
    keg: &Keg,
    linked: bool,
    skip_reason: bool,
) -> Option<String> {
    keg_only_text_for(&Shell::preferred(), cfg, formula, keg, linked, skip_reason)
}

fn keg_only_text_for(
    shell: &Shell,
    cfg: &Config,
    formula: &FormulaEntry,
    keg: &Keg,
    linked: bool,
    skip_reason: bool,
) -> Option<String> {
    let (reason, extra) = formula.keg_only()?;
    if linked {
        return None;
    }
    let name = &formula.name;
    let opt = cfg.opt_record(name);
    let mut s = String::new();
    if !skip_reason {
        let explanation = explanation_for(&reason, extra.as_deref(), cfg);
        s.push_str(&format!(
            "{name} is keg-only because {}.\nIt is not symlinked into {} by default.\n",
            explanation.trim_end_matches('\n'),
            cfg.prefix.display(),
        ));
    }

    let has = |sub: &str| keg.path.join(sub).is_dir();
    if has("bin") || has("sbin") {
        s.push_str(&format!("\nTo put {name} first in your PATH, run:\n"));
        for dir in ["bin", "sbin"].into_iter().filter(|dir| has(dir)) {
            let line = shell.prepend_path_in_profile(&opt.join(dir));
            s.push_str(&format!("  {line}\n"));
        }
    }

    if has("lib") || has("include") {
        let opt = opt.display();
        let mut set = |finder: &str, values: &[(&str, &str, String)]| {
            let values: Vec<_> = values.iter().filter(|(dir, ..)| has(dir)).collect();
            if values.is_empty() {
                return;
            }
            s.push_str(&format!("\nIf {finder} cannot find {name}, set:\n"));
            for (_, key, value) in values {
                s.push_str(&format!("  {}\n", shell.export_value(key, value)));
            }
        };
        set(
            "compilers",
            &[
                ("lib", "LDFLAGS", format!("-L{opt}/lib")),
                ("include", "CPPFLAGS", format!("-I{opt}/include")),
            ],
        );
        if which("pkgconf").is_some() {
            set(
                "`pkgconf`",
                &[
                    (
                        "lib/pkgconfig",
                        "PKG_CONFIG_PATH",
                        format!("{opt}/lib/pkgconfig"),
                    ),
                    (
                        "share/pkgconfig",
                        "PKG_CONFIG_PATH",
                        format!("{opt}/share/pkgconfig"),
                    ),
                ],
            );
        }
        if which("cmake").is_some() && (has("lib/cmake") || has("share/cmake")) {
            set("`cmake`", &[(".", "CMAKE_PREFIX_PATH", opt.to_string())]);
        }
    }
    if !s.ends_with('\n') {
        s.push('\n');
    }
    Some(s)
}

/// `Caveats#shadowed_path_executables`: the formula's commands that `PATH`
/// finds somewhere else first, with the file found, sorted by name.
///
/// A keg-only formula that is not linked is expected to be off `PATH`, so only
/// commands of a sibling version (`foo@1` for `foo`) count for it.
pub fn shadowed_path_executables(cfg: &Config, formula: &FormulaEntry) -> Vec<(String, PathBuf)> {
    let disabled =
        std::env::var_os("HOMEBREW_NO_PATH_SHADOW_CHECK").is_some_and(|value| !value.is_empty());
    if disabled || crate::keg::installed_kegs(cfg, &formula.name).is_empty() {
        return vec![];
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    shadowed_in(cfg, formula, &dirs)
}

fn shadowed_in(cfg: &Config, formula: &FormulaEntry, path: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let opt = cfg.opt_record(&formula.name);
    let siblings_only = formula.is_keg_only() && !cfg.linked_record(&formula.name).exists();
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for dir in ["bin", "sbin"] {
        let dir = opt.join(dir);
        for name in children(&dir) {
            let own = dir.join(&name);
            if !is_executable(&own) {
                continue;
            }
            let Some(found) = path
                .iter()
                .map(|dir| dir.join(&name))
                .find(|candidate| is_executable(candidate))
            else {
                continue;
            };
            let (Ok(own), Ok(target)) = (own.canonicalize(), found.canonicalize()) else {
                continue;
            };
            if own == target || (siblings_only && sibling_keg_name(cfg, formula, &found).is_none())
            {
                continue;
            }
            out.push((name, found));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// `Caveats#sibling_keg_name`: the other version of the formula that `path`
/// belongs to, if any.
fn sibling_keg_name(cfg: &Config, formula: &FormulaEntry, path: &Path) -> Option<String> {
    let target = path.canonicalize().ok()?;
    let relative = target
        .strip_prefix(cfg.cellar.canonicalize().ok()?)
        .ok()?
        .to_path_buf();
    let name = relative.components().next()?.as_os_str().to_str()?;
    let family = name != formula.name
        && (formula.unversioned_name().as_deref() == Some(name)
            || formula.versioned_formulae.iter().any(|v| v == name));
    family.then(|| name.to_string())
}

/// `Caveats#shadowed_path_text`.
pub fn shadowed_path_text(cfg: &Config, formula: &FormulaEntry) -> Option<String> {
    shadowed_text(cfg, formula, shadowed_path_executables(cfg, formula))
}

fn shadowed_text(
    cfg: &Config,
    formula: &FormulaEntry,
    shadowed: Vec<(String, PathBuf)>,
) -> Option<String> {
    if shadowed.is_empty() {
        return None;
    }
    // One block per directory (and sibling) the shell takes the commands from.
    type Group = (PathBuf, Option<String>, Vec<String>);
    let mut groups: Vec<Group> = Vec::new();
    for (name, found) in shadowed {
        let dir = found.parent().unwrap_or(&found).to_path_buf();
        let sibling = sibling_keg_name(cfg, formula, &found);
        match groups.iter_mut().find(|g| g.0 == dir && g.1 == sibling) {
            Some(group) => group.2.push(name),
            None => groups.push((dir, sibling, vec![name])),
        }
    }
    let render = |siblings: bool| {
        groups
            .iter()
            .filter(|group| group.1.is_some() == siblings)
            .map(|(dir, sibling, names)| {
                let linked = sibling
                    .as_ref()
                    .map(|name| format!("linked {name} "))
                    .unwrap_or_default();
                format!(
                    "Your shell uses these {linked}commands from {} instead of {}'s:\n{}",
                    dir.display(),
                    formula.name,
                    crate::output::columns_text(names)
                )
            })
            .collect::<String>()
    };
    let mut blocks = Vec::new();
    let external = render(false);
    if !external.is_empty() {
        blocks.push(external);
    }
    let sibling = render(true);
    if !sibling.is_empty() {
        blocks.push(format!(
            "{sibling}Run `brew link {}` to switch to this version.\n",
            formula.name
        ));
    }
    let mut s = blocks.join("\n");
    if !cfg.no_env_hints {
        s.push_str(
            "To skip this PATH check, set `HOMEBREW_NO_PATH_SHADOW_CHECK=1`.\n\
             Hide these hints with `HOMEBREW_NO_ENV_HINTS=1` (see `man brew`).\n",
        );
    }
    Some(s)
}

fn explanation_for(reason: &KegOnly, extra: Option<&str>, cfg: &Config) -> String {
    cfg.expand_placeholders(&reason.explanation(extra))
}

/// `Caveats#function_completion_caveats` and `#elisp_caveats`.
pub fn completions_and_elisp(cfg: &Config, formula: &FormulaEntry, keg: &Keg) -> Vec<String> {
    completions_and_elisp_for_shells(cfg, formula, keg, &preferred_shells())
}

/// [`completions_and_elisp`] for an explicit list of shells (the caller's
/// preferred shells in production; fixed in tests so `$SHELL` cannot change
/// the outcome).
pub fn completions_and_elisp_for_shells(
    cfg: &Config,
    formula: &FormulaEntry,
    keg: &Keg,
    shells: &[&'static str],
) -> Vec<String> {
    let keg_only = formula.is_keg_only();
    let root = if keg_only {
        cfg.opt_record(&formula.name)
    } else {
        cfg.prefix.clone()
    };
    let root = root.display().to_string();
    let mut out = Vec::new();

    // Homebrew narrows this to the caller's own shell when it recognises it;
    // an unknown shell (or none, as when fastbrew's output is piped) checks all
    // four, which is also what a non-interactive `brew install` does.
    for &shell in shells {
        let completion = completion_installed(keg, shell);
        let functions = functions_installed(keg, shell);
        if !completion && !functions {
            continue;
        }
        if which(shell).is_none() {
            continue;
        }
        let mut installed: Vec<&str> = Vec::new();
        if completion {
            installed.push("completions");
        }
        if functions {
            installed.push("functions");
        }
        let installed = installed.join(" and ");
        out.push(match shell {
            "bash" => {
                format!("Bash completion has been installed to:\n  {root}/etc/bash_completion.d\n")
            }
            "fish" => {
                let mut s = format!("fish {installed} have been installed to:");
                if completion {
                    s.push_str(&format!("\n  {root}/share/fish/vendor_completions.d"));
                }
                if functions {
                    s.push_str(&format!("\n  {root}/share/fish/vendor_functions.d"));
                }
                s
            }
            "zsh" => format!(
                "zsh {installed} have been installed to:\n  {root}/share/zsh/site-functions\n"
            ),
            _ => format!(
                "PowerShell completion has been installed to:\n  {root}/share/pwsh/completions\n"
            ),
        });
    }

    if !keg_only && elisp_installed(keg) {
        out.push(format!(
            "Emacs Lisp files have been installed to:\n  {}/share/emacs/site-lisp/{}\n",
            cfg.prefix.display(),
            formula.name
        ));
    }
    out
}

/// `Utils::Shell.preferred || Utils::Shell.parent`, falling back to all of them.
fn preferred_shells() -> Vec<&'static str> {
    const VALID: [&str; 4] = ["bash", "zsh", "fish", "pwsh"];
    let shell = Shell::preferred().name();
    match VALID.iter().find(|s| Some(**s) == shell) {
        Some(s) => vec![*s],
        None => VALID.to_vec(),
    }
}

/// `Keg#completion_installed?`.
fn completion_installed(keg: &Keg, shell: &str) -> bool {
    let dir = match shell {
        "bash" => keg.path.join("etc/bash_completion.d"),
        "fish" => keg.path.join("share/fish/vendor_completions.d"),
        "pwsh" => keg.path.join("share/pwsh/completions"),
        "zsh" => {
            let dir = keg.path.join("share/zsh/site-functions");
            if !children(&dir).iter().any(|n| n.starts_with('_')) {
                return false;
            }
            dir
        }
        _ => return false,
    };
    !children(&dir).is_empty()
}

/// `Keg#functions_installed?`.
fn functions_installed(keg: &Keg, shell: &str) -> bool {
    match shell {
        "fish" => !children(&keg.path.join("share/fish/vendor_functions.d")).is_empty(),
        "zsh" => children(&keg.path.join("share/zsh/site-functions"))
            .iter()
            .any(|n| !n.starts_with('_')),
        _ => false,
    }
}

/// `Keg#elisp_installed?` (`Keg::ELISP_EXTENSIONS`).
fn elisp_installed(keg: &Keg) -> bool {
    let dir = keg.path.join("share/emacs/site-lisp").join(&keg.name);
    children(&dir)
        .iter()
        .any(|n| n.ends_with(".el") || n.ends_with(".elc"))
}

fn children(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().to_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// `Caveats#service_caveats`.
///
/// DIFFERENCE: `Utils::Service.running?` asks `launchctl`. This runs for every
/// `info`, which must not spawn processes, so the service counts as running
/// when `brew services start` has put its file in place.
pub fn service_caveats(cfg: &Config, formula: &FormulaEntry) -> Option<String> {
    let def = ServiceDef::from_formula(cfg, formula)?;
    let started = plist_labels(formula).iter().any(|label| {
        [launchd::user_path(cfg), launchd::boot_path()]
            .iter()
            .any(|dir| dir.join(format!("{label}.plist")).exists())
    });
    service_text(cfg, formula, &def, started)
}

fn service_text(
    cfg: &Config,
    formula: &FormulaEntry,
    def: &ServiceDef,
    started: bool,
) -> Option<String> {
    let has_command = !def.command(cfg).is_empty();
    if !has_command && !started {
        return None;
    }
    let full_name = formula.full_name();
    let sudo = if def.require_root { "sudo " } else { "" };
    let mut lines = if started {
        vec![
            format!("To restart {full_name} after an upgrade:"),
            format!("  {sudo}brew services restart {full_name}"),
        ]
    } else {
        let when = if def.require_root { "startup" } else { "login" };
        vec![
            format!("To start {full_name} now and restart at {when}:"),
            format!("  {sudo}brew services start {full_name}"),
        ]
    };
    if has_command {
        lines.push(format!(
            "To start {full_name} without a background service, run:"
        ));
        lines.push(format!("  {}", def.manual_command(cfg)));
    }
    Some(format!("{}\n", lines.join("\n")))
}

/// `which(name, ORIGINAL_PATHS)`: look the tool up on `PATH`.
fn which(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keg::Keg;

    fn keg_with(root: &Path, dirs: &[&str]) -> (Config, Keg) {
        let cfg = Config::for_test(root);
        let keg = Keg::new(&cfg, "demo", "1.0");
        for d in dirs {
            std::fs::create_dir_all(keg.path.join(d)).unwrap();
        }
        std::fs::create_dir_all(&keg.path).unwrap();
        (cfg, keg)
    }

    #[test]
    fn service_block_offers_brew_services_and_the_manual_command() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        let mut formula = FormulaEntry {
            name: "demo".into(),
            service_run_args: vec![serde_json::json!([
                "$HOMEBREW_PREFIX/opt/demo/bin/demod",
                "--config",
                "$HOMEBREW_PREFIX/etc/demo.conf"
            ])],
            ..Default::default()
        };
        let text = service_caveats(&cfg, &formula).unwrap();
        assert_eq!(
            text,
            format!(
                "To start demo now and restart at login:\n  \
                 brew services start demo\n\
                 To start demo without a background service, run:\n  \
                 {prefix}/opt/demo/bin/demod --config {prefix}/etc/demo.conf\n",
                prefix = cfg.prefix.display()
            )
        );

        // `require_root` switches to the daemon wording.
        formula.service_args = vec![serde_json::json!([":require_root", true])];
        let text = service_caveats(&cfg, &formula).unwrap();
        assert!(
            text.starts_with(
                "To start demo now and restart at startup:\n  sudo brew services start demo\n"
            ),
            "{text}"
        );

        // `brew services start` has put the plist in place.
        let agents = launchd::user_path(&cfg);
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("homebrew.mxcl.demo.plist"), "").unwrap();
        let text = service_caveats(&cfg, &formula).unwrap();
        assert!(
            text.starts_with(
                "To restart demo after an upgrade:\n  sudo brew services restart demo\n"
            ),
            "{text}"
        );

        // A formula with no runnable service says nothing.
        let plain = FormulaEntry {
            name: "demo".into(),
            ..Default::default()
        };
        assert_eq!(service_caveats(&cfg, &plain), None);
    }

    #[test]
    fn keg_only_block_lists_the_paths_that_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg, keg) = keg_with(tmp.path(), &["bin", "lib", "include"]);
        let formula = FormulaEntry {
            name: "demo".into(),
            keg_only_args: vec![serde_json::json!(":versioned_formula")],
            ..Default::default()
        };
        let zsh = Shell::new("/bin/zsh", "/nonexistent", None);
        let text = keg_only_text_for(&zsh, &cfg, &formula, &keg, false, false).unwrap();
        assert!(
            text.starts_with(&format!(
                "demo is keg-only because it is an alternate version of another formula.\n\
                 It is not symlinked into {prefix} by default.\n\n\
                 To put demo first in your PATH, run:\n  \
                 printf '%s\\n' export\\ PATH\\={prefix}/opt/demo/bin:\\$PATH >> ~/.zshrc\n\n\
                 If compilers cannot find demo, set:\n  \
                 export LDFLAGS=-L{prefix}/opt/demo/lib\n  \
                 export CPPFLAGS=-I{prefix}/opt/demo/include\n",
                prefix = cfg.prefix.display()
            )),
            "{text}"
        );
        // `brew link` asks for the hints alone.
        let hints = keg_only_text_for(&zsh, &cfg, &formula, &keg, false, true).unwrap();
        assert!(hints.starts_with("\nTo put demo first"), "{hints}");
        // A linked keg gets no keg-only caveat at all.
        std::fs::create_dir_all(cfg.linked_kegs()).unwrap();
        assert_eq!(keg_only_text(&cfg, &formula, &keg, true, false), None);
    }

    #[test]
    fn completions_are_reported_from_the_keg() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg, keg) = keg_with(tmp.path(), &["share/zsh/site-functions"]);
        std::fs::write(keg.path.join("share/zsh/site-functions/_demo"), "#compdef").unwrap();
        let formula = FormulaEntry {
            name: "demo".into(),
            ..Default::default()
        };
        // Only assert when a zsh is on PATH, which is the macOS default. The
        // shell list is explicit so the caller's `$SHELL` cannot narrow it.
        if which("zsh").is_some() {
            let notes = completions_and_elisp_for_shells(&cfg, &formula, &keg, &["zsh"]);
            assert!(
                notes.iter().any(
                    |n| n.starts_with("zsh completions have been installed to:\n  ")
                        && n.contains("share/zsh/site-functions")
                ),
                "{notes:?}"
            );
        }
    }

    #[test]
    fn formula_caveats_expand_placeholders() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg, keg) = keg_with(tmp.path(), &[]);
        let formula = FormulaEntry {
            name: "demo".into(),
            caveats: Some("Config goes in $HOMEBREW_PREFIX/etc and #{opt_prefix}/share.".into()),
            ..Default::default()
        };
        let text = formula_caveats(&cfg, &formula, &keg).unwrap();
        assert_eq!(
            text,
            format!(
                "Config goes in {}/etc and {}/share.",
                cfg.prefix.display(),
                cfg.opt_record("demo").display()
            )
        );
    }

    /// An executable at `dir/name`, creating `dir`.
    fn executable(dir: &Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn commands_found_elsewhere_first_are_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let (cfg, keg) = keg_with(tmp.path(), &[]);
        executable(&keg.path.join("bin"), "demo");
        executable(&keg.path.join("bin"), "only-here");
        std::fs::create_dir_all(cfg.prefix.join("opt")).unwrap();
        std::os::unix::fs::symlink(&keg.path, cfg.opt_record("demo")).unwrap();
        let mut formula = FormulaEntry {
            name: "demo".into(),
            versioned_formulae: vec!["demo@1".into()],
            ..Default::default()
        };

        let other = tmp.path().join("other");
        executable(&other, "demo");
        let own = cfg.opt_record("demo").join("bin");
        // The formula's own copy comes first: nothing is shadowed.
        assert!(shadowed_in(&cfg, &formula, &[own.clone(), other.clone()]).is_empty());
        let found = shadowed_in(&cfg, &formula, &[other.clone(), own.clone()]);
        assert_eq!(found, vec![("demo".to_string(), other.join("demo"))]);
        assert_eq!(
            shadowed_text(&cfg, &formula, found).unwrap(),
            format!(
                "Your shell uses these commands from {} instead of demo's:\ndemo\n",
                other.display()
            )
        );

        // A keg-only formula is off PATH anyway; only a sibling version counts.
        formula.keg_only_args = vec![serde_json::json!(":versioned_formula")];
        assert!(shadowed_in(&cfg, &formula, std::slice::from_ref(&other)).is_empty());
        let sibling = cfg.cellar.join("demo@1/1.5/bin");
        executable(&sibling, "demo");
        let found = shadowed_in(&cfg, &formula, std::slice::from_ref(&sibling));
        assert_eq!(
            shadowed_text(&cfg, &formula, found).unwrap(),
            format!(
                "Your shell uses these linked demo@1 commands from {} instead of demo's:\ndemo\n\
                 Run `brew link demo` to switch to this version.\n",
                sibling.display()
            )
        );
    }
}

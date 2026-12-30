//! `uninstall`/`remove`/`rm` for formulae.
//!
//! Ports `Homebrew::Uninstall.uninstall_kegs` (`uninstall.rb`), the dependents
//! check of `InstalledDependents.find_some_installed_dependents` with
//! `DependentsMessage#output` (`docs/COMPAT.md` 9) and `Keg#uninstall`
//! (`keg/removal.rb`).

use std::collections::BTreeMap;
use std::path::Path;

use crate::api::index::Index;
use crate::config::Config;
use crate::deps;
use crate::error::{Error, Result};
use crate::keg::installed::{is_pinned, pin_record};
use crate::keg::link::{LinkOptions, rack_aliases, remove_records, unlink};
use crate::keg::{self, Keg};
use crate::model::FormulaEntry;
use crate::ops::outdated::outdated_kegs_for;
use crate::output;
use crate::resolve::{self, to_sentence};

#[derive(Debug, Clone, Default)]
pub struct UninstallOptions {
    pub force: bool,
    pub ignore_dependencies: bool,
    pub dry_run: bool,
}

/// The kegs named formulae mean: `NamedArgs#to_kegs` with `--force`, else
/// `NamedArgs#to_default_kegs`. Formulae with no keg come back as errors.
///
/// The entries decide which rack each reference means, so `user/repo/jq` never
/// removes a core `jq`; a formula that is no longer in the API resolves from
/// its own keg (`FromKegLoader`).
#[allow(clippy::type_complexity)]
pub fn select_kegs(
    cfg: &Config,
    index: &Index,
    targets: &[FormulaEntry],
    force: bool,
) -> Result<(Vec<(String, Vec<Keg>)>, Vec<Error>)> {
    let mut racks: Vec<(String, Vec<Keg>)> = Vec::new();
    let mut missing = Vec::new();
    for target in targets {
        let name = canonical_installed_name(cfg, index, target);
        let kegs = keg::installed_kegs(cfg, &name);
        if kegs.is_empty() {
            missing.push(Error::user(format!(
                "No such keg: {}",
                cfg.rack(&target.name).display()
            )));
            continue;
        }
        if racks.iter().any(|(rack, _)| *rack == name) {
            continue;
        }
        let selected = if force {
            kegs
        } else {
            // `default_kegs`: the linked keg, else the only installed one.
            // `linked_keg` canonicalises, which would leave the keg path
            // outside `$CELLAR` when the prefix itself sits behind a symlink;
            // rebuild it under the configured Cellar so `unlink` recognises
            // the prefix links as its own.
            match keg::linked_keg(cfg, &name).map(|k| Keg::new(cfg, &name, &k.version.to_string()))
            {
                Some(linked) => vec![linked],
                None if kegs.len() == 1 => kegs,
                None => {
                    let versions: Vec<String> =
                        kegs.iter().map(|k| k.version.to_string()).collect();
                    return Err(Error::user(format!(
                        "{name} has multiple installed versions: {}\nRun `brew uninstall --force {name}` to remove them all.",
                        versions.join(", ")
                    )));
                }
            }
        };
        racks.push((name, selected));
    }
    Ok((racks, missing))
}

/// `Uninstall.uninstall_kegs`: uninstall the kegs of each rack and return the
/// ones that went (or, with `dry_run`, would go).
///
/// A pinned formula is reported and skipped. `named` is what the user typed,
/// for the hint of the dependents message, and `casks` are the tokens that are
/// uninstalled in the same run.
pub fn uninstall_kegs(
    cfg: &Config,
    index: &Index,
    racks: &[(String, Vec<Keg>)],
    casks: &[String],
    named: &[String],
    opts: &UninstallOptions,
) -> Result<Vec<Keg>> {
    if !opts.ignore_dependencies && !cfg.no_installed_dependents_check {
        let kegs: Vec<Keg> = racks.iter().flat_map(|(_, k)| k.clone()).collect();
        check_for_dependents(cfg, index, &kegs, casks, named)?;
    }

    let mut gone = Vec::new();
    let result = uninstall_racks(cfg, index, racks, opts, &mut gone);
    if !opts.dry_run {
        remove_broken_rack_links(cfg);
    }
    result.map(|()| gone)
}

fn uninstall_racks(
    cfg: &Config,
    index: &Index,
    racks: &[(String, Vec<Keg>)],
    opts: &UninstallOptions,
    gone: &mut Vec<Keg>,
) -> Result<()> {
    for (name, kegs) in racks {
        let rack = cfg.rack(name);
        let entry = resolve::resolve_rack(cfg, index, name, false)
            .ok()
            .map(|(entry, _)| entry);
        if opts.force {
            if opts.dry_run {
                for k in kegs {
                    remove_keg(cfg, index, k, true)?;
                    gone.push(k.clone());
                }
                continue;
            }
            // `--force` deletes every keg in the rack, so it needs the rack's
            // lock just as much as the single-keg path does.
            let _lock = keg::lock::lock_formula(cfg, name)?;
            let (files, bytes) = keg::disk_usage(&rack);
            println!(
                "Uninstalling {}... ({})",
                rack.file_name().unwrap_or_default().to_string_lossy(),
                crate::cli::fmt::abv(files, bytes)
            );
            for k in kegs {
                remove_keg(cfg, index, k, false)?;
                gone.push(k.clone());
            }
            remove_pin(cfg, entry.as_ref(), name);
            let _ = std::fs::remove_dir(&rack);
            continue;
        }

        let pinned = match &entry {
            Some(entry) => is_pinned(cfg, entry).then(|| entry.full_name()),
            None => keg::is_pinned(cfg, name).then(|| name.clone()),
        };
        if let Some(pinned) = pinned {
            output::onoe(&format!(
                "{pinned} is pinned. You must unpin it to uninstall."
            ));
            continue;
        }
        for (i, k) in kegs.iter().enumerate() {
            if opts.dry_run {
                remove_keg(cfg, index, k, true)?;
                gone.push(k.clone());
                continue;
            }
            let _lock = keg::lock::lock_formula(cfg, name)?;
            let (files, bytes) = keg::disk_usage(&k.path);
            println!(
                "Uninstalling {}... ({})",
                k.path.display(),
                crate::cli::fmt::abv(files, bytes)
            );
            remove_keg(cfg, index, k, false)?;
            gone.push(k.clone());
            // Only after the last keg, so versions about to be uninstalled
            // are not listed.
            if i + 1 == kegs.len() {
                report_remaining_files(cfg, index, entry.as_ref(), name);
            }
        }
    }
    Ok(())
}

/// `Uninstall.report_remaining_files`: other versions and configuration files.
fn report_remaining_files(cfg: &Config, index: &Index, entry: Option<&FormulaEntry>, name: &str) {
    remove_pin(cfg, entry, name);
    let mut remaining = keg::installed_kegs(cfg, name);
    remaining.sort_by(Keg::cmp_scheme_and_version);
    if remaining.is_empty() {
        let _ = std::fs::remove_dir(cfg.rack(name));
    } else {
        let versions: Vec<String> = remaining.iter().map(|k| k.version.to_string()).collect();
        println!(
            "{name} {} {} still installed.\nTo remove all versions, run:\n  brew uninstall --force {name}",
            to_sentence(&versions, "and"),
            if versions.len() == 1 { "is" } else { "are" }
        );
    }

    let Some(entry) = entry else { return };
    let etc = cfg.prefix.join("etc");
    let own: Vec<String> = match etc.join(&entry.name) {
        pkgetc if pkgetc.exists() => walkdir::WalkDir::new(&pkgetc)
            .into_iter()
            .flatten()
            .map(|e| e.path().display().to_string())
            .collect(),
        _ => vec![],
    };
    if !own.is_empty() {
        warn_about_config_files(
            &own,
            &format!("The following {} configuration files", entry.name),
        );
    }
    let maybe: Vec<String> = possible_config_files(index, &etc, &entry.name)
        .into_iter()
        .filter(|path| !own.contains(path))
        .collect();
    if !maybe.is_empty() {
        warn_about_config_files(
            &maybe,
            &format!(
                "The following may be {} configuration files and",
                entry.name
            ),
        );
    }
}

/// `$PREFIX/etc/<name without @version>*`, except what is named after another
/// formula.
fn possible_config_files(index: &Index, etc: &Path, name: &str) -> Vec<String> {
    let unversioned = match name.split_once('@') {
        Some((base, version)) if !version.is_empty() => base,
        _ => name,
    };
    let Ok(entries) = std::fs::read_dir(etc) else {
        return vec![];
    };
    entries
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_str()?.to_string();
            if !file.starts_with(unversioned) {
                return None;
            }
            // `File.basename(path, ".*")` drops the extension of a file only.
            let stem = match Path::new(&file).file_stem().and_then(|s| s.to_str()) {
                Some(stem) if !e.path().is_dir() => stem.to_string(),
                _ => file.clone(),
            };
            (!index.has_formula(&stem)).then(|| e.path().display().to_string())
        })
        .collect()
}

fn warn_about_config_files(paths: &[String], description: &str) {
    let mut paths = paths.to_vec();
    paths.sort();
    paths.dedup();
    println!();
    output::opoo(&format!(
        "{description} have not been removed.\nIf desired, remove them manually with `rm -rf`:\n  {}",
        paths.join("\n  ")
    ));
}

/// Deleting `Cellar/newname` breaks a `Cellar/oldname` link to it.
fn remove_broken_rack_links(cfg: &Config) {
    let Ok(entries) = std::fs::read_dir(&cfg.cellar) else {
        return;
    };
    for path in entries.flatten().map(|e| e.path()) {
        if path.is_symlink() && !path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `Uninstall.uninstall_keg`: `Keg#unlink`, then `Keg#uninstall`, which removes
/// the keg directory and every record pointing at it. A dry run lists the links
/// it would remove.
fn remove_keg(cfg: &Config, index: &Index, keg: &Keg, dry_run: bool) -> Result<()> {
    if dry_run {
        println!("Would uninstall {} {}", keg.name, keg.version);
        let options = LinkOptions {
            dry_run: true,
            ..Default::default()
        };
        unlink(cfg, keg, options)?;
        return Ok(());
    }
    let aliases = rack_aliases(cfg, &keg.name);
    let oldnames = index
        .formula(&keg.name)
        .map(|e| e.oldnames)
        .unwrap_or_default();

    let _ = unlink(cfg, keg, LinkOptions::default());
    std::fs::remove_dir_all(&keg.path).map_err(|e| {
        Error::user(format!(
            "Could not remove {} keg! Do so manually:\n  sudo rm -rf {}\n({e})",
            keg.name,
            keg.path.display()
        ))
    })?;
    remove_records(cfg, keg, &aliases, &oldnames)?;
    Ok(())
}

/// `Uninstall.rm_pin`.
fn remove_pin(cfg: &Config, entry: Option<&FormulaEntry>, name: &str) {
    let record = match entry {
        Some(entry) => pin_record(cfg, entry),
        None => cfg.pinned_record(name),
    };
    if record.is_symlink() {
        let _ = std::fs::remove_file(&record);
    }
    let _ = std::fs::remove_dir(cfg.pinned_kegs());
}

/// The rack a resolved formula lives in: its own name, or the alias, rename or
/// oldname the keg was installed under (`Formula#possible_names`).
fn canonical_installed_name(cfg: &Config, index: &Index, formula: &FormulaEntry) -> String {
    let bare = formula.name.clone();
    if cfg.rack(&bare).is_dir() {
        return bare;
    }
    for oldname in &formula.oldnames {
        if cfg.rack(oldname).is_dir() {
            return oldname.clone();
        }
    }
    if let Some(target) = index.formula_alias(&bare)
        && cfg.rack(&target).is_dir()
    {
        return target;
    }
    if let Some(target) = index.formula_rename(&bare)
        && cfg.rack(&target).is_dir()
    {
        return target;
    }
    bare
}

// ------------------------------------------------------------- dependents

/// `Uninstall.check_for_dependents!`: refuse to remove what something that
/// stays installed needs to run, or needs to be built again.
fn check_for_dependents(
    cfg: &Config,
    index: &Index,
    kegs: &[Keg],
    casks: &[String],
    named: &[String],
) -> Result<()> {
    if let Some((required, dependents)) = find_installed_dependents(cfg, index, kegs, casks) {
        let commands = commands_to_drop_dependencies(cfg, index, &required, &dependents);
        return Err(Error::user(dependents_message(
            &required,
            &dependents,
            named,
            false,
            &commands,
        )));
    }
    if let Some((required, dependents)) =
        super::autoremove::find_installed_build_dependents(cfg, index, kegs)?
    {
        return Err(Error::user(dependents_message(
            &required,
            &dependents,
            named,
            true,
            &[],
        )));
    }
    Ok(())
}

/// `InstalledDependents.find_some_installed_dependents`: the kegs from `kegs`
/// that something still installed needs, and the names of those dependents.
///
/// A formula only misses a dependency once its opt link is gone, so for them an
/// older version that is not opt-linked is never required. `casks` are the
/// tokens that are uninstalled in the same run.
pub fn find_installed_dependents(
    cfg: &Config,
    index: &Index,
    kegs: &[Keg],
    casks: &[String],
) -> Option<(Vec<Keg>, Vec<String>)> {
    let mut required: BTreeMap<String, Keg> = BTreeMap::new();
    let mut dependents: Vec<String> = Vec::new();
    let mut require = |dependent: &str, needs: &[String], opt_only: bool| {
        let mut needed_any = false;
        for keg in kegs {
            if needs.contains(&keg.name) && (!opt_only || keg.is_optlinked(cfg)) {
                required.insert(keg.name.clone(), keg.clone());
                needed_any = true;
            }
        }
        if needed_any {
            dependents.push(dependent.to_string());
        }
    };

    for name in keg::installed_formula_names(cfg) {
        if kegs.iter().any(|k| k.name == name) {
            continue;
        }
        let Some(latest) = keg::latest_keg(cfg, &name) else {
            continue;
        };
        let recorded: Vec<String> = latest
            .receipt()
            .map(|r| {
                r.runtime_dependency_names()
                    .into_iter()
                    .map(|f| deps::short_name(f).to_string())
                    .collect()
            })
            .unwrap_or_default();
        let needs: Vec<String> = if recorded.is_empty() {
            deps::recursive_dependency_names(index, &name, deps::DepOptions::default())
        } else {
            recorded
        };
        require(&name, &needs, true);
    }

    // Installed casks count as dependents too, including those from a tap the
    // index does not carry.
    for (token, needs) in deps::installed_cask_dependencies(cfg, index) {
        if !casks.contains(&token) {
            require(&token, &needs, false);
        }
    }

    if required.is_empty() || dependents.is_empty() {
        return None;
    }
    dependents.sort();
    dependents.dedup();
    Some((required.into_values().collect(), dependents))
}

/// `InstalledDependents.commands_to_drop_dependencies`: the commands after
/// which none of `dependents` needs `required` any more.
///
/// That is only possible when every dependent is a formula whose newer version
/// no longer declares the dependency; otherwise there is nothing to suggest.
fn commands_to_drop_dependencies(
    cfg: &Config,
    index: &Index,
    required: &[Keg],
    dependents: &[String],
) -> Vec<String> {
    let wanted = |names: Vec<String>| -> Vec<String> {
        names
            .into_iter()
            .filter(|n| required.iter().any(|k| k.name == *n))
            .collect()
    };
    let mut names = Vec::new();
    let mut pinned = Vec::new();
    for dependent in dependents {
        let Ok((entry, _)) = resolve::resolve_rack(cfg, index, dependent, true) else {
            return vec![];
        };
        let Ok(declared) =
            deps::recursive_dependencies(cfg, index, &entry, deps::DepOptions::default())
        else {
            return vec![];
        };
        if !wanted(declared.into_iter().map(|f| f.name).collect()).is_empty()
            || entry.disable_args.is_some()
            || outdated_kegs_for(cfg, &entry).is_empty()
        {
            return vec![];
        }
        if is_pinned(cfg, &entry) {
            pinned.push(entry.full_name());
        }
        names.push(entry.full_name());
    }
    let mut commands = Vec::new();
    for (command, mut names) in [("unpin", pinned), ("upgrade", names)] {
        names.sort();
        names.dedup();
        if !names.is_empty() {
            commands.push(format!("brew {command} {}", names.join(" ")));
        }
    }
    commands
}

/// `DependentsMessage#output` (`docs/COMPAT.md` 9). `build` says that the
/// dependents need the kegs to be built, not to run.
pub fn dependents_message(
    required: &[Keg],
    dependents: &[String],
    named: &[String],
    build: bool,
    commands: &[String],
) -> String {
    let paths: Vec<String> = required
        .iter()
        .map(|k| k.path.display().to_string())
        .collect();
    let one = required.len() == 1;
    let hint = if commands.is_empty() {
        String::new()
    } else {
        format!(
            "To stop the dependents below from requiring {}, run:\n  {}\n",
            if one { "it" } else { "them" },
            commands.join("\n  ")
        )
    };
    format!(
        "Refusing to uninstall {}\nbecause {} required {} {}, which {} currently installed.\n{hint}You can override this and force removal with:\n  brew uninstall --ignore-dependencies {}",
        to_sentence(&paths, "and"),
        if one { "it is" } else { "they are" },
        if build { "to build" } else { "by" },
        to_sentence(dependents, "and"),
        if dependents.len() == 1 { "is" } else { "are" },
        named.join(" ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keg(path: &str) -> Keg {
        Keg {
            name: path.rsplit('/').nth(1).unwrap_or("x").to_string(),
            version: crate::version::PkgVersion::parse(path.rsplit('/').next().unwrap_or("1")),
            path: std::path::PathBuf::from(path),
        }
    }

    #[test]
    fn dependents_block_matches_compat_9() {
        let message = dependents_message(
            &[keg("/opt/homebrew/Cellar/oniguruma/6.9.10")],
            &["jq".to_string()],
            &["oniguruma".to_string()],
            false,
            &[],
        );
        assert_eq!(
            message,
            "Refusing to uninstall /opt/homebrew/Cellar/oniguruma/6.9.10\n\
             because it is required by jq, which is currently installed.\n\
             You can override this and force removal with:\n  \
             brew uninstall --ignore-dependencies oniguruma"
        );
    }

    #[test]
    fn several_dependents_are_joined_with_and() {
        let message = dependents_message(
            &[keg("/p/Cellar/a/1"), keg("/p/Cellar/b/2")],
            &["x".to_string(), "y".to_string(), "z".to_string()],
            &["a".to_string(), "b".to_string()],
            false,
            &[],
        );
        assert!(
            message.starts_with("Refusing to uninstall /p/Cellar/a/1 and /p/Cellar/b/2\nbecause they are required by x, y and z, which are currently installed."),
            "{message}"
        );
        assert!(message.ends_with("brew uninstall --ignore-dependencies a b"));
    }
}

//! `autoremove`: uninstall formulae that were only installed as a dependency
//! and that nothing needs any more.
//!
//! Port of `Cleanup.autoremove` (`cleanup/autoremove.rb`),
//! `Utils::Autoremove` (`utils/autoremove.rb`) and the dependency queries of
//! `InstalledDependents` (`installed_dependents.rb`). `uninstall` and `cleanup`
//! end with it, unless `HOMEBREW_NO_AUTOREMOVE` is set.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::Value;

use crate::api::index::Index;
use crate::config::Config;
use crate::deps::{self, DepOptions, short_name};
use crate::error::{Error, Result};
use crate::keg::installed::{any_installed_keg, installed_kegs, is_pinned, possible_names};
use crate::keg::{self, Keg};
use crate::model::FormulaEntry;
use crate::ops::plan::pour_bottle_unsatisfied_reason;
use crate::ops::uninstall::{self, UninstallOptions};
use crate::output;
use crate::resolve;

/// The parts of a receipt that decide whether a formula is still needed.
#[derive(Debug, Clone, Default)]
struct Tab {
    as_dependency: bool,
    poured_from_bottle: bool,
    /// Short names, or `None` when the receipt does not list any.
    runtime_dependencies: Option<Vec<String>>,
}

impl Tab {
    /// Read leniently, as `Tab.from_file` does: receipts of old Homebrew
    /// versions lack keys that today's writer always sets. A receipt that is
    /// not JSON is an error, because guessing here deletes software.
    fn read(keg: &Keg) -> Result<Tab> {
        let path = keg.receipt_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) if !text.trim().is_empty() => text,
            Ok(_) => return Ok(Tab::default()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Tab::default()),
            Err(e) => return Err(Error::user(format!("Cannot read {}: {e}", path.display()))),
        };
        let receipt: Value = serde_json::from_str(&text)
            .map_err(|e| Error::user(format!("Cannot parse {}: {e}", path.display())))?;
        let flag = |key: &str| receipt.get(key).and_then(Value::as_bool);
        Ok(Tab {
            as_dependency: flag("installed_on_request") == Some(false),
            poured_from_bottle: flag("poured_from_bottle") == Some(true),
            runtime_dependencies: receipt
                .get("runtime_dependencies")
                .and_then(Value::as_array)
                .map(|deps| {
                    deps.iter()
                        .filter_map(|d| d.get("full_name")?.as_str())
                        .map(|full| short_name(full).to_string())
                        .collect()
                }),
        })
    }
}

/// One installed formula with what its receipt records.
#[derive(Debug, Clone)]
pub struct Installed {
    pub entry: FormulaEntry,
    names: Vec<String>,
    keg: Option<Keg>,
    tab: Tab,
    /// The definition could be read. Without it the formula still needs its
    /// dependencies, but nothing is known that would allow removing it.
    readable: bool,
}

impl Installed {
    fn is_any_of(&self, names: &HashSet<String>) -> bool {
        self.names.iter().any(|n| names.contains(n))
    }

    /// `Formula#installed_runtime_dependency_names`.
    fn runtime_dependency_names(&self, cfg: &Config, index: &Index) -> Vec<String> {
        self.tab.runtime_dependencies.clone().unwrap_or_else(|| {
            deps::recursive_dependency_references(cfg, index, &self.entry, DepOptions::default())
        })
    }

    /// Whether the next install or upgrade pours a bottle.
    fn pours_bottle(&self, cfg: &Config, tab: &Tab) -> bool {
        tab.poured_from_bottle
            && self.entry.bottle_checksum.is_some()
            && pour_bottle_unsatisfied_reason(cfg, &self.entry).is_none()
    }

    fn build_dependencies(&self) -> Vec<String> {
        let options = DepOptions {
            include_build: true,
            ..Default::default()
        };
        deps::direct_dependencies(&self.entry, options, true)
            .into_iter()
            .chain(self.entry.head_dependencies())
            .filter(|d| d.is_build())
            .map(|d| d.name)
            .collect()
    }
}

/// `Formula.installed`, keeping racks whose formula cannot be read.
pub fn installed_formulae(cfg: &Config, index: &Index) -> Result<Vec<Installed>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for rack in keg::installed_formula_names(cfg) {
        let (entry, readable) = match resolve::resolve_rack(cfg, index, &rack, false) {
            Ok((entry, _)) => (entry, true),
            Err(_) => match resolve::formula_from_installed_keg(cfg, &rack) {
                Some(entry) => (entry, false),
                None => continue,
            },
        };
        if !seen.insert(entry.name.clone()) {
            continue;
        }
        let keg = any_installed_keg(cfg, &entry);
        let tab = keg.as_ref().map(Tab::read).transpose()?.unwrap_or_default();
        out.push(Installed {
            names: possible_names(&entry),
            entry,
            keg,
            tab,
            readable,
        });
    }
    Ok(out)
}

/// `InstalledDependents.build_dependents_by_name`: the build dependencies to
/// keep, each with the formulae that need it.
///
/// A formula built from source, or one that has no usable bottle, needs its
/// build dependencies again for its next upgrade. A build dependency that was
/// itself built from source is always kept, since it takes long to rebuild.
fn build_dependents_by_name(
    cfg: &Config,
    index: &Index,
    formulae: &[Installed],
    installed: &[Installed],
    removed: &[Keg],
) -> Result<BTreeMap<String, Vec<String>>> {
    let is_removed = |keg: &Keg| removed.iter().any(|r| r.path == keg.path);
    let from_source: HashSet<&String> = installed
        .iter()
        .filter(|f| !f.tab.poured_from_bottle)
        .flat_map(|f| &f.names)
        .collect();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for formula in formulae {
        // Read the receipt that is left once the kegs in `removed` are gone.
        let tab = match &formula.keg {
            Some(keg) if is_removed(keg) => installed_kegs(cfg, &formula.entry)
                .iter()
                .rfind(|k| !is_removed(k))
                .map(Tab::read)
                .transpose()?
                .unwrap_or_default(),
            _ => formula.tab.clone(),
        };
        let pours_bottle = formula.pours_bottle(cfg, &tab);
        for reference in formula.build_dependencies() {
            if pours_bottle && !from_source.contains(&short_name(&reference).to_string()) {
                continue;
            }
            let name = resolve::resolve_dependency(cfg, index, &reference, &formula.entry)
                .map(|f| f.name)
                .unwrap_or_else(|_| short_name(&reference).to_string());
            dependents
                .entry(name)
                .or_default()
                .push(formula.entry.name.clone());
        }
    }
    Ok(dependents)
}

/// `InstalledDependents.names_of_dependencies_to_keep`.
fn names_to_keep(
    cfg: &Config,
    index: &Index,
    formulae: &[Installed],
    installed: &[Installed],
) -> Result<HashSet<String>> {
    let mut names: HashSet<String> =
        build_dependents_by_name(cfg, index, formulae, installed, &[])?
            .into_keys()
            .collect();
    for formula in formulae {
        names.extend(formula.runtime_dependency_names(cfg, index));
    }
    Ok(names)
}

fn without(formulae: &[Installed], names: &BTreeSet<String>) -> Vec<Installed> {
    formulae
        .iter()
        .filter(|f| !names.contains(&f.entry.name))
        .cloned()
        .collect()
}

/// `Cleanup.autoremovable_formulae`.
///
/// `removed_kegs` and `removed_casks` are what a dry-run `uninstall` would
/// have removed by now.
pub fn autoremovable_formulae(
    cfg: &Config,
    index: &Index,
    removed_kegs: &[Keg],
    removed_casks: &[String],
) -> Result<Vec<FormulaEntry>> {
    let mut installed = installed_formulae(cfg, index)?;
    if !removed_kegs.is_empty() {
        installed.retain(|f| {
            installed_kegs(cfg, &f.entry)
                .iter()
                .any(|k| !removed_kegs.iter().any(|r| r.path == k.path))
        });
    }

    // `HOMEBREW_NO_CLEANUP_FORMULAE` protects the formulae it lists and what
    // they need.
    let protected = cfg.no_cleanup_formulae();
    let mut skip: BTreeSet<String> = BTreeSet::new();
    for formula in &installed {
        if skips_cleanup(&formula.entry, &protected) {
            skip.insert(formula.entry.name.clone());
            let needed: HashSet<String> = formula
                .runtime_dependency_names(cfg, index)
                .into_iter()
                .collect();
            skip.extend(
                installed
                    .iter()
                    .filter(|f| f.is_any_of(&needed))
                    .map(|f| f.entry.name.clone()),
            );
        }
    }

    // `unused_formulae_with_no_formula_dependents`: drop the unused leaves,
    // then the ones that become leaves, until none are left.
    let mut remaining = without(&installed, &skip);
    let mut unused: BTreeSet<String> = BTreeSet::new();
    loop {
        let keep = names_to_keep(cfg, index, &remaining, &remaining)?;
        let leaves: BTreeSet<String> = remaining
            .iter()
            .filter(|f| f.readable && f.tab.as_dependency && !f.is_any_of(&keep))
            .map(|f| f.entry.name.clone())
            .collect();
        if leaves.is_empty() {
            break;
        }
        remaining = without(&remaining, &leaves);
        unused.extend(leaves);
    }

    // `cask_dependent_formula_names`.
    let mut cask_needs: HashSet<String> = HashSet::new();
    for (token, names) in deps::installed_cask_dependencies(cfg, index) {
        if removed_casks.contains(&token) {
            continue;
        }
        for name in names {
            let direct = HashSet::from([name]);
            for formula in installed.iter().filter(|f| f.is_any_of(&direct)) {
                cask_needs.extend(formula.runtime_dependency_names(cfg, index));
            }
            cask_needs.extend(direct);
        }
    }

    // Uninstalling skips pinned formulae, so they stay and keep their
    // dependencies.
    let mut removable: BTreeSet<String> = installed
        .iter()
        .filter(|f| unused.contains(&f.entry.name))
        .filter(|f| !f.is_any_of(&cask_needs) && !is_pinned(cfg, &f.entry))
        .map(|f| f.entry.name.clone())
        .collect();

    // `formulae_safe_to_remove`: keep the dependencies of everything that
    // stays installed, including earlier candidates.
    loop {
        let staying = without(&installed, &removable);
        let keep = names_to_keep(cfg, index, &staying, &installed)?;
        let before = removable.len();
        for formula in installed.iter().filter(|f| f.is_any_of(&keep)) {
            removable.remove(&formula.entry.name);
        }
        if removable.len() == before {
            break;
        }
    }

    Ok(installed
        .into_iter()
        .filter(|f| removable.contains(&f.entry.name))
        .map(|f| f.entry)
        .collect())
}

/// `Cleanup.skip_clean_formula?`.
pub fn skips_cleanup(entry: &FormulaEntry, protected: &[String]) -> bool {
    protected
        .iter()
        .any(|name| *name == entry.name || entry.aliases.contains(name))
}

/// `Cleanup.autoremove`.
pub fn autoremove(
    cfg: &Config,
    index: &Index,
    dry_run: bool,
    removed_kegs: &[Keg],
    removed_casks: &[String],
) -> Result<()> {
    let removable = autoremovable_formulae(cfg, index, removed_kegs, removed_casks)?;
    if removable.is_empty() {
        return Ok(());
    }
    let mut names: Vec<String> = removable.iter().map(FormulaEntry::full_name).collect();
    names.sort();
    output::ohai(&format!(
        "{} {} unneeded {}:",
        if dry_run {
            "Would autoremove"
        } else {
            "Autoremoving"
        },
        names.len(),
        if names.len() == 1 {
            "formula"
        } else {
            "formulae"
        }
    ));
    println!("{}", names.join("\n"));
    if dry_run {
        return Ok(());
    }

    // Every version that is known not to be installed on request goes,
    // including the ones under an old name or an alias.
    let mut racks: BTreeMap<String, Vec<Keg>> = BTreeMap::new();
    for entry in &removable {
        for keg in installed_kegs(cfg, entry) {
            if keg.installed_as_dependency() && resolve::keg_belongs_to(cfg, index, &keg, entry) {
                racks.entry(keg.name.clone()).or_default().push(keg);
            }
        }
    }
    let racks: Vec<(String, Vec<Keg>)> = racks
        .into_iter()
        .map(|(name, mut kegs)| {
            kegs.sort_by(Keg::cmp_scheme_and_version);
            (name, kegs)
        })
        .collect();
    let options = UninstallOptions::default();
    let removed = uninstall::uninstall_kegs(cfg, index, &racks, &[], &[], &options)?;
    if removed.is_empty() || cfg.no_env_hints {
        return Ok(());
    }
    println!("Software built outside Homebrew may have used these formulae.");
    println!("To restore one, run `brew install <formula>`.");
    println!("Hide these hints with `HOMEBREW_NO_ENV_HINTS=1` (see `man brew`).");
    Ok(())
}

/// `HOMEBREW_AUTOREMOVE` asks for what is the default by now.
pub fn warn_about_autoremove_variable() {
    if std::env::var_os("HOMEBREW_AUTOREMOVE").is_some_and(|v| !v.is_empty()) {
        output::opoo(
            "Homebrew removes unused dependencies by default. You can unset `HOMEBREW_AUTOREMOVE`.\n\
             To keep unused dependencies, set `HOMEBREW_NO_AUTOREMOVE=1`.",
        );
    }
}

/// `InstalledDependents.find_installed_build_dependents`: the kegs in `kegs`
/// that `autoremove` keeps as build dependencies, and the formulae that need
/// them.
pub fn find_installed_build_dependents(
    cfg: &Config,
    index: &Index,
    kegs: &[Keg],
) -> Result<Option<(Vec<Keg>, Vec<String>)>> {
    let going = |keg: &Keg| kegs.iter().any(|k| k.path == keg.path);
    let installed = installed_formulae(cfg, index)?;
    let staying: Vec<Installed> = installed
        .iter()
        .filter(|f| {
            !kegs.iter().any(|k| f.names.contains(&k.name))
                || !installed_kegs(cfg, &f.entry).iter().all(going)
        })
        .cloned()
        .collect();
    let dependents = build_dependents_by_name(cfg, index, &staying, &installed, kegs)?;
    let mut required = Vec::new();
    let mut needed_by: BTreeSet<String> = BTreeSet::new();
    for keg in kegs {
        // An older keg can go while another one stays, unless `opt` points to it.
        if !keg.is_optlinked(cfg) && !keg::installed_kegs(cfg, &keg.name).iter().all(going) {
            continue;
        }
        let names = resolve::resolve_rack(cfg, index, &keg.name, false)
            .map(|(entry, _)| possible_names(&entry))
            .unwrap_or_else(|_| vec![keg.name.clone()]);
        let users: Vec<&String> = names
            .iter()
            .filter_map(|n| dependents.get(n))
            .flatten()
            .collect();
        if !users.is_empty() {
            needed_by.extend(users.into_iter().cloned());
            required.push(keg.clone());
        }
    }
    Ok((!required.is_empty()).then(|| (required, needed_by.into_iter().collect())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Fixture {
        _tmp: tempfile::TempDir,
        cfg: Config,
        index: Index,
    }

    /// `app` needs `lib`, which needs `base`; `app` is built with `tool`.
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        let index = Index::for_test(
            &cfg,
            &json!({"casks": {}, "formulae": {
                "app": {"stable_version": "1", "bottle_checksum": "aa",
                    "stable_dependencies": ["lib", {"tool": ":build"}]},
                "lib": {"stable_version": "1", "bottle_checksum": "aa",
                    "stable_dependencies": ["base"], "oldnames": ["oldlib"]},
                "base": {"stable_version": "1", "bottle_checksum": "aa"},
                "tool": {"stable_version": "1", "bottle_checksum": "aa"},
            }}),
        );
        Fixture {
            _tmp: tmp,
            cfg,
            index,
        }
    }

    impl Fixture {
        fn keg(&self, rack: &str, version: &str, receipt: Value) -> Keg {
            let keg = Keg::new(&self.cfg, rack, version);
            std::fs::create_dir_all(&keg.path).unwrap();
            if !receipt.is_null() {
                std::fs::write(keg.receipt_path(), receipt.to_string()).unwrap();
            }
            keg
        }

        /// A poured keg with these recorded dependencies.
        fn poured(&self, rack: &str, on_request: bool, needs: &[&str]) -> Keg {
            let needs: Vec<Value> = needs.iter().map(|n| json!({"full_name": n})).collect();
            self.keg(
                rack,
                "1",
                json!({"installed_on_request": on_request, "poured_from_bottle": true,
                    "runtime_dependencies": needs, "source": {"tap": "homebrew/core"}}),
            )
        }

        fn removable(&self) -> Vec<String> {
            autoremovable_formulae(&self.cfg, &self.index, &[], &[])
                .unwrap()
                .into_iter()
                .map(|f| f.name)
                .collect()
        }
    }

    #[test]
    fn unused_dependencies_go_with_what_only_they_need() {
        let f = fixture();
        f.poured("lib", false, &["base"]);
        f.poured("base", false, &[]);
        assert_eq!(f.removable(), ["base", "lib"]);
        f.poured("app", true, &["lib", "base"]);
        assert!(f.removable().is_empty());
    }

    #[test]
    fn a_receipt_has_to_say_that_nobody_asked_for_the_formula() {
        let f = fixture();
        f.keg("lib", "1", Value::Null);
        f.keg("base", "1", json!({"poured_from_bottle": true}));
        assert!(f.removable().is_empty());
    }

    #[test]
    fn an_unreadable_receipt_stops_autoremove() {
        let f = fixture();
        f.poured("base", false, &[]);
        let keg = f.poured("app", true, &["base"]);
        std::fs::write(keg.receipt_path(), "{ broken").unwrap();
        assert!(autoremovable_formulae(&f.cfg, &f.index, &[], &[]).is_err());
    }

    #[test]
    fn a_pinned_formula_stays_with_its_dependencies() {
        let f = fixture();
        let lib = f.poured("lib", false, &["base"]);
        f.poured("base", false, &[]);
        std::fs::create_dir_all(f.cfg.pinned_kegs()).unwrap();
        std::os::unix::fs::symlink(lib.path, f.cfg.pinned_record("oldlib")).unwrap();
        assert!(f.removable().is_empty());
    }

    #[test]
    fn build_dependencies_stay_for_what_is_built_from_source() {
        let f = fixture();
        f.poured("tool", false, &[]);
        f.poured("app", true, &[]);
        assert_eq!(f.removable(), ["tool"], "app is poured from a bottle");
        f.keg(
            "app",
            "1",
            json!({"installed_on_request": true, "poured_from_bottle": false,
                "runtime_dependencies": []}),
        );
        assert!(f.removable().is_empty());
        // Neither does `uninstall` remove it without being told to.
        let tool = Keg::new(&f.cfg, "tool", "1");
        let (kegs, users) =
            find_installed_build_dependents(&f.cfg, &f.index, std::slice::from_ref(&tool))
                .unwrap()
                .unwrap();
        assert_eq!((kegs[0].name.as_str(), users), ("tool", vec!["app".into()]));
        let app = Keg::new(&f.cfg, "app", "1");
        assert!(
            find_installed_build_dependents(&f.cfg, &f.index, &[tool, app])
                .unwrap()
                .is_none(),
            "both go together"
        );
    }

    #[test]
    fn a_build_dependency_built_from_source_is_kept() {
        let f = fixture();
        f.poured("app", true, &[]);
        f.keg(
            "tool",
            "1",
            json!({"installed_on_request": false, "poured_from_bottle": false}),
        );
        assert!(f.removable().is_empty());
    }

    #[test]
    fn a_formula_no_tap_has_any_more_still_needs_its_dependencies() {
        let f = fixture();
        f.poured("base", false, &[]);
        f.poured("vanished", false, &["base"]);
        assert!(f.removable().is_empty());
    }

    #[test]
    fn every_version_installed_as_a_dependency_is_uninstalled() {
        let f = fixture();
        let new = f.poured("lib", false, &[]);
        let dependency = json!({"installed_on_request": false});
        let old = f.keg("lib", "0.9", dependency.clone());
        let renamed = f.keg("oldlib", "0.5", dependency);
        let asked_for = f.keg("lib", "0.8", json!({"installed_on_request": true}));
        let other_tap = f.keg(
            "lib",
            "0.7",
            json!({"installed_on_request": false, "source": {"tap": "homebrew/core"}}),
        );
        autoremove(&f.cfg, &f.index, true, &[], &[]).unwrap();
        assert!(new.path.exists(), "a dry run removes nothing");
        autoremove(&f.cfg, &f.index, false, &[], &[]).unwrap();
        for keg in [&new, &old, &renamed, &other_tap] {
            assert!(!keg.path.exists(), "{}", keg.path.display());
        }
        assert!(asked_for.path.exists());
    }

    #[test]
    fn protected_formulae_keep_their_dependencies() {
        let entry = FormulaEntry {
            name: "lib".into(),
            aliases: vec!["lib-alias".into()],
            ..Default::default()
        };
        assert!(skips_cleanup(&entry, &["x".into(), "lib-alias".into()]));
        assert!(!skips_cleanup(&entry, &["li".into()]));
    }
}

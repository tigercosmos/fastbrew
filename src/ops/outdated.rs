//! Outdated detection for formulae and casks (`docs/COMPAT.md` 8).
//!
//! Port of `Formula#outdated_kegs`, `MinimumVersion` and `Cask::Cask#outdated_version`.

use crate::api::index::Index;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::keg::{Keg, installed};
use crate::model::FormulaEntry;
use crate::version::{PkgVersion, Version};

#[derive(Debug, Clone, Default)]
pub struct OutdatedFormula {
    pub entry: FormulaEntry,
    /// `Formula#full_name`.
    pub name: String,
    /// The installed keg was built from HEAD, which only the Ruby `brew` can
    /// build again.
    pub head: bool,
    pub installed_versions: Vec<String>,
    pub current_version: String,
    pub pinned: bool,
    pub pinned_version: Option<String>,
    /// The old name the formula is still installed under
    /// (`Formula#migration_needed?`).
    pub needs_migration: Option<String>,
}

impl OutdatedFormula {
    /// `Migrator::MigrationNeededError`.
    pub fn migration_error(&self) -> Option<Error> {
        let old = self.needs_migration.as_ref()?;
        Some(Error::user(format!(
            "{old} was renamed to {} and needs to be migrated by running:\n  brew migrate {old}\n",
            self.entry.name
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutdatedCask {
    pub token: String,
    pub installed_version: String,
    pub current_version: String,
}

/// The version the pin record `name` points at.
pub fn pinned_version(cfg: &Config, name: &str) -> Option<String> {
    let target = std::fs::read_link(cfg.pinned_record(name)).ok()?;
    Some(target.file_name()?.to_str()?.to_string())
}

/// `Formula#outdated_kegs` for the core formula `name`.
pub fn outdated_kegs(cfg: &Config, index: &Index, name: &str) -> Vec<Keg> {
    // Not in the API any more: nothing to upgrade to.
    index
        .formula(name)
        .map(|entry| outdated_kegs_for(cfg, &entry))
        .unwrap_or_default()
}

/// Port of `Formula#outdated_kegs`: the installed kegs that make a formula
/// outdated, or nothing when it is current. Disabled formulae are never
/// outdated (`Formula#outdated?`).
///
/// It takes a *resolved* entry, which is the only way to judge a formula
/// installed from a tap: the core index either does not know the name or knows
/// a different formula by it.
pub fn outdated_kegs_for(cfg: &Config, entry: &FormulaEntry) -> Vec<Keg> {
    let mut kegs = installed::installed_kegs(cfg, entry);
    let Some(latest) = installed::stable_pkg_version(entry) else {
        return vec![];
    };
    if kegs.is_empty() || entry.is_disabled() {
        return vec![];
    }
    let pinned = installed::is_pinned(cfg, entry);
    let is_current = |keg: &Keg| {
        if keg.version.is_head() {
            return false;
        }
        let scheme = keg.version_scheme();
        if entry.version_scheme > scheme && latest != keg.version {
            return false;
        }
        if entry.version_scheme == scheme && latest > keg.version {
            return false;
        }
        // The current version has to be in use to count.
        keg.is_optlinked(cfg) || keg.is_linked(cfg) || pinned
    };
    let head_is_current = installed::latest_head_keg(&kegs)
        .is_some_and(|head| !installed::head_keg_outdated(entry, head));
    if head_is_current || kegs.iter().any(is_current) {
        return vec![];
    }
    kegs.sort_by(Keg::cmp_scheme_and_version);
    kegs
}

/// `MinimumVersion.formula_outdated_kegs`: the kegs below `minimum`.
pub fn kegs_below(cfg: &Config, entry: &FormulaEntry, minimum: &str) -> Vec<Keg> {
    let minimum = PkgVersion::parse(minimum);
    installed::installed_kegs(cfg, entry)
        .into_iter()
        .filter(|keg| {
            let scheme = keg.version_scheme();
            scheme < entry.version_scheme
                || (scheme == entry.version_scheme && keg.version < minimum)
        })
        .collect()
}

/// `Formula#oldnames_to_migrate`, when the formula has no rack of its own.
fn needs_migration(cfg: &Config, entry: &FormulaEntry) -> Option<String> {
    if cfg.rack(&entry.name).exists() {
        return None;
    }
    entry
        .oldnames
        .iter()
        .find(|old| {
            crate::keg::installed_kegs(cfg, old)
                .iter()
                .min_by(|a, b| a.path.cmp(&b.path))
                .and_then(|keg| keg.receipt().ok())
                .is_some_and(|r| r.tap() == Some(entry.tap.as_str()))
        })
        .cloned()
}

/// `Formula#outdated?` with everything `outdated` and `upgrade` print about it.
/// `head` says whether the installed keg was built from HEAD.
pub fn check(
    cfg: &Config,
    entry: &FormulaEntry,
    head: bool,
    minimum: Option<&str>,
) -> Option<OutdatedFormula> {
    let kegs = match minimum {
        Some(_) if entry.is_disabled() => return None,
        Some(minimum) => kegs_below(cfg, entry, minimum),
        None => outdated_kegs_for(cfg, entry),
    };
    let needs_migration = needs_migration(cfg, entry);
    if kegs.is_empty() && needs_migration.is_none() {
        return None;
    }
    let current_version = match minimum {
        Some(minimum) => minimum.to_string(),
        None if head => "latest HEAD".to_string(),
        None => entry.pkg_version(),
    };
    Some(OutdatedFormula {
        name: entry.full_name(),
        head,
        installed_versions: kegs.iter().map(|k| k.version.to_string()).collect(),
        current_version,
        pinned: installed::is_pinned(cfg, entry),
        pinned_version: installed::pinned_version(cfg, entry).map(|v| v.to_string()),
        needs_migration,
        entry: entry.clone(),
    })
}

/// `NamedArgs#to_resolved_formulae` for one name: a rack stands for the
/// formula its receipt names, and the flag says whether it is a HEAD install.
pub fn resolve_named(cfg: &Config, index: &Index, name: &str) -> Result<(FormulaEntry, bool)> {
    if !name.contains('/') && cfg.rack(name).is_dir() {
        return crate::resolve::resolve_rack(cfg, index, name, false);
    }
    let entry = crate::resolve::resolve_formula(cfg, index, name)?;
    let head = installed::is_head_install(cfg, &entry.name);
    Ok((entry, head))
}

/// Everything installed that is outdated, sorted by name.
///
/// Each rack is resolved through [`crate::resolve::resolve_rack`], so a keg
/// poured from a third-party tap is compared against that tap's formula and
/// not against a core formula that happens to share the name. A rack whose
/// formula cannot be read is left out, like in `Formula.installed`.
pub fn outdated_formulae(cfg: &Config, index: &Index) -> Vec<OutdatedFormula> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<OutdatedFormula> = crate::keg::installed_formula_names(cfg)
        .iter()
        .filter_map(|rack| crate::resolve::resolve_rack(cfg, index, rack, false).ok())
        .filter(|(entry, _)| seen.insert(entry.name.clone()))
        .filter_map(|(entry, head)| check(cfg, &entry, head, None))
        .collect();
    out.sort_by(|a, b| a.entry.name.cmp(&b.entry.name));
    out
}

/// Version staged in `Caskroom/<token>` (the newest non-dot subdirectory).
pub fn installed_cask_version(cfg: &Config, token: &str) -> Option<String> {
    // Homebrew derives the installed version from the metadata caskfile
    // (`Caskroom.cask_installed_version`); `cask::installed_cask` does the
    // same and ignores `<version>.upgrading` rollback backups.
    if let Some(installed) = crate::cask::installed_cask(cfg, token) {
        return Some(installed.version);
    }
    // Fallback for a Caskroom without metadata: the newest staged version
    // directory, never an upgrade backup.
    let dir = cfg.caskroom().join(token);
    let mut versions: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with('.') || name.ends_with(crate::cask::BACKUP_SUFFIX) {
                return None;
            }
            let mtime = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((mtime, name))
        })
        .collect();
    versions.sort();
    versions.pop().map(|(_, v)| v)
}

/// `MinimumVersion.cask_installed_below?`. `latest` cannot be compared, so such
/// a cask is never below anything.
pub fn cask_installed_below(cfg: &Config, token: &str, minimum: &str) -> bool {
    installed_cask_version(cfg, token)
        .filter(|installed| installed != "latest" && minimum != "latest")
        .is_some_and(|installed| Version::new(&installed) < Version::new(minimum))
}

/// `Cask#disabled?`: `disable!` only deprecates until its date has come. A
/// disabled cask is never outdated (`Cask#outdated?`).
pub fn is_cask_disabled(cask: &crate::model::CaskEntry) -> bool {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    cask.disable_args.as_ref().is_some_and(|args| {
        args.get(":date")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|date| date <= today.as_str())
    })
}

pub fn outdated_casks(
    cfg: &Config,
    index: &Index,
    names: Option<&[String]>,
    greedy: bool,
) -> Result<Vec<OutdatedCask>> {
    let candidates: Vec<String> = match names {
        Some(n) if !n.is_empty() => n.to_vec(),
        _ => crate::deps::installed_cask_tokens(cfg),
    };
    let mut out = Vec::new();
    for requested in candidates {
        // A tap-qualified request (`user/repo/token`) names the Caskroom entry
        // by its bare token.
        let token = requested
            .rsplit('/')
            .next()
            .unwrap_or(&requested)
            .to_string();
        let Some(installed_version) = installed_cask_version(cfg, &token) else {
            continue;
        };
        // Core casks come straight from the index; a cask installed from a
        // tap is resolved through the tap recorded in its receipt, like
        // `Caskroom.casks` loading each installed cask.
        let (current, is_latest, auto_updates) = match index.cask_index(&token) {
            Some(i) if !requested.contains('/') => (
                index.cask_version_at(i).to_string(),
                index.cask_is_latest_at(i),
                index.cask_auto_updates_at(i),
            ),
            _ => {
                let reference = if requested.contains('/') {
                    requested.clone()
                } else {
                    crate::deps::installed_cask_reference(cfg, &token)
                };
                match crate::resolve::resolve_cask(cfg, index, &reference) {
                    Ok(entry) => (
                        entry.version.clone().unwrap_or_default(),
                        entry.is_latest(),
                        entry.auto_updates,
                    ),
                    Err(_) => continue,
                }
            }
        };
        if current.is_empty() {
            continue;
        }
        if is_latest {
            // `version :latest` casks only count with `--greedy`; Homebrew then
            // compares the download sha, which fastbrew cannot do offline.
            if !greedy {
                continue;
            }
        } else {
            // An `auto_updates` cask updates itself, so it is only reported
            // with `--greedy`.
            let same = installed_version == current;
            if same || (auto_updates && !greedy) {
                continue;
            }
        }
        out.push(OutdatedCask {
            token,
            installed_version,
            current_version: current,
        });
    }
    out.sort_by(|a, b| a.token.cmp(&b.token));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    struct Fixture {
        _tmp: tempfile::TempDir,
        cfg: Config,
        entry: FormulaEntry,
    }

    /// The formula `new` 2.0 with version scheme 1, once called `old`.
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        let mut entry: FormulaEntry = serde_json::from_value(json!({
            "stable_version": "2.0", "version_scheme": 1, "oldnames": ["old"],
        }))
        .unwrap();
        entry.name = "new".into();
        entry.tap = "homebrew/core".into();
        Fixture {
            _tmp: tmp,
            cfg,
            entry,
        }
    }

    impl Fixture {
        fn keg(&self, rack: &str, version: &str, scheme: u32) -> Keg {
            let keg = Keg::new(&self.cfg, rack, version);
            std::fs::create_dir_all(&keg.path).unwrap();
            let receipt = json!({"source": {"tap": "homebrew/core", "spec": "stable",
                "versions": {"stable": version, "version_scheme": scheme}}});
            std::fs::write(keg.receipt_path(), receipt.to_string()).unwrap();
            keg
        }

        fn link(&self, record: PathBuf, keg: &Keg) {
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            let _ = std::fs::remove_file(&record);
            std::os::unix::fs::symlink(&keg.path, record).unwrap();
        }

        fn outdated(&self) -> Vec<String> {
            outdated_kegs_for(&self.cfg, &self.entry)
                .iter()
                .map(|k| k.version.to_string())
                .collect()
        }
    }

    #[test]
    fn a_current_keg_has_to_be_in_use() {
        let f = fixture();
        assert!(f.outdated().is_empty(), "nothing is installed");
        let current = f.keg("new", "2.0", 1);
        f.keg("new", "1.0", 1);
        assert_eq!(f.outdated(), ["1.0", "2.0"]);
        f.link(f.cfg.pinned_record("old"), &current);
        assert!(f.outdated().is_empty(), "a pin of an old name counts");
        std::fs::remove_file(f.cfg.pinned_record("old")).unwrap();
        f.link(f.cfg.opt_record("new"), &current);
        assert!(f.outdated().is_empty());
    }

    #[test]
    fn the_version_scheme_comes_before_the_version() {
        let f = fixture();
        let keg = f.keg("new", "2020", 0);
        f.link(f.cfg.opt_record("new"), &keg);
        assert_eq!(f.outdated(), ["2020"]);
        f.link(f.cfg.opt_record("new"), &f.keg("new", "3.0", 1));
        assert!(f.outdated().is_empty(), "newer than what is available");
    }

    #[test]
    fn a_head_keg_is_current_until_a_newer_stable_release() {
        let f = fixture();
        let head = f.keg("new", "HEAD-abc", 1);
        let write = |stable: &str| {
            let receipt = json!({"source": {"spec": "head",
                "versions": {"stable": stable, "version_scheme": 1}}});
            std::fs::write(head.receipt_path(), receipt.to_string()).unwrap();
        };
        write("2.0");
        assert!(f.outdated().is_empty());
        assert!(installed::is_head_install(&f.cfg, "new"));
        write("1.9");
        assert_eq!(f.outdated(), ["HEAD-abc"]);
    }

    #[test]
    fn a_disabled_formula_is_never_outdated() {
        let mut f = fixture();
        f.keg("new", "1.0", 1);
        assert_eq!(f.outdated(), ["1.0"]);
        f.entry.disable_args = Some(json!({":date": "2999-01-01", ":because": ":unmaintained"}));
        assert_eq!(f.outdated(), ["1.0"], "not disabled yet");
        f.entry.disable_args = Some(json!({":date": "2020-01-01", ":because": ":unmaintained"}));
        assert!(f.outdated().is_empty());
        assert!(check(&f.cfg, &f.entry, false, Some("9")).is_none());
    }

    #[test]
    fn a_rack_under_the_old_name_needs_a_migration() {
        let f = fixture();
        let old = f.keg("old", "1.0", 1);
        let found = check(&f.cfg, &f.entry, false, None).unwrap();
        assert_eq!(found.installed_versions, ["1.0"]);
        assert_eq!(
            found.migration_error().unwrap().to_string(),
            "old was renamed to new and needs to be migrated by running:\n  brew migrate old\n"
        );
        // Another tap's formula of that name is not ours to migrate.
        std::fs::write(
            old.receipt_path(),
            json!({"source": {"tap": "user/repo"}}).to_string(),
        )
        .unwrap();
        assert!(needs_migration(&f.cfg, &f.entry).is_none());
    }

    #[test]
    fn a_minimum_version_only_looks_at_the_kegs_below_it() {
        let f = fixture();
        f.keg("new", "1.5", 1);
        f.keg("new", "1.0", 1);
        f.keg("new", "9.0", 0);
        let below = |minimum: &str| {
            check(&f.cfg, &f.entry, false, Some(minimum)).map(|o| {
                assert_eq!(o.current_version, minimum);
                o.installed_versions
            })
        };
        assert_eq!(below("1.2").unwrap(), ["1.0", "9.0"]);
        assert_eq!(below("0.5").unwrap(), ["9.0"], "of an older scheme");
        std::fs::remove_dir_all(f.cfg.rack("new").join("9.0")).unwrap();
        assert!(below("1.0").is_none());
    }

    #[test]
    fn pinned_version_reads_the_symlink() {
        let f = fixture();
        std::fs::create_dir_all(f.cfg.pinned_kegs()).unwrap();
        std::os::unix::fs::symlink("../../../Cellar/jq/1.8.2", f.cfg.pinned_record("jq")).unwrap();
        assert_eq!(pinned_version(&f.cfg, "jq").as_deref(), Some("1.8.2"));
        assert_eq!(pinned_version(&f.cfg, "wget"), None);
    }

    #[test]
    fn a_cask_is_disabled_from_its_date_on() {
        let cask = |date: &str| {
            serde_json::from_value(json!({"version": "1", "disable_args": {":date": date}}))
                .unwrap()
        };
        assert!(is_cask_disabled(&cask("2020-01-01")));
        assert!(!is_cask_disabled(&cask("2999-01-01")));
    }
}

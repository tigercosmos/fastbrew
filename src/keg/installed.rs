//! What is installed for one formula, across every name it may be installed
//! under: the installed half of `Formula` (`formula.rb`), `Keg.from_rack`
//! (`keg/directories.rb`) and the record lookup of `FormulaPin`
//! (`formula_pin.rb`).
//!
//! A formula that was renamed can still sit in the rack of its old name, so
//! Homebrew looks at the racks, the pin records and the lock files of all
//! `Formula#possible_names`.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::Keg;
use crate::config::Config;
use crate::model::FormulaEntry;
use crate::output;
use crate::version::{PkgVersion, Version};

/// `Formula#possible_names`: the name, then the old names, then the aliases.
pub fn possible_names(entry: &FormulaEntry) -> Vec<String> {
    let mut names = vec![entry.name.clone()];
    for name in entry.oldnames.iter().chain(&entry.aliases) {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

/// `Formula#installed_kegs`: the kegs of every rack the formula may have,
/// sorted by directory name. Two names can lead to one rack through a symlink.
pub fn installed_kegs(cfg: &Config, entry: &FormulaEntry) -> Vec<Keg> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut kegs: Vec<Keg> = possible_names(entry)
        .iter()
        .filter(|name| std::fs::canonicalize(cfg.rack(name)).is_ok_and(|real| seen.insert(real)))
        .flat_map(|name| super::installed_kegs(cfg, name))
        .collect();
    kegs.sort_by_key(|k| k.path.file_name().map(|n| n.to_os_string()));
    kegs
}

/// `Keg.from_rack`: the linked keg, else the opt-linked one, else the newest.
pub fn rack_keg(cfg: &Config, name: &str) -> Option<Keg> {
    let mut kegs = super::installed_kegs(cfg, name);
    let chosen = kegs
        .iter()
        .position(|k| k.is_linked(cfg))
        .or_else(|| kegs.iter().position(|k| k.is_optlinked(cfg)));
    match chosen {
        Some(i) => Some(kegs.swap_remove(i)),
        None => kegs.into_iter().max_by(Keg::cmp_scheme_and_version),
    }
}

/// Whether the keg in use was built from HEAD (`Tab#spec`).
pub fn is_head_install(cfg: &Config, name: &str) -> bool {
    rack_keg(cfg, name)
        .and_then(|keg| keg.receipt().ok())
        .is_some_and(|r| r.source.spec.as_deref() == Some("head"))
}

/// `Formula#any_installed_keg`: the opt-linked keg, else the last one.
pub fn any_installed_keg(cfg: &Config, entry: &FormulaEntry) -> Option<Keg> {
    super::keg_at_record(cfg, &cfg.opt_record(&entry.name))
        .or_else(|| installed_kegs(cfg, entry).pop())
}

/// `FormulaPin#path`: the pin record under whichever name holds one.
pub fn pin_record(cfg: &Config, entry: &FormulaEntry) -> PathBuf {
    possible_names(entry)
        .iter()
        .map(|name| cfg.pinned_record(name))
        .find(|record| record.is_symlink())
        .unwrap_or_else(|| cfg.pinned_record(&entry.name))
}

/// `Formula#pinned?`.
pub fn is_pinned(cfg: &Config, entry: &FormulaEntry) -> bool {
    pin_record(cfg, entry).is_symlink()
}

/// `FormulaPin#pinned_version`, or `None` when nothing is pinned.
pub fn pinned_version(cfg: &Config, entry: &FormulaEntry) -> Option<PkgVersion> {
    let target = std::fs::read_link(pin_record(cfg, entry)).ok()?;
    Some(PkgVersion::parse(target.file_name()?.to_str()?))
}

/// `Formula#pkg_version` of the stable spec.
pub fn stable_pkg_version(entry: &FormulaEntry) -> Option<PkgVersion> {
    let version = entry.stable_version.as_deref()?;
    Some(PkgVersion::new(Version::new(version), entry.revision))
}

/// `Formula#latest_head_version`: the HEAD keg with the newest source.
pub fn latest_head_keg(kegs: &[Keg]) -> Option<&Keg> {
    kegs.iter()
        .filter(|k| k.version.version.is_head())
        .max_by_key(|k| {
            let modified = k.receipt().map(|r| r.source_modified_time).unwrap_or(0);
            (modified, k.version.revision)
        })
}

/// `Formula#head_version_outdated?` without `--fetch-HEAD`: a HEAD keg is out
/// of date once a stable release newer than the one it was built after exists.
pub fn head_keg_outdated(entry: &FormulaEntry, keg: &Keg) -> bool {
    let versions = keg.receipt().ok().and_then(|r| r.source.versions);
    let scheme = versions.as_ref().map_or(0, |v| v.version_scheme);
    if scheme < entry.version_scheme {
        return true;
    }
    match (
        versions.and_then(|v| v.stable),
        entry.stable_version.as_deref(),
    ) {
        (Some(built), Some(stable)) => Version::new(&built) < Version::new(stable),
        _ => false,
    }
}

/// `Formula#latest_version_installed?`: the current HEAD keg or the current
/// stable keg is there and not empty.
pub fn latest_version_installed(cfg: &Config, entry: &FormulaEntry) -> bool {
    let not_empty =
        |path: &Path| std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some());
    let kegs = installed_kegs(cfg, entry);
    if !entry.head_url_args.is_empty()
        && let Some(head) = latest_head_keg(&kegs)
        && !head_keg_outdated(entry, head)
    {
        return not_empty(&head.path);
    }
    stable_pkg_version(entry).is_some_and(|v| not_empty(&cfg.rack(&entry.name).join(v.to_string())))
}

/// `Formula#eligible_kegs_for_cleanup`: the kegs `brew cleanup` may delete.
///
/// `head` says whether the formula was loaded for its HEAD spec, which
/// `Formulary.from_rack` takes from the receipt of [`rack_keg`]. A keg that is
/// linked, pinned or named by a `.keepme` file is never eligible; the reasons
/// are printed unless `quiet`.
pub fn eligible_kegs_for_cleanup(
    cfg: &Config,
    entry: &FormulaEntry,
    head: bool,
    quiet: bool,
) -> Vec<Keg> {
    let kegs = installed_kegs(cfg, entry);
    if kegs.len() < 2 {
        return vec![];
    }
    let warn = |message: String| {
        if !quiet {
            output::opoo(&message);
        }
    };
    // Homebrew stops at a receipt it cannot parse. Without one, a version
    // scheme or a spec would have to be guessed, so the formula keeps its kegs.
    if let Some(broken) = kegs
        .iter()
        .find(|k| k.has_receipt() && k.receipt().is_err())
    {
        warn(format!(
            "Skipping {}: cannot read {}",
            entry.name,
            broken.receipt_path().display()
        ));
        return vec![];
    }

    let pin = pin_record(cfg, entry);
    let pinned = pin.is_symlink();
    let latest_head = latest_head_keg(&kegs).map(|k| k.path.clone());
    let candidates: Vec<Keg> = if head && let Some(latest_head) = latest_head {
        let (heads, mut stable): (Vec<Keg>, Vec<Keg>) =
            kegs.into_iter().partition(|k| k.version.version.is_head());
        stable.sort_by(Keg::cmp_scheme_and_version);
        // Keep the newest HEAD and the newest stable keg.
        stable.pop();
        heads
            .into_iter()
            .filter(|k| k.path != latest_head)
            .chain(stable)
            .collect()
    } else if latest_version_installed(cfg, entry) {
        let Some(current) = stable_pkg_version(entry) else {
            return vec![];
        };
        kegs.into_iter()
            .filter(|k| match entry.version_scheme.cmp(&k.version_scheme()) {
                Ordering::Greater => true,
                Ordering::Equal => current > k.version,
                Ordering::Less => false,
            })
            .collect()
    } else {
        let mut kegs: Vec<Keg> = kegs
            .into_iter()
            .filter(|k| k.has_receipt() && !k.version.version.is_head())
            .collect();
        kegs.sort_by(Keg::cmp_scheme_and_version);
        let newest = kegs.pop();
        if let Some(newest) = newest
            && !kegs.is_empty()
            && !pinned
        {
            let current = stable_pkg_version(entry)
                .map(|v| v.to_string())
                .unwrap_or_default();
            warn(format!(
                "Skipping {}: most recent version {current} not installed",
                newest.path.display()
            ));
        }
        kegs
    };

    let pinned_keg = std::fs::canonicalize(&pin).ok();
    candidates
        .into_iter()
        .filter(|k| {
            let path = k.path.display();
            if k.is_linked(cfg) {
                warn(format!("Skipping (old) {path} due to it being linked"));
                return false;
            }
            if pinned && pinned_keg.is_some() && pinned_keg == std::fs::canonicalize(&k.path).ok() {
                warn(format!("Skipping (old) {path} due to it being pinned"));
                return false;
            }
            let refs = k.keepme_refs();
            if !refs.is_empty() {
                warn(format!(
                    "Skipping {path} as it is needed by {}",
                    refs.join(", ")
                ));
                return false;
            }
            true
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        cfg: Config,
        entry: FormulaEntry,
    }

    fn fixture(stable: &str) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(tmp.path());
        std::fs::create_dir_all(&cfg.cellar).unwrap();
        let entry = FormulaEntry {
            name: "foo".into(),
            tap: "homebrew/core".into(),
            stable_version: Some(stable.into()),
            aliases: vec!["foo-alias".into()],
            oldnames: vec!["oldfoo".into()],
            ..Default::default()
        };
        Fixture {
            _tmp: tmp,
            cfg,
            entry,
        }
    }

    impl Fixture {
        /// A keg without a receipt.
        fn bare(&self, rack: &str, version: &str) -> PathBuf {
            let path = self.cfg.rack(rack).join(version);
            std::fs::create_dir_all(path.join("bin")).unwrap();
            path
        }

        fn keg_with(&self, rack: &str, version: &str, receipt: serde_json::Value) -> PathBuf {
            let path = self.bare(rack, version);
            std::fs::write(path.join("INSTALL_RECEIPT.json"), receipt.to_string()).unwrap();
            path
        }

        fn keg(&self, version: &str, scheme: u32) -> PathBuf {
            self.keg_with(
                "foo",
                version,
                serde_json::json!({"source": {"spec": "stable",
                    "versions": {"stable": version, "head": null, "version_scheme": scheme}}}),
            )
        }

        fn head_keg(&self, version: &str, stable: &str, modified: u64) -> PathBuf {
            self.keg_with(
                "foo",
                version,
                serde_json::json!({"source_modified_time": modified, "source": {"spec": "head",
                    "versions": {"stable": stable, "head": "HEAD", "version_scheme": 0}}}),
            )
        }

        fn link(&self, record: PathBuf, target: &Path) {
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, record).unwrap();
        }

        fn eligible(&self, head: bool) -> Vec<String> {
            eligible_kegs_for_cleanup(&self.cfg, &self.entry, head, true)
                .iter()
                .map(|k| k.rel())
                .collect()
        }
    }

    #[test]
    fn older_kegs_go_when_the_latest_version_is_installed() {
        let f = fixture("3.0");
        f.keg("1.0", 0);
        f.bare("foo", "2.0");
        f.keg("3.0", 0);
        // A receiptless keg has version scheme 0 and is as old as its name.
        assert_eq!(f.eligible(false), ["foo/1.0", "foo/2.0"]);
        // A newer keg than the formula knows is not old.
        f.keg("4.0", 0);
        assert_eq!(f.eligible(false), ["foo/1.0", "foo/2.0"]);
    }

    #[test]
    fn one_keg_is_never_eligible() {
        let f = fixture("3.0");
        f.keg("1.0", 0);
        assert!(f.eligible(false).is_empty());
    }

    #[test]
    fn the_newest_keg_with_a_receipt_stays_when_the_latest_is_not_installed() {
        let f = fixture("9.0");
        f.keg("1.0", 0);
        f.keg("2.0", 0);
        // Neither counts as the newest, and neither is removed.
        f.bare("foo", "3.0");
        f.head_keg("HEAD-abc", "1.0", 1);
        assert_eq!(f.eligible(false), ["foo/1.0"]);
    }

    #[test]
    fn a_version_scheme_outranks_the_version() {
        let mut f = fixture("1.0");
        f.keg("2020", 0);
        f.keg("1.0", 1);
        f.entry.version_scheme = 1;
        assert_eq!(f.eligible(false), ["foo/2020"]);
        // Also when the newest keg has to be picked from the installed ones.
        f.entry.stable_version = Some("1.1".into());
        assert_eq!(f.eligible(false), ["foo/2020"]);
        // A keg from a newer scheme than the formula has is not old.
        f.entry.stable_version = Some("2020".into());
        f.entry.version_scheme = 0;
        assert!(f.eligible(false).is_empty());
    }

    #[test]
    fn linked_pinned_and_keepme_kegs_stay() {
        let f = fixture("5.0");
        let linked = f.keg("1.0", 0);
        let pinned = f.keg("2.0", 0);
        let kept = f.keg("3.0", 0);
        f.keg("4.0", 0);
        f.keg("5.0", 0);
        f.link(f.cfg.linked_record("foo"), &linked);
        // The pin may sit under another of the formula's names.
        f.link(f.cfg.pinned_record("oldfoo"), &pinned);
        let needed_by = f.cfg.prefix.join("needs-foo");
        std::fs::write(&needed_by, "").unwrap();
        std::fs::write(
            kept.join(".keepme"),
            format!("/does/not/exist\n{}\n", needed_by.display()),
        )
        .unwrap();
        assert_eq!(f.eligible(false), ["foo/4.0"]);

        // A reference that is gone protects nothing.
        std::fs::remove_file(&needed_by).unwrap();
        assert_eq!(f.eligible(false), ["foo/3.0", "foo/4.0"]);
    }

    #[test]
    fn a_head_install_keeps_the_newest_head_and_stable_kegs() {
        let mut f = fixture("2.0");
        f.entry.head_url_args = vec![serde_json::json!("https://example.com/foo.git")];
        f.keg("1.0", 0);
        f.keg("1.5", 0);
        f.head_keg("HEAD-aaa", "2.0", 10);
        f.head_keg("HEAD-bbb", "2.0", 20);
        assert_eq!(f.eligible(true), ["foo/HEAD-aaa", "foo/1.0"]);
        // An up-to-date HEAD keg counts as the latest version for the stable
        // spec too, which leaves every HEAD keg alone.
        assert_eq!(f.eligible(false), ["foo/1.0", "foo/1.5"]);
        // Once it is out of date the newest stable keg is the one to keep.
        f.entry.stable_version = Some("3.0".into());
        assert_eq!(f.eligible(false), ["foo/1.0"]);
    }

    #[test]
    fn kegs_under_an_old_name_belong_to_the_formula() {
        let f = fixture("3.0");
        f.keg_with("oldfoo", "1.0", serde_json::json!({}));
        f.keg("3.0", 0);
        // An alias rack that is a link to the real one is not counted twice.
        std::os::unix::fs::symlink("foo", f.cfg.rack("foo-alias")).unwrap();
        assert_eq!(installed_kegs(&f.cfg, &f.entry).len(), 2);
        assert_eq!(f.eligible(false), ["oldfoo/1.0"]);
    }

    #[test]
    fn an_unreadable_receipt_keeps_every_keg() {
        let f = fixture("3.0");
        let old = f.keg("1.0", 0);
        f.keg("3.0", 0);
        std::fs::write(old.join("INSTALL_RECEIPT.json"), "{ broken").unwrap();
        assert!(f.eligible(false).is_empty());
    }

    #[test]
    fn a_pin_is_found_under_any_name() {
        let f = fixture("3.0");
        let old = f.keg("1.0", 0);
        assert!(!is_pinned(&f.cfg, &f.entry));
        f.link(f.cfg.pinned_record("foo-alias"), &old);
        assert!(is_pinned(&f.cfg, &f.entry));
        assert_eq!(
            pinned_version(&f.cfg, &f.entry).map(|v| v.to_string()),
            Some("1.0".into())
        );
    }
}

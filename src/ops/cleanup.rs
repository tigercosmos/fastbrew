//! `cleanup` (port of `Library/Homebrew/cleanup.rb` and `cleanup/*.rb`):
//! remove old kegs, stale or old downloads, old logs, lock files and other
//! leftovers, uninstall dependencies nothing needs any more, and print
//! `==> This operation has freed approximately 1.2MB of disk space.`
//!
//! Which kegs may go is decided by [`installed::eligible_kegs_for_cleanup`],
//! which downloads are stale by [`Staleness`].

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use regex::Regex;

use crate::api::index::Index;
use crate::cask;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::keg::installed::{self, eligible_kegs_for_cleanup};
use crate::keg::{self, Keg};
use crate::model::FormulaEntry;
use crate::ops::autoremove::{self, skips_cleanup};
use crate::output;
use crate::platform::Host;
use crate::resolve;
use crate::version::Version;

/// `GH_ACTIONS_ARTIFACT_CLEANUP_DAYS`.
const GH_ACTIONS_ARTIFACT_CLEANUP_DAYS: u64 = 3;

/// `PackageManagerCache::DIRECTORIES`: caches of language package managers
/// that source builds fill. They are wiped whole.
const NESTED_CACHES: [&str; 18] = [
    "bundler_cache",
    "cabal_cache",
    "cargo_cache",
    "composer_cache",
    "gclient_cache",
    "gem_cache",
    "glide_home",
    "go_cache",
    "go_mod_cache",
    "hex_cache",
    "java_cache",
    "npm_cache",
    "nuget_cache",
    "pip_cache",
    "pnpm_cache",
    "uv_cache",
    "yarn_cache",
    "zig_cache",
];

/// `CONTENT_ADDRESSED_DIRECTORIES`: these verify what they read, so only
/// their old files go.
const CONTENT_ADDRESSED_CACHES: [&str; 2] = ["npm_cache", "pnpm_cache"];

#[derive(Debug, Clone, Default)]
pub struct CleanupOptions {
    pub dry_run: bool,
    pub scrub: bool,
    pub prune_days: Option<u64>,
    pub prune_prefix: bool,
    pub quiet: bool,
}

/// What a cache entry holds, which decides how its staleness is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    /// `$CACHE/*`: formula bottles, manifests, sources and patches.
    Formula,
    /// `$CACHE/Cask/*`.
    Cask,
    /// API metadata that only `--scrub` removes.
    ApiPackage,
    /// `$CACHE/api-source/<org>/<repo>/<head>/...`.
    ApiSource,
    /// `$CACHE/gh-actions-artifact/*`.
    GhActionsArtifact,
}

type CacheEntry = (PathBuf, EntryKind);

/// Accumulates what was (or would be) removed, like `Cleanup#disk_cleanup_size`.
struct Sweeper<'a> {
    cfg: &'a Config,
    index: &'a Index,
    opts: &'a CleanupOptions,
    freed: u64,
    seen: HashSet<PathBuf>,
    unremovable: Vec<PathBuf>,
    /// Collect the output instead of printing it (`InstallCleanupOutput`).
    buffer: Option<Vec<String>>,
    staleness: Staleness<'a>,
}

impl<'a> Sweeper<'a> {
    fn new(cfg: &'a Config, index: &'a Index, opts: &'a CleanupOptions) -> Sweeper<'a> {
        Sweeper {
            cfg,
            index,
            opts,
            freed: 0,
            seen: HashSet::new(),
            unremovable: Vec::new(),
            buffer: None,
            staleness: Staleness::new(cfg, index),
        }
    }

    fn days(&self) -> u64 {
        self.opts
            .prune_days
            .unwrap_or(self.cfg.cleanup_max_age_days)
    }

    fn say(&mut self, line: String) {
        match &mut self.buffer {
            Some(lines) => lines.push(line),
            None => println!("{line}"),
        }
    }

    /// `Cleanup#cleanup_path`. A failed removal is reported and frees nothing.
    fn remove(
        &mut self,
        path: &Path,
        remove: impl FnOnce(&Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        if !path.exists() && !path.is_symlink() {
            return Ok(());
        }
        if !self.seen.insert(path.to_path_buf()) {
            return Ok(());
        }
        let (files, bytes) = keg::disk_usage(path);
        let abv = crate::cli::fmt::abv(files, bytes);
        if self.opts.dry_run {
            self.say(format!("Would remove: {} ({abv})", path.display()));
        } else {
            self.say(format!("Removing: {}... ({abv})", path.display()));
            if let Err(e) = remove(path) {
                output::opoo(&format!("{e} - {}", path.display()));
                return Err(e);
            }
        }
        self.freed += bytes;
        Ok(())
    }

    fn remove_file(&mut self, path: &Path) {
        let _ = self.remove(path, |p| std::fs::remove_file(p));
    }

    fn remove_dir(&mut self, path: &Path) {
        let _ = self.remove(path, |p| std::fs::remove_dir_all(p));
    }
}

/// Empty `names` cleans everything (`Cleanup#clean!`).
pub fn cleanup(cfg: &Config, index: &Index, names: &[String], opts: &CleanupOptions) -> Result<()> {
    if opts.prune_prefix {
        prune_prefix_symlinks_and_directories(cfg, opts);
        return Ok(());
    }
    let mut sweeper = Sweeper::new(cfg, index, opts);
    if names.is_empty() {
        clean_all(&mut sweeper);
    } else {
        clean_named(&mut sweeper, names)?;
    }

    if sweeper.freed > 0 {
        let size = keg::disk_usage_readable(sweeper.freed);
        if opts.dry_run {
            output::ohai(&format!(
                "This operation would free approximately {size} of disk space."
            ));
        } else {
            output::ohai(&format!(
                "This operation has freed approximately {size} of disk space."
            ));
        }
    }
    if !sweeper.unremovable.is_empty() {
        let kegs: Vec<String> = sweeper
            .unremovable
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        output::ofail(&format!(
            "Could not remove these old kegs. Make sure you can write to:\n  {}",
            kegs.join("\n  ")
        ));
    }
    Ok(())
}

fn clean_named(sweeper: &mut Sweeper<'_>, names: &[String]) -> Result<()> {
    let (cfg, index) = (sweeper.cfg, sweeper.index);
    let protected = cfg.no_cleanup_formulae();
    for name in names {
        // `Formulary.resolve`: a rack of that name wins over an alias.
        let formula = if !name.contains('/') && cfg.rack(name).is_dir() {
            resolve::resolve_rack(cfg, index, name, false)
        } else {
            resolve::resolve_formula(cfg, index, name).map(|f| (f, false))
        };
        match formula {
            Err(e @ Error::NeedsDelegation { .. }) => return Err(e),
            Ok((entry, _)) if skips_cleanup(&entry, &protected) => {
                output::onoe(&format!(
                    "Refusing to clean {} because it is listed in {}!",
                    entry.name,
                    output::bold("HOMEBREW_NO_CLEANUP_FORMULAE")
                ));
            }
            Ok((entry, head)) => {
                clean_formula(sweeper, &entry, head, false);
                cleanup_unreferenced_downloads(sweeper);
            }
            // The rack of an unknown formula may still hold leftovers.
            Err(_) => clean_leftovers(sweeper, name),
        }
        if let Ok(cask) = resolve::resolve_cask(cfg, index, name) {
            clean_cask(sweeper, &cask.token);
            cleanup_unreferenced_downloads(sweeper);
        }
    }
    Ok(())
}

/// `Cleanup#cleanup_cask`. Homebrew leaves the Caskroom itself alone.
fn clean_cask(sweeper: &mut Sweeper<'_>, token: &str) {
    let cfg = sweeper.cfg;
    let prefix = format!("{token}--");
    let entries: Vec<CacheEntry> = children(&cfg.cache.join("Cask"))
        .into_iter()
        .filter(|p| base_name(p).starts_with(&prefix))
        .map(|p| (p, EntryKind::Cask))
        .collect();
    cleanup_cache_entries(sweeper, &entries);
    remove_ds_store(sweeper, &[cfg.caskroom().join(token)]);
    let lock = cfg.locks_dir().join(format!("{token}.cask.lock"));
    cleanup_lockfiles(sweeper, &[lock]);
}

fn clean_all(sweeper: &mut Sweeper<'_>) {
    let (cfg, index) = (sweeper.cfg, sweeper.index);
    let dry_run = sweeper.opts.dry_run;
    let protected = cfg.no_cleanup_formulae();

    let mut formulae: Vec<(FormulaEntry, bool)> = Vec::new();
    for rack in keg::installed_formula_names(cfg) {
        // `Formula.installed` leaves out a rack whose formula cannot be read.
        if let Ok((entry, head)) = resolve::resolve_rack(cfg, index, &rack, false)
            && !formulae.iter().any(|(f, _)| f.name == entry.name)
        {
            formulae.push((entry, head));
        }
    }
    formulae.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    for (entry, head) in &formulae {
        if !skips_cleanup(entry, &protected) {
            clean_formula(sweeper, entry, *head, sweeper.opts.quiet);
        }
    }

    autoremove::warn_about_autoremove_variable();
    if !cfg.no_autoremove()
        && let Err(e) = autoremove::autoremove(cfg, index, dry_run, &[], &[])
    {
        output::ofail(&e.to_string());
    }

    let entries = cache_entries(sweeper);
    cleanup_cache_entries(sweeper, &entries);
    cleanup_unreferenced_downloads(sweeper);
    if !dry_run {
        remove_empty_directories(&cfg.cache.join("api-source"));
    }
    cleanup_logs(sweeper);
    cleanup_temp_staging(sweeper);
    // `cleanup_reinstall_kegs`, plus fastbrew's own staging directories.
    for rack in racks_with_leftovers(cfg) {
        clean_leftovers(sweeper, &rack);
    }
    let locks: Vec<PathBuf> = children(&cfg.locks_dir());
    cleanup_lockfiles(sweeper, &locks);
    cleanup_python_site_packages(sweeper);
    prune_prefix_symlinks_and_directories(cfg, sweeper.opts);

    if !dry_run {
        for file in ["desc_cache.json", "linkage.db", "linkage.db.db"] {
            let _ = std::fs::remove_file(cfg.cache.join(file));
        }
        let mut roots = prefix_subdirectories(cfg);
        roots.push(cfg.cellar.clone());
        roots.push(cfg.caskroom());
        remove_ds_store(sweeper, &roots);
        touch(&cleaned_file(cfg));
    }
}

/// `PERIODIC_CLEAN_FILE`: when everything was cleaned last.
fn cleaned_file(cfg: &Config) -> PathBuf {
    cfg.cache.join(".cleaned")
}

fn touch(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .is_ok()
    {
        let _ = crate::fsutil::set_mtime(path, SystemTime::now());
    }
}

/// `Cleanup.install_clean!`: remove the older kegs of what was just installed
/// or upgraded, and its stale downloads.
///
/// The heading only appears when something was removed, and once in a run.
pub fn cleanup_after_install(
    cfg: &Config,
    index: &Index,
    formulae: &[FormulaEntry],
    cask_tokens: &[String],
) {
    if cfg.no_install_cleanup {
        return;
    }
    let formulae = formulae_to_clean(cfg, formulae);
    if formulae.is_empty() && cask_tokens.is_empty() {
        return;
    }
    let opts = CleanupOptions::default();
    let mut sweeper = Sweeper::new(cfg, index, &opts);
    sweeper.buffer = Some(Vec::new());
    for (entry, head) in &formulae {
        clean_formula(&mut sweeper, entry, *head, true);
    }
    for token in cask_tokens {
        clean_cask(&mut sweeper, token);
    }
    cleanup_unreferenced_downloads(&sweeper);
    let lines = sweeper.buffer.take().unwrap_or_default();
    if lines.is_empty() {
        return;
    }
    static HEADING: AtomicBool = AtomicBool::new(false);
    if !HEADING.swap(true, Ordering::Relaxed) {
        output::ohai("Cleanup");
    }
    println!("{}", lines.join("\n"));
    print_no_install_cleanup_disable_message_once(cfg);
}

/// What [`cleanup_after_install`] would remove right now, for the plan of an
/// upgrade.
pub fn preview_cleanup_after_install(cfg: &Config, index: &Index, formulae: &[FormulaEntry]) {
    if cfg.no_install_cleanup {
        return;
    }
    let opts = CleanupOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut sweeper = Sweeper::new(cfg, index, &opts);
    sweeper.buffer = Some(Vec::new());
    for (entry, head) in &formulae_to_clean(cfg, formulae) {
        clean_formula(&mut sweeper, entry, *head, false);
    }
    let lines = sweeper.buffer.take().unwrap_or_default();
    if !lines.is_empty() {
        output::ohai("Would `brew cleanup`");
        println!("{}", lines.join("\n"));
        print_no_install_cleanup_disable_message_once(cfg);
    }
}

/// `Cleanup.install_cleanup_formulae`, each with whether it is a HEAD install.
fn formulae_to_clean(cfg: &Config, formulae: &[FormulaEntry]) -> Vec<(FormulaEntry, bool)> {
    let protected = cfg.no_cleanup_formulae();
    formulae
        .iter()
        .filter(|f| !skips_cleanup(f, &protected) && installed::latest_version_installed(cfg, f))
        .map(|f| (f.clone(), installed::is_head_install(cfg, &f.name)))
        .collect()
}

/// `Cleanup.periodic_clean!`: a full `cleanup` after an install, upgrade or
/// reinstall when the last one is `HOMEBREW_CLEANUP_PERIODIC_FULL_DAYS` ago.
pub fn periodic_cleanup(cfg: &Config, index: &Index, dry_run: bool) {
    if cfg.no_install_cleanup {
        return;
    }
    let marker = cleaned_file(cfg);
    let Ok(cleaned) = std::fs::metadata(&marker).and_then(|m| m.modified()) else {
        touch(&marker);
        return;
    };
    let days = cfg.cleanup_periodic_full_days();
    if cleaned
        .elapsed()
        .is_ok_and(|age| age <= Duration::from_secs(days * 86_400))
        || cleaned.elapsed().is_err()
    {
        return;
    }
    if dry_run {
        output::ohai(&format!(
            "Would run `brew cleanup` which has not been run in the last {days} days"
        ));
    } else {
        output::ohai(&format!(
            "`brew cleanup` has not been run in the last {days} days, running now..."
        ));
    }
    print_no_install_cleanup_disable_message(cfg);
    if !dry_run {
        let opts = CleanupOptions {
            quiet: true,
            ..Default::default()
        };
        clean_all(&mut Sweeper::new(cfg, index, &opts));
    }
}

/// `Cleanup.puts_no_install_cleanup_disable_message_if_not_already!`.
fn print_no_install_cleanup_disable_message_once(cfg: &Config) {
    static PRINTED: AtomicBool = AtomicBool::new(false);
    if !PRINTED.swap(true, Ordering::Relaxed) {
        print_no_install_cleanup_disable_message(cfg);
    }
}

/// `Cleanup.puts_no_install_cleanup_disable_message`.
fn print_no_install_cleanup_disable_message(cfg: &Config) {
    if cfg.no_env_hints || cfg.no_install_cleanup {
        return;
    }
    println!("To skip automatic cleanup, set `HOMEBREW_NO_INSTALL_CLEANUP=1`.");
    println!("Hide these hints with `HOMEBREW_NO_ENV_HINTS=1` (see `man brew`).");
}

/// `Cleanup#cleanup_formula`, without its sweep of unreferenced downloads.
fn clean_formula(sweeper: &mut Sweeper<'_>, entry: &FormulaEntry, head: bool, quiet: bool) {
    let cfg = sweeper.cfg;
    let eligible = eligible_kegs_for_cleanup(cfg, entry, head, quiet);
    let mut racks: Vec<String> = eligible.iter().map(|k| k.name.clone()).collect();
    racks.extend(installed::possible_names(entry));
    let mut done: HashSet<String> = HashSet::new();
    for rack in racks {
        if done.insert(rack.clone()) {
            let kegs: Vec<&Keg> = eligible.iter().filter(|k| k.name == rack).collect();
            clean_rack(sweeper, entry, head, &rack, &kegs);
        }
    }

    let prefixes = [
        entry.name.clone(),
        format!("{}_bottle_manifest", entry.name),
    ];
    let entries: Vec<CacheEntry> = children(&cfg.cache)
        .into_iter()
        .filter(|p| {
            base_name(p)
                .split_once("--")
                .is_some_and(|(prefix, _)| prefixes.iter().any(|p| p == prefix))
        })
        .map(|p| (p, EntryKind::Formula))
        .collect();
    cleanup_cache_entries(sweeper, &entries);
    remove_ds_store(sweeper, &[cfg.rack(&entry.name)]);
    let lock = cfg.locks_dir().join(format!("{}.formula.lock", entry.name));
    cleanup_lockfiles(sweeper, &[lock]);
}

/// Remove `kegs` and the leftovers of killed installs from one rack.
///
/// Removing a keg is as destructive as `uninstall`, so it happens under the
/// rack's formula lock. `cleanup_keg` skips a keg it cannot remove with a
/// warning and carries on with the rest of the run, so contention is reported
/// the same way rather than aborting everything.
fn clean_rack(
    sweeper: &mut Sweeper<'_>,
    entry: &FormulaEntry,
    head: bool,
    rack: &str,
    kegs: &[&Keg],
) {
    let cfg = sweeper.cfg;
    // An empty rack goes too, so a run that finds nothing else to do still has
    // something to remove, and still needs the lock for it.
    if kegs.is_empty() && leftover_dirs(cfg, rack).is_empty() && !is_empty_rack(cfg, rack) {
        return;
    }
    // A dry run removes nothing, so it needs no lock.
    let lock = if sweeper.opts.dry_run {
        None
    } else {
        match keg::lock::lock_formula(cfg, rack) {
            Ok(lock) => Some(lock),
            Err(e) => {
                output::opoo(&e.to_string());
                return;
            }
        }
    };
    // Another process may have linked, pinned or removed a keg while the lock
    // was being taken.
    let still_eligible = eligible_kegs_for_cleanup(cfg, entry, head, true);
    for keg in kegs {
        if !still_eligible.iter().any(|k| k.path == keg.path) {
            continue;
        }
        let aliases = keg::link::rack_aliases(cfg, &keg.name);
        let removed = sweeper.remove(&keg.path, |path| {
            // `Cleanup#cleanup_keg` never unlinks: a linked keg is not eligible,
            // and unlinking would drop the current keg's alias records.
            std::fs::remove_dir_all(path)?;
            let _ = keg::link::remove_records(cfg, keg, &aliases, &entry.oldnames);
            Ok(())
        });
        if removed.is_err() {
            sweeper.unremovable.push(keg.path.clone());
        }
    }
    for path in leftover_dirs(cfg, rack) {
        sweeper.remove_dir(&path);
    }
    // `remove_dir` only succeeds on an empty directory. Removing one is a
    // write, so it happens only under the lock and never on a dry run.
    if lock.is_some() {
        let _ = std::fs::remove_dir(cfg.rack(rack));
    }
}

/// [`clean_rack`] for a rack no formula is known for.
fn clean_leftovers(sweeper: &mut Sweeper<'_>, rack: &str) {
    let unknown = FormulaEntry {
        name: rack.to_string(),
        ..Default::default()
    };
    clean_rack(sweeper, &unknown, false, rack, &[]);
}

/// Whether the rack exists and holds nothing at all.
fn is_empty_rack(cfg: &Config, name: &str) -> bool {
    std::fs::read_dir(cfg.rack(name)).is_ok_and(|mut entries| entries.next().is_none())
}

/// Directories a killed install or reinstall left in a rack.
///
/// `bottle::extract` unpacks into `$CELLAR/<name>/.fastbrew-<uuid>` and removes
/// it on the way out, and a replacing pour keeps the keg it displaced at
/// `$CELLAR/<name>/<version>.reinstall` until the install finishes; a process
/// that dies in between never gets to clear either. Homebrew sweeps the second
/// kind in `Cleanup#cleanup_reinstall_kegs` and has no equivalent of the first.
/// Callers hold the rack's formula lock, which keeps the sweep off a running
/// install's directories.
fn leftover_dirs(cfg: &Config, name: &str) -> Vec<PathBuf> {
    children(&cfg.rack(name))
        .into_iter()
        .filter(|p| {
            let name = base_name(p);
            p.is_dir()
                && (name.starts_with(".fastbrew-") || crate::bottle::extract::is_backup_name(&name))
        })
        .collect()
}

/// Rack names holding a staging directory or a reinstall backup.
fn racks_with_leftovers(cfg: &Config) -> Vec<String> {
    children(&cfg.cellar)
        .into_iter()
        .filter(|p| p.is_dir() && !p.is_symlink())
        .map(|p| base_name(&p))
        .filter(|name| !name.starts_with('.') && !leftover_dirs(cfg, name).is_empty())
        .collect()
}

// ------------------------------------------------------------------- cache

/// `Cleanup#cache_files`.
fn cache_entries(sweeper: &Sweeper<'_>) -> Vec<CacheEntry> {
    let cfg = sweeper.cfg;
    let mut entries: Vec<CacheEntry> = Vec::new();
    let mut add = |paths: Vec<PathBuf>, kind: EntryKind| {
        entries.extend(paths.into_iter().map(|p| (p, kind)));
    };
    add(children(&cfg.cache), EntryKind::Formula);
    add(children(&cfg.cache.join("Cask")), EntryKind::Cask);
    let api = cfg.cache_api();
    if sweeper.opts.scrub {
        // Keep this system's metadata with its sidecars; other systems' and
        // orphaned temporary files go.
        let current = format!("packages.{}.jws.json", Host::detect().bottle_tag());
        let kept: Vec<String> = ["", ".payload", ".payload.index", ".etag", ".etag.url"]
            .iter()
            .map(|suffix| format!("{current}{suffix}"))
            .collect();
        let old = children(&api.join("internal"))
            .into_iter()
            .filter(|p| {
                let name = base_name(p);
                name.starts_with("packages.") && name.contains(".jws.json") && !kept.contains(&name)
            })
            .collect();
        add(old, EntryKind::ApiPackage);
    }
    add(children(&api.join("cask")), EntryKind::ApiPackage);
    add(children(&api.join("formula")), EntryKind::ApiPackage);
    let sources = walkdir::WalkDir::new(cfg.cache.join("api-source"))
        .min_depth(4)
        .into_iter()
        .flatten()
        .filter(|e| !e.file_type().is_dir())
        .map(|e| e.into_path())
        .collect();
    add(sources, EntryKind::ApiSource);
    add(
        children(&cfg.cache.join("gh-actions-artifact")),
        EntryKind::GhActionsArtifact,
    );
    entries
}

/// `Cleanup#cleanup_cache`, without its sweep of unreferenced downloads.
fn cleanup_cache_entries(sweeper: &mut Sweeper<'_>, entries: &[CacheEntry]) {
    let days = sweeper.days();
    for (path, kind) in entries {
        let name = base_name(path);
        if *path == cleaned_file(sweeper.cfg) {
            continue;
        }
        if name.ends_with(".incomplete") {
            sweeper.remove_file(path);
            continue;
        }
        let is_dir = path.is_dir();
        if is_dir && NESTED_CACHES.contains(&name.as_str()) {
            if CONTENT_ADDRESSED_CACHES.contains(&name.as_str()) {
                prune_content_addressed_cache(sweeper, path);
            } else {
                // Go makes its cache read-only.
                if name.starts_with("go_") && !sweeper.opts.dry_run {
                    make_writable(path);
                }
                sweeper.remove_dir(path);
            }
            continue;
        }
        if is_older_than(path, days) {
            if path.is_symlink() || path.is_file() {
                sweeper.remove_file(path);
            } else if is_dir && name.contains("--") {
                sweeper.remove_dir(path);
            }
            continue;
        }
        // `--prune` replaces the (expensive) staleness check entirely.
        if sweeper.opts.prune_days.is_none()
            && sweeper.staleness.is_stale(path, *kind, sweeper.opts.scrub)
        {
            sweeper.remove_file(path);
        }
    }
}

/// `Cleanup#prune_content_addressed_cache`.
fn prune_content_addressed_cache(sweeper: &mut Sweeper<'_>, cache: &Path) {
    let days = sweeper.days();
    let old: Vec<PathBuf> = walkdir::WalkDir::new(cache)
        .into_iter()
        .flatten()
        .map(|e| e.into_path())
        .filter(|p| p.is_file() && (sweeper.opts.scrub || is_older_than(p, days)))
        .collect();
    if old.is_empty() {
        return;
    }
    sweeper.freed += old.iter().map(|p| keg::disk_usage(p).1).sum::<u64>();
    let count = output::plural(old.len() as u64, "file");
    if sweeper.opts.dry_run {
        sweeper.say(format!("Would prune {count} from: {}", cache.display()));
    } else {
        sweeper.say(format!("Pruning {count} from: {}...", cache.display()));
        for path in old {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn make_writable(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    // Parents come first, so a directory is readable before it is listed.
    for entry in walkdir::WalkDir::new(root).into_iter().flatten() {
        if !entry.path_is_symlink() {
            let mode = std::fs::Permissions::from_mode(0o755);
            let _ = std::fs::set_permissions(entry.path(), mode);
        }
    }
}

/// `Cleanup#cleanup_unreferenced_downloads`: files in `$CACHE/downloads` that
/// no symlink in the cache points at. Like Homebrew's, this prints nothing.
fn cleanup_unreferenced_downloads(sweeper: &Sweeper<'_>) {
    let cfg = sweeper.cfg;
    if sweeper.opts.dry_run {
        return;
    }
    let downloads = children(&cfg.cache_downloads());
    if downloads.is_empty() {
        return;
    }
    let referenced: HashSet<PathBuf> = cache_entries(sweeper)
        .into_iter()
        .filter(|(p, _)| p.is_symlink())
        .filter_map(|(p, _)| std::fs::canonicalize(p).ok())
        .collect();
    for path in downloads {
        if std::fs::canonicalize(&path).is_ok_and(|real| referenced.contains(&real)) {
            continue;
        }
        if base_name(&path).ends_with(".incomplete") {
            // Another process may be downloading it right now.
            if let Ok(_lock) = keg::lock::lock_download(cfg, &path) {
                let _ = std::fs::remove_file(&path);
            }
        } else if path.is_dir() && !path.is_symlink() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// `Cleanup#cleanup_empty_api_source_directories`.
fn remove_empty_directories(root: &Path) {
    for entry in walkdir::WalkDir::new(root)
        .min_depth(1)
        .contents_first(true)
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_dir() {
            let _ = std::fs::remove_dir(entry.path());
        }
    }
}

// --------------------------------------------------------------- staleness

/// A formula as `Cleanup.stale_formula?` sees it.
struct CachedFormula {
    entry: FormulaEntry,
    latest_installed: bool,
    /// Versions of the kegs that stay (`excluded_versions_from_cleanup`).
    kept_versions: HashSet<String>,
}

/// `Cleanup.stale?`: whether a download still belongs to something current.
struct Staleness<'a> {
    cfg: &'a Config,
    index: &'a Index,
    formulae: RefCell<HashMap<String, Option<Rc<CachedFormula>>>>,
}

impl<'a> Staleness<'a> {
    fn new(cfg: &'a Config, index: &'a Index) -> Staleness<'a> {
        Staleness {
            cfg,
            index,
            formulae: RefCell::default(),
        }
    }

    fn is_stale(&self, path: &Path, kind: EntryKind, scrub: bool) -> bool {
        if !path.is_file() {
            return false;
        }
        match kind {
            EntryKind::Formula => self.formula_is_stale(path, scrub),
            EntryKind::Cask => self.cask_is_stale(path, scrub),
            EntryKind::ApiPackage => scrub,
            EntryKind::ApiSource => scrub || self.api_source_is_stale(path),
            EntryKind::GhActionsArtifact => {
                scrub || is_older_than(path, GH_ACTIONS_ARTIFACT_CLEANUP_DAYS)
            }
        }
    }

    /// `Cleanup.cached_formula`.
    fn formula(&self, name: &str) -> Option<Rc<CachedFormula>> {
        if let Some(known) = self.formulae.borrow().get(name) {
            return known.clone();
        }
        let found = resolve::resolve_rack(self.cfg, self.index, name, true)
            .ok()
            .map(|(entry, head)| {
                let going = eligible_kegs_for_cleanup(self.cfg, &entry, head, true);
                Rc::new(CachedFormula {
                    latest_installed: installed::latest_version_installed(self.cfg, &entry),
                    kept_versions: installed::installed_kegs(self.cfg, &entry)
                        .iter()
                        .filter(|k| !going.iter().any(|g| g.path == k.path))
                        .map(|k| k.version.to_string())
                        .collect(),
                    entry,
                })
            });
        self.formulae
            .borrow_mut()
            .insert(name.to_string(), found.clone());
        found
    }

    /// `Cleanup.stale_formula?`.
    fn formula_is_stale(&self, path: &Path, scrub: bool) -> bool {
        if !self.cfg.cellar.is_dir() {
            return false;
        }
        let Some(name) = CacheName::parse(&base_name(path)) else {
            return false;
        };
        if let Some(formula) = name.formula.strip_suffix("_bottle_manifest") {
            return self
                .formula(formula)
                .is_some_and(|f| manifest_is_stale(&f, &name.version, scrub));
        }
        let Some(formula) = self.formula(&name.formula) else {
            return false;
        };
        let entry = &formula.entry;
        let version = Version::new(&name.version);
        let pkg_version = entry.pkg_version();
        let current = Version::new(&pkg_version);
        match name.resource.as_deref() {
            Some("patch") => {
                // Which patches a tap formula has is not extracted, so theirs
                // are left to the age limit.
                if !resolve::is_core_tap(&entry.tap) {
                    return false;
                }
                if !entry
                    .stable_patches
                    .iter()
                    .any(|p| p.to_string().contains(&name.version))
                {
                    return true;
                }
            }
            // Neither are a tap formula's resources. The API carries none, so
            // for core formulae a resource is judged like a bottle.
            Some(_) if !resolve::is_core_tap(&entry.tap) => return false,
            _ => {
                if formula.kept_versions.contains(&name.version) {
                    return false;
                }
                // `pkg_version.to_s > version` compares text in Homebrew: Ruby
                // converts the `Version` with `to_str`.
                if (formula.latest_installed && current.cmp(&version).is_ne())
                    || pkg_version > name.version
                {
                    return true;
                }
            }
        }
        (scrub && !formula.latest_installed) || bottle_file_is_outdated(entry, path)
    }

    /// `Cleanup.stale_cask?`.
    fn cask_is_stale(&self, path: &Path, scrub: bool) -> bool {
        let base = base_name(path);
        let Some((token, rest)) = base.split_once("--") else {
            return false;
        };
        let Ok(entry) = resolve::resolve_cask(self.cfg, self.index, token) else {
            return false;
        };
        let Some(version) = entry.version else {
            return true;
        };
        if !(rest == version || rest.starts_with(&format!("{version}."))) {
            return true;
        }
        if scrub
            && cask::installed_cask(self.cfg, token).map(|c| c.version) != Some(version.clone())
        {
            return true;
        }
        version == "latest" && is_older_than(path, self.cfg.cleanup_periodic_full_days())
    }

    /// `Cleanup.stale_api_source?` without a scrub.
    fn api_source_is_stale(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(self.cfg.cache.join("api-source")) else {
            return false;
        };
        let parts: Vec<String> = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let [org, repo, git_head, kind, .., file] = parts.as_slice() else {
            return false;
        };
        let Some(name) = file.strip_suffix(".rb") else {
            return false;
        };
        match kind.as_str() {
            // Cask sources are no longer downloaded, so cached ones are stale.
            "Cask" => true,
            "Formula" => {
                let tap = format!("{org}/{repo}").to_lowercase();
                if tap != "homebrew/homebrew-core" && tap != "homebrew/core" {
                    return false;
                }
                !self.index.has_formula(name)
                    || self.index.metadata().formula_tap_git_head != *git_head
            }
            _ => false,
        }
    }
}

/// A manifest goes when its bottle does and not before, so that a cached
/// bottle can still be verified offline.
fn manifest_is_stale(formula: &CachedFormula, cached: &str, scrub: bool) -> bool {
    static REBUILD: OnceLock<Regex> = OnceLock::new();
    let rebuild = REBUILD.get_or_init(|| Regex::new(r"-\d+$").expect("valid regex"));
    if formula.kept_versions.contains(cached)
        || formula
            .kept_versions
            .contains(rebuild.replace(cached, "").as_ref())
    {
        return false;
    }
    if scrub && !formula.latest_installed {
        return true;
    }
    let entry = &formula.entry;
    if entry.bottle_checksum.is_none() {
        return formula.latest_installed;
    }
    // `GitHubPackages.version_rebuild`.
    let mut current = entry.pkg_version();
    if entry.bottle_rebuild > 0 {
        current = format!("{current}-{}", entry.bottle_rebuild);
    }
    let order = Version::new(cached).cmp(&Version::new(&current));
    if formula.latest_installed {
        order.is_ne()
    } else {
        order.is_lt()
    }
}

/// `Utils::Bottles.file_outdated?`: the file is a bottle for another system or
/// an earlier rebuild.
fn bottle_file_is_outdated(entry: &FormulaEntry, path: &Path) -> bool {
    if entry.bottle_checksum.is_none() {
        return false;
    }
    let file = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let file = base_name(&file);
    let Some(parts) = bottle_extension().captures(&file) else {
        return false;
    };
    let tag = match entry.bottle_tag.as_deref() {
        Some(tag) => crate::model::sym(tag).to_string(),
        None => Host::detect().bottle_tag().to_string(),
    };
    let rebuild: u32 = parts
        .get(2)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0);
    parts[1] != tag || rebuild != entry.bottle_rebuild
}

/// `HOMEBREW_BOTTLES_EXTNAME_REGEX`.
fn bottle_extension() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\.([a-z0-9_]+)\.bottle\.(?:(\d+)\.)?tar\.gz$").expect("valid regex")
    })
}

/// A cache entry's name, `<formula>[--<resource>]--<version><extension>`,
/// taken apart the way `Cleanup.stale_formula?` does.
#[derive(Debug, PartialEq, Eq)]
struct CacheName {
    formula: String,
    resource: Option<String>,
    version: String,
}

impl CacheName {
    fn parse(base: &str) -> Option<CacheName> {
        let stem = base.strip_suffix(&extension(base)).unwrap_or(base);
        let version = stem
            .rsplit_once("--")
            .or_else(|| stem.rsplit_once('-'))
            .map(|(_, version)| version)
            .filter(|v| !v.trim().is_empty())?;
        let escaped = regex::escape(version);
        let formula = Regex::new(&format!(r"\A(.*?)(?:--.*?)*--?(?:{escaped})"))
            .ok()?
            .captures(base)?[1]
            .to_string();
        static VALID: OnceLock<Regex> = OnceLock::new();
        let valid = VALID.get_or_init(|| Regex::new(r"\A[\w+\-.@]+\z").expect("valid regex"));
        if formula == "." || formula == ".." || !valid.is_match(&formula) {
            return None;
        }
        let resource = Regex::new(&format!(r"\A.*?--(.*?)--?(?:{escaped})"))
            .ok()?
            .captures(base)
            .map(|c| c[1].to_string());
        Some(CacheName {
            formula,
            resource,
            version: version.to_string(),
        })
    }
}

/// `Pathname#extname` as Homebrew extends it: bottle and archive extensions
/// are kept whole, and the end of a version number is not an extension.
fn extension(base: &str) -> String {
    static ARCHIVE: OnceLock<Regex> = OnceLock::new();
    static VERSION: OnceLock<Regex> = OnceLock::new();
    let archive = ARCHIVE.get_or_init(|| {
        Regex::new(r"\.(?:tar|cpio|pax)\.(?:gz|bz2|lz|xz|zst|Z)\z").expect("valid regex")
    });
    let version = VERSION.get_or_init(|| Regex::new(r"\b\d+\.\d+[^.]*\z").expect("valid regex"));
    if let Some(m) = bottle_extension().find(base).or_else(|| archive.find(base)) {
        return m.as_str().to_string();
    }
    if version.is_match(base) && !base.ends_with(".7z") {
        return String::new();
    }
    Path::new(base)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default()
}

// ------------------------------------------------------------- other files

/// `Cleanup#cleanup_logs`: at most `HOMEBREW_CLEANUP_PERIODIC_FULL_DAYS` old.
fn cleanup_logs(sweeper: &mut Sweeper<'_>) {
    let days = sweeper.days().min(sweeper.cfg.cleanup_periodic_full_days());
    for dir in children(&sweeper.cfg.logs) {
        if dir.is_dir() && is_older_than(&dir, days) {
            sweeper.remove_dir(&dir);
        }
    }
}

/// `Cleanup#cleanup_temp_staging`: where Homebrew 7 keeps kegs and staged casks
/// aside during an upgrade.
fn cleanup_temp_staging(sweeper: &mut Sweeper<'_>) {
    let tmp = sweeper.cfg.prefix.join("var/homebrew/tmp");
    for path in [tmp.join(".cellar"), tmp.join(".caskroom")]
        .iter()
        .flat_map(|dir| children(dir))
    {
        if path.is_dir() && !path.is_symlink() {
            sweeper.remove_dir(&path);
        } else {
            sweeper.remove_file(&path);
        }
    }
}

/// `Cleanup#cleanup_lockfiles`: remove the lock files nothing holds.
fn cleanup_lockfiles(sweeper: &Sweeper<'_>, paths: &[PathBuf]) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    if sweeper.opts.dry_run {
        return;
    }
    for path in paths {
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
        else {
            continue;
        };
        let Ok(opened) = file.metadata() else {
            continue;
        };
        if !opened.is_file() {
            continue;
        }
        // SAFETY: `file` is open for the duration of the call.
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        // Another process may have replaced the file before the lock was taken;
        // unlinking its new one would let two processes hold "the" lock.
        let same = std::fs::symlink_metadata(path)
            .is_ok_and(|now| now.ino() == opened.ino() && now.dev() == opened.dev());
        if locked && same {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `Cleanup#cleanup_python_site_packages`: old bytecode in the top-level
/// `__pycache__`, and package directories that hold nothing but bytecode.
fn cleanup_python_site_packages(sweeper: &mut Sweeper<'_>) {
    let days = sweeper.days();
    let is_pyc = |p: &Path| p.extension().is_some_and(|e| e == "pyc");
    let files = |dir: &Path| -> Vec<PathBuf> {
        walkdir::WalkDir::new(dir)
            .into_iter()
            .flatten()
            .map(|e| e.into_path())
            .filter(|p| !p.is_dir())
            .collect()
    };
    let mut unused: Vec<PathBuf> = Vec::new();
    let mut orphaned: Vec<PathBuf> = Vec::new();
    for python in children(&sweeper.cfg.prefix.join("lib")) {
        if !base_name(&python).starts_with("python") {
            continue;
        }
        for child in children(&python.join("site-packages")) {
            let name = base_name(&child);
            if !child.is_dir() || name.ends_with("-info") {
                continue;
            }
            let files = files(&child);
            if name == "__pycache__" {
                unused.extend(
                    files
                        .into_iter()
                        .filter(|p| is_pyc(p) && is_older_than(p, days)),
                );
            } else if files.iter().all(|p| is_pyc(p)) {
                orphaned.extend(files);
            }
        }
    }
    for path in unused.into_iter().chain(orphaned) {
        sweeper.remove_file(&path);
    }
}

/// `Cleanup#rm_ds_store`.
fn remove_ds_store(sweeper: &Sweeper<'_>, roots: &[PathBuf]) {
    if sweeper.opts.dry_run {
        return;
    }
    for root in roots.iter().filter(|r| r.is_dir()) {
        for entry in walkdir::WalkDir::new(root).into_iter().flatten() {
            if entry.file_name() == ".DS_Store" {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// `Keg.prefix_subdirectories`.
fn prefix_subdirectories(cfg: &Config) -> Vec<PathBuf> {
    [
        "Frameworks",
        "bin",
        "etc",
        "include",
        "lib",
        "opt",
        "sbin",
        "share",
        "var/homebrew/linked",
        // Formulae may link into an existing libexec directory.
        "libexec",
    ]
    .iter()
    .map(|d| cfg.prefix.join(d))
    .filter(|d| d.is_dir())
    .collect()
}

/// `Cleanup#prune_prefix_symlinks_and_directories`.
pub fn prune_prefix_symlinks_and_directories(cfg: &Config, opts: &CleanupOptions) {
    let roots = prefix_subdirectories(cfg);
    let mut links = 0usize;
    let mut dirs_removed = 0usize;
    let mut dirs: Vec<PathBuf> = Vec::new();
    // What a dry run would have left in each directory.
    let mut remaining: HashMap<PathBuf, usize> = HashMap::new();

    for root in &roots {
        for entry in walkdir::WalkDir::new(root)
            .sort_by_file_name()
            .into_iter()
            .flatten()
        {
            let path = entry.path().to_path_buf();
            if entry.path_is_symlink() {
                if path.exists() {
                    continue;
                }
                if opts.dry_run {
                    println!("Would remove (broken link): {}", path.display());
                    if let Some(count) = path.parent().and_then(|d| remaining.get_mut(d)) {
                        *count -= 1;
                    }
                } else if std::fs::remove_file(&path).is_ok() {
                    links += 1;
                }
            } else if path.is_dir() && !roots.contains(&path) {
                if opts.dry_run {
                    remaining.insert(path.clone(), children(&path).len());
                }
                dirs.push(path);
            }
        }
    }
    for dir in dirs.iter().rev() {
        if opts.dry_run {
            if remaining.get(dir) == Some(&0) {
                println!("Would remove (empty directory): {}", dir.display());
                if let Some(count) = dir.parent().and_then(|d| remaining.get_mut(d)) {
                    *count -= 1;
                }
            }
        } else if std::fs::remove_dir(dir).is_ok() {
            dirs_removed += 1;
        }
    }

    // Broken Caskroom links, then the count line.
    for path in children(&cfg.caskroom()) {
        if !path.is_symlink() || path.exists() {
            continue;
        }
        if opts.dry_run {
            println!("Would remove (broken link): {}", path.display());
        } else if std::fs::remove_file(&path).is_ok() {
            links += 1;
        }
    }
    if opts.dry_run || (links == 0 && dirs_removed == 0) {
        return;
    }
    let mut line = format!("Pruned {links} symbolic links ");
    if dirs_removed > 0 {
        line.push_str(&format!("and {dirs_removed} directories "));
    }
    println!("{line}from {}", cfg.prefix.display());
}

// ------------------------------------------------------------------ helpers

fn base_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// The entries of a directory, sorted; empty when it cannot be read.
fn children(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut out: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    out.sort();
    out
}

/// `Cleanup.prune?`: a broken symlink, or a file whose mtime and ctime are both
/// older than `days`. Zero days means everything.
fn is_older_than(path: &Path, days: u64) -> bool {
    if days == 0 || (path.is_symlink() && !path.exists()) {
        return true;
    }
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(days * 86_400)) else {
        return false;
    };
    // `Pathname#mtime` follows a symlink to the download.
    let Ok(md) = std::fs::metadata(path) else {
        return false;
    };
    let ctime = SystemTime::UNIX_EPOCH + Duration::from_secs(md.ctime().max(0) as u64);
    md.modified().is_ok_and(|m| m < cutoff) && ctime < cutoff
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

    /// `jq` 1.8.2 with bottle rebuild 1, `hello` 2.0 with a bottle for every
    /// system, and the cask `ghostty` 1.1.3.
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = Config::for_test(tmp.path());
        cfg.no_install_cleanup = false;
        std::fs::create_dir_all(&cfg.cellar).unwrap();
        let index = Index::for_test(
            &cfg,
            &json!({
                "formula_tap_git_head": "cafe",
                "formulae": {
                    "jq": {"stable_version": "1.8.2", "bottle_checksum": "ab", "bottle_rebuild": 1,
                        "stable_patches": []},
                    "hello": {"stable_version": "2.0", "bottle_checksum": "cd",
                        "bottle_tag": ":all"},
                },
                "casks": {"ghostty": {"version": "1.1.3"}, "nightly": {"version": "latest"}},
            }),
        );
        Fixture {
            _tmp: tmp,
            cfg,
            index,
        }
    }

    impl Fixture {
        fn keg(&self, name: &str, version: &str) -> PathBuf {
            let path = self.cfg.rack(name).join(version);
            std::fs::create_dir_all(&path).unwrap();
            let receipt = json!({"installed_on_request": true, "source": {"spec": "stable",
                "tap": "homebrew/core", "versions": {"stable": version, "version_scheme": 0}}});
            std::fs::write(path.join("INSTALL_RECEIPT.json"), receipt.to_string()).unwrap();
            path
        }

        fn file(&self, relative: &str) -> PathBuf {
            let path = self.cfg.cache.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x").unwrap();
            path
        }

        /// A bottle as `fetch` caches it: a symlink into `downloads`.
        fn bottle(&self, name: &str, version: &str, extension: &str) -> PathBuf {
            let file = format!("downloads/0a1b--{name}--{version}{extension}");
            self.file(&file);
            let link = self.cfg.cache.join(format!("{name}--{version}"));
            std::os::unix::fs::symlink(file, &link).unwrap();
            link
        }

        fn stale(&self, path: &Path, kind: EntryKind, scrub: bool) -> bool {
            Staleness::new(&self.cfg, &self.index).is_stale(path, kind, scrub)
        }

        fn stale_formula(&self, path: &Path) -> (bool, bool) {
            (
                self.stale(path, EntryKind::Formula, false),
                self.stale(path, EntryKind::Formula, true),
            )
        }

        fn cleanup(&self, names: &[&str], opts: &CleanupOptions) {
            let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
            cleanup(&self.cfg, &self.index, &names, opts).unwrap();
        }
    }

    fn tag() -> String {
        Host::detect().bottle_tag().to_string()
    }

    #[test]
    fn cache_names_are_taken_apart_like_homebrew_does() {
        let parse = |base: &str| {
            let name = CacheName::parse(base).unwrap();
            (name.formula, name.resource, name.version)
        };
        let plain = |f: &str, v: &str| (f.to_string(), None, v.to_string());
        assert_eq!(parse("jq--1.8.2"), plain("jq", "1.8.2"));
        assert_eq!(
            parse("jq--1.8.2.arm64_tahoe.bottle.1.tar.gz"),
            plain("jq", "1.8.2")
        );
        assert_eq!(parse("jq--1.8.2.tar.xz"), plain("jq", "1.8.2"));
        assert_eq!(parse("openssl@3--3.1_2.zip"), plain("openssl@3", "3.1_2"));
        assert_eq!(
            parse("jq_bottle_manifest--1.8.2-1"),
            plain("jq_bottle_manifest", "1.8.2-1")
        );
        assert_eq!(
            parse("yt-dlp--certifi--2024.1.tar.gz"),
            (
                "yt-dlp".to_string(),
                Some("certifi".to_string()),
                "2024.1".to_string()
            )
        );
        assert_eq!(CacheName::parse("api"), None);
        assert_eq!(extension("a-1.2.7z"), ".7z");
        assert_eq!(extension("a-1.2"), "");
        assert_eq!(extension("a.patch"), ".patch");
    }

    #[test]
    fn a_bottle_is_stale_once_its_version_is() {
        let f = fixture();
        let current = format!(".{}.bottle.1.tar.gz", tag());
        // Not installed: only an older version is stale, and a scrub takes all.
        let new = f.bottle("jq", "1.8.2", &current);
        let old = f.bottle("jq", "1.8.1", &current);
        let newer = f.bottle("jq", "1.9.0", &current);
        let text = f.bottle("jq", "1.10.0", &current);
        assert_eq!(f.stale_formula(&text), (true, true), "less as text");
        assert_eq!(f.stale_formula(&new), (false, true));
        assert_eq!(f.stale_formula(&old), (true, true));
        assert_eq!(f.stale_formula(&newer), (false, true));
        // Installed: any other version is stale, and a scrub keeps this one.
        f.keg("jq", "1.8.2");
        assert_eq!(f.stale_formula(&new), (false, false));
        assert_eq!(f.stale_formula(&old), (true, true));
        assert_eq!(f.stale_formula(&newer), (true, true));
    }

    #[test]
    fn a_bottle_of_a_keg_that_stays_is_kept() {
        let f = fixture();
        let old_keg = f.keg("jq", "1.8.1");
        f.keg("jq", "1.8.2");
        let old = f.bottle("jq", "1.8.1", ".tar.gz");
        assert_eq!(f.stale_formula(&old), (true, true));
        let record = f.cfg.linked_record("jq");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&old_keg, record).unwrap();
        assert_eq!(f.stale_formula(&old), (false, false));
    }

    #[test]
    fn a_bottle_for_another_system_or_rebuild_is_stale() {
        let f = fixture();
        let other_rebuild = f.bottle("jq", "1.8.2", &format!(".{}.bottle.tar.gz", tag()));
        assert_eq!(f.stale_formula(&other_rebuild), (true, true));
        std::fs::remove_file(&other_rebuild).unwrap();
        let other_system = f.bottle("jq", "1.8.2", ".x86_64_plan9.bottle.1.tar.gz");
        assert!(f.stale_formula(&other_system).0);
        let everywhere = f.bottle("hello", "2.0", ".all.bottle.tar.gz");
        assert!(!f.stale_formula(&everywhere).0);
    }

    #[test]
    fn a_manifest_goes_when_its_bottle_does() {
        let f = fixture();
        let current = f.file("jq_bottle_manifest--1.8.2-1");
        let no_rebuild = f.file("jq_bottle_manifest--1.8.2");
        let old = f.file("jq_bottle_manifest--1.8.1-2");
        let newer = f.file("jq_bottle_manifest--1.9.0");
        assert_eq!(f.stale_formula(&current), (false, true));
        assert_eq!(f.stale_formula(&no_rebuild), (true, true));
        assert_eq!(f.stale_formula(&old), (true, true));
        assert_eq!(f.stale_formula(&newer), (false, true));
        // Every manifest of an installed version stays, whatever its rebuild.
        f.keg("jq", "1.8.2");
        assert_eq!(f.stale_formula(&current), (false, false));
        assert_eq!(f.stale_formula(&no_rebuild), (false, false));
        assert_eq!(f.stale_formula(&old), (true, true));
        assert_eq!(f.stale_formula(&newer), (true, true));
    }

    #[test]
    fn downloads_of_unknown_formulae_are_left_to_the_age_limit() {
        let f = fixture();
        assert_eq!(f.stale_formula(&f.file("nope--1.0")), (false, false));
        assert_eq!(
            f.stale_formula(&f.file("nope_bottle_manifest--1.0")),
            (false, false)
        );
        // Directories (Git checkouts) are never judged by version.
        let dir = f.cfg.cache.join("jq--git");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(f.stale_formula(&dir), (false, false));
    }

    #[test]
    fn a_cask_download_is_stale_unless_it_is_the_current_version() {
        let f = fixture();
        let stale =
            |name: &str, scrub| f.stale(&f.file(&format!("Cask/{name}")), EntryKind::Cask, scrub);
        assert!(!stale("ghostty--1.1.3.dmg", false));
        assert!(!stale("ghostty--1.1.3", false));
        assert!(stale("ghostty--1.1.30.dmg", false));
        assert!(stale("ghostty--1.1.2.dmg", false));
        assert!(stale("ghostty--1.1.3.dmg", true), "it is not installed");
        assert!(!stale("nightly--latest.zip", false), "it is new");
        assert!(!stale("unknown--1.0.dmg", true));
    }

    #[test]
    fn a_scrub_keeps_this_systems_metadata() {
        let f = fixture();
        let base = format!("api/internal/packages.{}.jws.json", tag());
        let kept: Vec<PathBuf> = ["", ".payload", ".etag", ".etag.url"]
            .iter()
            .map(|s| f.file(&format!("{base}{s}")))
            .collect();
        let gone: Vec<PathBuf> = [
            "api/internal/packages.x86_64_plan9.jws.json".to_string(),
            "api/internal/packages.x86_64_plan9.jws.json.etag".to_string(),
            format!("{base}.new"),
            "api/cask/ghostty.json".to_string(),
        ]
        .iter()
        .map(|p| f.file(p))
        .collect();
        let plain = CleanupOptions::default();
        f.cleanup(&[], &plain);
        assert!(gone.iter().all(|p| p.exists()));
        f.cleanup(
            &[],
            &CleanupOptions {
                scrub: true,
                ..plain
            },
        );
        assert!(kept.iter().all(|p| p.exists()));
        assert!(gone.iter().all(|p| !p.exists()));
        // Nothing but the package index is fastbrew's own.
        assert!(f.cfg.cache_fastbrew().is_dir());
    }

    #[test]
    fn package_manager_caches_are_wiped_or_pruned() {
        let f = fixture();
        let cargo = f.file("cargo_cache/registry/a");
        let npm = f.file("npm_cache/_cacache/a");
        f.cleanup(
            &[],
            &CleanupOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        assert!(cargo.exists());
        f.cleanup(&[], &CleanupOptions::default());
        assert!(!f.cfg.cache.join("cargo_cache").exists());
        assert!(npm.exists(), "recent files stay");
        f.cleanup(
            &[],
            &CleanupOptions {
                prune_days: Some(0),
                ..Default::default()
            },
        );
        assert!(!npm.exists());
        assert!(f.cfg.cache.join("npm_cache").is_dir());
    }

    #[test]
    fn a_download_goes_with_its_last_symlink() {
        let f = fixture();
        f.keg("jq", "1.8.2");
        let old = f.bottle("jq", "1.8.1", ".tar.gz");
        let new = f.bottle("jq", "1.8.2", ".tar.gz");
        let downloads = f.cfg.cache_downloads();
        let old_file = downloads.join("0a1b--jq--1.8.1.tar.gz");
        let partial = f.file("downloads/0a1b--hello--2.0.tar.gz.incomplete");
        let held = keg::lock::lock_download(&f.cfg, &partial).unwrap();
        f.cleanup(&["jq"], &CleanupOptions::default());
        assert!(!old.is_symlink() && !old_file.exists());
        assert!(new.exists());
        assert!(partial.exists(), "another process is writing it");
        drop(held);
        f.cleanup(&["jq"], &CleanupOptions::default());
        assert!(!partial.exists());
    }

    #[test]
    fn a_full_cleanup_sweeps_what_homebrew_leaves_aside() {
        let f = fixture();
        f.keg("jq", "1.8.2");
        let old = f.keg("jq", "1.8.1");
        let touch = |p: PathBuf| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x").unwrap();
            p
        };
        let aside = touch(f.cfg.prefix.join("var/homebrew/tmp/.cellar/jq/1.8.0/x"));
        let lock = touch(f.cfg.locks_dir().join("jq.formula.lock"));
        let site = f.cfg.prefix.join("lib/python3.13/site-packages");
        let orphan = touch(site.join("gone/a.pyc"));
        let live = touch(site.join("live/a.pyc"));
        touch(site.join("live/a.py"));
        let store = touch(f.cfg.prefix.join("lib/.DS_Store"));
        f.cleanup(&[], &CleanupOptions::default());
        for path in [&old, &aside, &lock, &orphan, &store] {
            assert!(!path.exists(), "{}", path.display());
        }
        assert!(live.exists());
        assert!(f.cfg.cache.join(".cleaned").is_file());
    }

    #[test]
    fn a_full_cleanup_is_due_after_a_month() {
        let f = fixture();
        f.keg("jq", "1.8.2");
        let old = f.keg("jq", "1.8.1");
        let marker = cleaned_file(&f.cfg);
        // The first run only starts the clock.
        periodic_cleanup(&f.cfg, &f.index, false);
        assert!(marker.is_file() && old.exists());
        let age = |days: u64| {
            let then = SystemTime::now() - Duration::from_secs(days * 86_400);
            crate::fsutil::set_mtime(&marker, then).unwrap();
        };
        age(29);
        periodic_cleanup(&f.cfg, &f.index, false);
        assert!(old.exists());
        age(31);
        periodic_cleanup(&f.cfg, &f.index, true);
        assert!(old.exists(), "a dry run only says so");
        periodic_cleanup(&f.cfg, &f.index, false);
        assert!(!old.exists());
    }

    #[test]
    fn prune_compares_against_the_age_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        std::fs::write(&path, b"x").unwrap();
        assert!(is_older_than(&path, 0), "days: 0 means everything");
        assert!(!is_older_than(&path, 1));
        let old = SystemTime::now() - Duration::from_secs(40 * 86_400);
        crate::fsutil::set_mtime(&path, old).unwrap();
        // ctime cannot be moved back, so a freshly created file is never
        // pruned by age alone, exactly like Homebrew's `prune?`.
        assert!(!is_older_than(&path, 30));
        let broken = tmp.path().join("broken");
        std::os::unix::fs::symlink("nowhere", &broken).unwrap();
        assert!(is_older_than(&broken, 30));
    }
}

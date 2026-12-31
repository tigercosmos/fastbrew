//! Which installed casks `upgrade --cask` replaces, and the records of an app
//! that has updated itself (port of `cask/upgrade.rb`, `cask/upgrade/*` and
//! `cask/cask/outdated.rb`). The replacement itself is in [`super::install`].

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::api::index::Index;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::model::CaskEntry;
use crate::ops::upgrade::{Summary, VersionChange, packages, version_changes};
use crate::output;

use super::artifacts::{self, ArtifactOptions, ArtifactSpec, CaskContext};
use super::config::CaskDirs;
use super::download::DownloadOptions;
use super::install::{self, CaskInstallOptions};
use super::{InstalledCask, auto_updates, metadata, perms};

/// `--greedy`, `--greedy-latest` and `--greedy-auto-updates`: which of the
/// casks that keep themselves current an outdated check still considers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Greedy {
    /// `--greedy`: both of the below.
    pub all: bool,
    /// `--greedy-latest`: `version :latest` casks.
    pub latest: bool,
    /// `--greedy-auto-updates`: `auto_updates true` casks.
    pub auto_updates: bool,
}

impl Greedy {
    /// What `Cask::Upgrade.outdated_casks` uses for a cask named on the
    /// command line (`outdated?(greedy: true)`).
    pub const ALL: Greedy = Greedy {
        all: true,
        latest: true,
        auto_updates: true,
    };

    pub fn latest(self) -> bool {
        self.all || self.latest
    }

    pub fn auto_updates(self) -> bool {
        self.all || self.auto_updates
    }

    /// `HOMEBREW_UPGRADE_GREEDY`, and `HOMEBREW_UPGRADE_GREEDY_CASKS` for the
    /// casks it lists.
    pub fn with_env(self, token: &str) -> Greedy {
        let listed = std::env::var("HOMEBREW_UPGRADE_GREEDY_CASKS")
            .is_ok_and(|list| list.split_whitespace().any(|t| t == token));
        Greedy {
            all: self.all || listed || perms::env_flag("HOMEBREW_UPGRADE_GREEDY"),
            ..self
        }
    }
}

/// `Cask#outdated_version`: whether an upgrade would replace `installed`.
pub fn is_outdated(
    cfg: &Config,
    cask: &CaskEntry,
    installed: &InstalledCask,
    greedy: Greedy,
) -> bool {
    match cask.version.as_deref() {
        // A `version :latest` cask carries no version to compare, so Homebrew
        // fetches the container again and compares its checksum.
        Some("latest") => greedy.latest() && outdated_download_sha(cfg, cask, installed),
        _ => versioned_outdated(cfg, cask, installed, greedy),
    }
}

/// `Cask#outdated_version` for a cask that has a version, which is the part
/// that needs no download.
pub fn versioned_outdated(
    cfg: &Config,
    cask: &CaskEntry,
    installed: &InstalledCask,
    greedy: Greedy,
) -> bool {
    let Some(version) = cask.version.as_deref() else {
        return false;
    };
    if version == installed.version {
        return false;
    }
    if auto_updates::is_auto_updates_app(cask) {
        // The app says what it is, so this needs no `--greedy`.
        return (greedy.auto_updates()
            || !perms::env_flag("HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS"))
            && auto_updates::check(cfg, cask, installed).outdated;
    }
    !cask.auto_updates || greedy.auto_updates()
}

/// `Cask#outdated_download_sha?`: fetch the container and compare its sha256
/// with `LATEST_DOWNLOAD_SHA256`, recorded when the cask was installed. A
/// missing record, or a download that cannot be checksummed, counts as
/// outdated exactly as `checksumable?` returning false does.
///
/// `Cask#new_download_sha` downloads with `verify_download_integrity: false`,
/// which for a `:latest` cask means asking the server rather than trusting the
/// cache: the container it carries is the only thing that can have changed, so
/// a cached copy always answers "not outdated" and the cask can never be
/// upgraded again.
fn outdated_download_sha(cfg: &Config, cask: &CaskEntry, installed: &InstalledCask) -> bool {
    let recorded = std::fs::read_to_string(installed.download_sha_path())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if recorded.is_empty() {
        return true;
    }
    super::download::download_cask(
        cfg,
        cask,
        DownloadOptions {
            quiet: true,
            // A check never changes what is installed, so it never needs to
            // touch the download's quarantine metadata either.
            no_quarantine: true,
            refresh: true,
        },
    )
    .and_then(|path| super::download::file_sha256(&path))
    .map(|current| current != recorded)
    .unwrap_or(true)
}

/// `Cask::Upgrade.outdated_casks`' wording for a named cask it is skipping.
fn not_upgrading_reason(cask: &CaskEntry) -> &'static str {
    if cask.version.is_none() {
        "no version is available for the current platform"
    } else if auto_updates::is_auto_updates_app(cask) {
        "no newer app version was detected"
    } else if cask.is_latest() {
        "the downloaded artifact has not changed"
    } else {
        "the latest version is already installed"
    }
}

/// Whether `Cask::Upgrade.outdated_casks` keeps this cask, saying why when it
/// does not. An app that has updated itself gets its records refreshed, unless
/// `opts` asks for a dry run.
pub(super) fn wants_upgrade(
    cfg: &Config,
    index: Option<&Index>,
    cask: &CaskEntry,
    installed: &InstalledCask,
    greedy: Greedy,
    named: bool,
    opts: &CaskInstallOptions,
) -> bool {
    let skip = |reason: &str| {
        if !opts.quiet {
            output::opoo(&format!("Not upgrading {}, {reason}", cask.token));
        }
        false
    };
    if install::is_disabled(cask) {
        let message = install::deprecate_disable_message(cask).unwrap_or_default();
        return skip(&format!("it is {message}"));
    }
    // A cask named on the command line is checked greedily.
    let greedy = if named {
        Greedy::ALL
    } else {
        greedy.with_env(&cask.token)
    };
    if is_outdated(cfg, cask, installed, greedy) {
        return true;
    }
    if !opts.dry_run
        && auto_updates::is_auto_updates_app(cask)
        && cask.version.as_deref() != Some(installed.version.as_str())
        && !super::is_pinned(cfg, &cask.token)
        && auto_updates::check(cfg, cask, installed).self_updated
        && let Err(error) = refresh_self_update(cfg, index, cask, installed)
    {
        output::ofail(&format!(
            "Could not refresh the installed caskfile for {}: {error}",
            cask.full_token()
        ));
    }
    // The sweep over every installed cask says nothing about the ones that
    // are current.
    if named {
        skip(not_upgrading_reason(cask))
    } else {
        false
    }
}

/// `Not upgrading 1 pinned package:`, the failure for a pinned cask that was
/// named on the command line.
pub(super) fn report_pinned(pinned: &[(CaskEntry, InstalledCask)], list: bool) {
    if pinned.is_empty() {
        return;
    }
    output::ofail(&format!(
        "Not upgrading {} pinned {}:",
        pinned.len(),
        packages(pinned.len())
    ));
    if list {
        let changes: Vec<VersionChange> = pinned.iter().map(version_change).collect();
        eprintln!("{}", version_changes(&changes).join("\n"));
    }
}

/// An upgrade as the summaries show it.
fn version_change((cask, installed): &(CaskEntry, InstalledCask)) -> VersionChange {
    VersionChange {
        name: cask.full_token(),
        old_version: Some(installed.version.clone()),
        new_version: cask.version.clone().unwrap_or_else(|| "latest".into()),
        size: None,
    }
}

/// `Cask::Upgrade.upgrade_pairs`' hints about what the sweep leaves out.
fn print_greedy_hints(greedy: Greedy, any_auto_updates: bool) {
    let mut lines: Vec<&str> = Vec::new();
    if !greedy.auto_updates && any_auto_updates {
        lines.extend([
            "Also trying to upgrade casks that update themselves (`auto_updates true`).",
            "To skip these upgrades, set `HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS=1`.",
        ]);
    }
    match (greedy.auto_updates, greedy.latest) {
        (false, false) => lines.extend([
            "Some self-updating apps and casks without a fixed version may still require",
            "`--greedy`, `HOMEBREW_UPGRADE_GREEDY` or `HOMEBREW_UPGRADE_GREEDY_CASKS`.",
        ]),
        (true, false) => {
            lines.push("To include casks without a fixed version, pass `--greedy-latest`.");
        }
        (false, true) => {
            lines.push("Some self-updating apps may still require `--greedy-auto-updates`.");
        }
        (true, true) => {}
    }
    if !lines.is_empty() {
        lines.push("Hide these hints with `HOMEBREW_NO_ENV_HINTS=1` (see `man brew`).");
        println!("{}", lines.join("\n"));
    }
}

/// `Artifact::Installer#manual_install`: the user has to run the installer.
fn needs_manual_installer(cask: &CaskEntry) -> bool {
    cask.artifacts().iter().any(|artifact| {
        artifact.kind == "installer"
            && artifacts::spread(&artifact.args)
                .iter()
                .any(|arg| arg.get(":manual").is_some())
    })
}

/// The part of `Cask::Upgrade.upgrade_casks!` that decides: the casks to
/// upgrade, which it records in `summary` along with those it leaves out.
/// `hints` says whether the user is about to see a plan.
pub fn plan_casks(
    cfg: &Config,
    index: &Index,
    casks: &[CaskEntry],
    greedy: Greedy,
    opts: &CaskInstallOptions,
    hints: bool,
    summary: &mut Summary,
) -> Result<Vec<(CaskEntry, InstalledCask)>> {
    // An empty list is `brew upgrade --cask` with no arguments: every
    // installed cask, each resolved through the tap it came from.
    let named = !casks.is_empty();
    let targets: Vec<CaskEntry> = if named {
        casks.to_vec()
    } else {
        super::installed_casks(cfg)
            .into_iter()
            .filter_map(|c| {
                let reference = crate::deps::installed_cask_reference(cfg, &c.token);
                crate::resolve::resolve_cask(cfg, index, &reference).ok()
            })
            .collect()
    };

    // `UpgradeCmd#prefetch_outdated_casks!` selects quietly; only a dry run says
    // why a named cask stays.
    let selection = CaskInstallOptions {
        quiet: opts.quiet || !opts.dry_run,
        ..opts.clone()
    };
    let mut upgrades: Vec<(CaskEntry, InstalledCask)> = Vec::new();
    for cask in targets {
        let Some(installed) = super::installed_cask(cfg, &cask.token) else {
            if !named {
                continue;
            }
            return Err(Error::user(format!(
                "Cask '{}' is not installed.",
                cask.token
            )));
        };
        if install::is_disabled(&cask) {
            summary.disabled.push(cask.full_token());
        }
        if wants_upgrade(
            cfg,
            Some(index),
            &cask,
            &installed,
            greedy,
            named,
            &selection,
        ) {
            upgrades.push((cask, installed));
        }
    }

    let (pinned, mut upgrades): (Vec<_>, Vec<_>) = upgrades
        .into_iter()
        .partition(|(cask, _)| super::is_pinned(cfg, &cask.token));
    if named {
        report_pinned(&pinned, false);
    }
    summary
        .pinned_casks
        .extend(pinned.iter().map(version_change));

    let (manual, rest): (Vec<_>, Vec<_>) = upgrades
        .into_iter()
        .partition(|(cask, _)| needs_manual_installer(cask));
    upgrades = rest;
    if !manual.is_empty() {
        output::ofail("Not upgrading these casks because they require manual installation:");
        for (cask, _) in &manual {
            println!("{}", cask.token);
        }
    }
    if upgrades.is_empty() {
        return Ok(upgrades);
    }

    let env = greedy.with_env("");
    let any_listed =
        std::env::var("HOMEBREW_UPGRADE_GREEDY_CASKS").is_ok_and(|v| !v.trim().is_empty());
    if hints && !cfg.no_env_hints && !named && !env.all && !any_listed {
        print_greedy_hints(greedy, upgrades.iter().any(|(cask, _)| cask.auto_updates));
    }

    if !opts.dry_run {
        // One cask this Mac cannot run does not keep the others back.
        upgrades.retain(|(cask, _)| match install::check_requirements(cask) {
            Ok(()) => true,
            Err(error) => {
                output::ofail(&error.to_string());
                false
            }
        });
    }
    summary.planned.extend(upgrades.iter().map(version_change));
    let deprecated = upgrades
        .iter()
        .filter(|(cask, _)| install::is_deprecated(cask));
    summary
        .deprecated
        .extend(deprecated.map(|(cask, _)| cask.full_token()));
    Ok(upgrades)
}

/// The part of `Cask::Upgrade.upgrade_casks!` that upgrades. A failure is
/// reported and does not stop the others.
pub fn run_casks(
    cfg: &Config,
    index: &Index,
    upgrades: &[(CaskEntry, InstalledCask)],
    opts: &CaskInstallOptions,
    summary: &mut Summary,
) {
    if upgrades.is_empty() {
        return;
    }
    for pair in upgrades {
        let (cask, installed) = pair;
        let outcome = crate::keg::lock::lock_cask(cfg, &cask.token).and_then(|_lock| {
            let dirs =
                CaskDirs::read_or_resolve(cfg, &installed.config_path(), &opts.explicit_dir_flags);
            install::upgrade_cask_entry(cfg, Some(index), &dirs, cask, installed, opts)
        });
        match outcome {
            Ok(()) => {
                output::package_installed();
                summary.done.push(version_change(pair));
            }
            Err(error) => output::ofail(&format!("{}: {error}", cask.full_token())),
        }
    }
    install::display_caveats();
}

// ----------------------------------------------------- self-updated apps

/// `Cask::Installer#refresh_self_update`: the app has updated itself to a newer
/// version than the Caskroom records, so the records move on to `cask`. Only
/// records and prefix symlinks change, never the app, and anything that does
/// not line up leaves everything as it is.
fn refresh_self_update(
    cfg: &Config,
    index: Option<&Index>,
    cask: &CaskEntry,
    installed: &InstalledCask,
) -> Result<()> {
    let _lock = crate::keg::lock::lock_cask(cfg, &cask.token)?;
    let dirs = CaskDirs::read_or_resolve(cfg, &installed.config_path(), &[]);
    let new = CaskContext::from_entry(cfg, cask);
    let old = install::installed_context(cfg, installed);
    let new_metadata = installed.metadata_main_container_path().join(&new.version);
    let (Some(caskfile), Some(timestamped)) = (installed.caskfile_path(), &installed.metadata_path)
    else {
        return Ok(());
    };
    let occupied = |path: &Path| path.exists() || path.is_symlink();
    if occupied(&new.staged_path)
        || occupied(&new_metadata)
        || installed.token != cask.token
        || !old.staged_path.is_dir()
        || caskfile.extension().is_none_or(|e| e != "json")
        || old.only_path.as_deref().unwrap_or_default()
            != new.only_path.as_deref().unwrap_or_default()
    {
        return Ok(());
    }
    let old_specs = install::installed_specs(cfg, &dirs, installed, None);
    let new_specs = artifacts::artifact_specs(cfg, &dirs, cask);
    if !same_install_artifacts(cfg, &dirs, (&old, &old_specs), (&new, &new_specs)) {
        return Ok(());
    }
    let receipt_path = installed.receipt_path();
    let Some(mut receipt) = std::fs::read_to_string(&receipt_path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return Ok(());
    };
    if receipt["source"]["tap"]
        .as_str()
        .is_some_and(|tap| tap != cask.tap())
    {
        return Ok(());
    }
    let recorded = artifacts::specs_to_json(&new_specs);
    let origin = metadata::Origin::of(cfg, index, cask);
    metadata::update_receipt(&mut receipt, cask, &origin, recorded.clone());
    let full = metadata::caskfile_artifact_list(cfg, &dirs, &new, cask, &new_specs);
    let contents = metadata::installed_caskfile_json(cask, &recorded, full);

    let old_metadata = installed.metadata_versioned_path();
    let previous = new_metadata.join(".previous");
    let mut links: Vec<(PathBuf, PathBuf)> = Vec::new();
    std::fs::rename(&old.staged_path, &new.staged_path)?;
    let outcome = (|| -> Result<()> {
        for (source, target) in artifacts::owned_symlinks(cfg, &dirs, &old, &old_specs) {
            let Ok(relative) = source.strip_prefix(&old.staged_path) else {
                continue;
            };
            let link = std::fs::read_link(&target)?;
            links.push((target.clone(), link));
            replace_symlink(&new.staged_path.join(relative), &target)?;
        }
        let casks = new_metadata
            .join(timestamped.file_name().unwrap_or_default())
            .join("Casks");
        std::fs::create_dir_all(&casks)?;
        crate::keg::atomic_write(
            &casks.join(format!("{}.json", cask.token)),
            metadata::pretty(&contents).as_bytes(),
        )?;
        std::fs::rename(&old_metadata, &previous)?;
        crate::keg::atomic_write(&receipt_path, metadata::pretty(&receipt).as_bytes())?;
        Ok(())
    })();
    if let Err(error) = outcome {
        if previous.exists() {
            let _ = std::fs::rename(&previous, &old_metadata);
        }
        let _ = std::fs::remove_dir_all(&new_metadata);
        let _ = std::fs::rename(&new.staged_path, &old.staged_path);
        for (target, link) in &links {
            let _ = replace_symlink(link, target);
        }
        return Err(error);
    }
    std::fs::remove_dir_all(&previous)?;
    Ok(())
}

/// `ln -sf`.
fn replace_symlink(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::remove_file(target)?;
    std::os::unix::fs::symlink(source, target)
}

/// `Caskroom.artifacts_equivalent?` over the artifacts that have an install
/// phase: the same ones, in any order.
fn same_install_artifacts(
    cfg: &Config,
    dirs: &CaskDirs,
    old: (&CaskContext, &[ArtifactSpec]),
    new: (&CaskContext, &[ArtifactSpec]),
) -> bool {
    let list = |(ctx, specs): (&CaskContext, &[ArtifactSpec])| {
        let mut out: Vec<String> = specs
            .iter()
            .filter(|s| artifacts::has_install_phase(&s.kind))
            .filter(|s| !artifacts::skipped_by_options(s, ArtifactOptions::default()))
            .map(|s| artifacts::spec_json(cfg, dirs, ctx, s).to_string())
            .collect();
        out.sort();
        out
    };
    list(old) == list(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        cfg: Config,
        app: PathBuf,
        installed: InstalledCask,
    }

    fn entry(version: &str, extra: Value) -> CaskEntry {
        let mut json = serde_json::json!({
            "version": version,
            "tap_string": "homebrew/cask",
            "auto_updates": true,
            "raw_artifacts": [
                [":app", ["Demo.app"]],
                [":binary", ["tool"]],
                [":zap", {":trash": ["~/.demo"]}]
            ]
        });
        json.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let mut cask: CaskEntry = serde_json::from_value(json).unwrap();
        cask.token = "demo".into();
        cask
    }

    fn set_app_version(app: &Path, version: &str) {
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        let mut info = plist::Dictionary::new();
        info.insert("CFBundleShortVersionString".into(), version.into());
        plist::Value::Dictionary(info)
            .to_file_xml(app.join("Contents/Info.plist"))
            .unwrap();
    }

    /// `demo` 1.0, installed with an app and a binary; the app says `app`.
    fn fixture(app_version: &str) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let caskroom = cfg.caskroom().join("demo");
        let app = CaskDirs::resolve(&cfg, &[]).appdir.join("Demo.app");
        set_app_version(&app, app_version);
        let staged = caskroom.join("1.0");
        let casks = caskroom.join(".metadata/1.0/20260101000000.000/Casks");
        for dir in [&staged, &casks, &cfg.prefix.join("bin")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&app, staged.join("Demo.app")).unwrap();
        std::fs::write(staged.join("tool"), "t").unwrap();
        std::os::unix::fs::symlink(staged.join("tool"), cfg.prefix.join("bin/tool")).unwrap();
        std::fs::write(casks.join("demo.json"), "{}").unwrap();
        std::fs::write(
            caskroom.join(".metadata/INSTALL_RECEIPT.json"),
            serde_json::json!({
                "homebrew_version": "7.0.0",
                "installed_on_request": false,
                "time": 42,
                "source": {
                    "tap": "homebrew/cask", "tap_git_head": "old", "version": "1.0",
                    "path": "x", "bundle_short_version": "1.0"
                },
                "uninstall_artifacts": [
                    {"app": ["Demo.app"]}, {"binary": ["tool"]}, {"zap": [{"trash": ["~/.demo"]}]}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let installed = crate::cask::installed_cask(&cfg, "demo").unwrap();
        Fixture {
            _tmp: tmp,
            cfg,
            app,
            installed,
        }
    }

    fn sweep(f: &Fixture, cask: &CaskEntry, dry_run: bool) -> bool {
        let opts = CaskInstallOptions {
            dry_run,
            ..Default::default()
        };
        let greedy = Greedy::default();
        wants_upgrade(&f.cfg, None, cask, &f.installed, greedy, false, &opts)
    }

    #[test]
    fn a_self_updating_app_is_compared_by_its_own_version() {
        let f = fixture("1.0");
        assert!(sweep(&f, &entry("1.1", serde_json::json!({})), false));
        // Current by itself, whatever the Caskroom says, even when greedy.
        set_app_version(&f.app, "1.1");
        let cask = entry("1.1", serde_json::json!({}));
        assert!(!is_outdated(&f.cfg, &cask, &f.installed, Greedy::ALL));
        // Without an app there is nothing to compare, so `--greedy` decides.
        let tool = entry(
            "1.1",
            serde_json::json!({"raw_artifacts": [[":binary", ["tool"]]]}),
        );
        assert!(!is_outdated(&f.cfg, &tool, &f.installed, Greedy::default()));
        assert!(is_outdated(&f.cfg, &tool, &f.installed, Greedy::ALL));
    }

    #[test]
    fn a_disabled_cask_is_never_upgraded() {
        let f = fixture("1.0");
        let cask = entry(
            "1.1",
            serde_json::json!({"disable_args": {":date": "2020-01-01", ":because": ":discontinued"}}),
        );
        assert!(!sweep(&f, &cask, false));
    }

    #[test]
    fn records_follow_an_app_that_updated_itself() {
        let f = fixture("2.0");
        let cask = entry("2.0", serde_json::json!({}));
        let caskroom = f.cfg.caskroom().join("demo");

        // Neither a dry run nor a pinned cask changes anything.
        assert!(!sweep(&f, &cask, true));
        crate::cask::pin(&f.cfg, &f.installed).unwrap();
        assert!(!sweep(&f, &cask, false));
        assert!(caskroom.join("1.0").is_dir());
        crate::cask::unpin(&f.cfg, "demo").unwrap();

        assert!(!sweep(&f, &cask, false));
        assert!(!caskroom.join("1.0").exists());
        assert!(!caskroom.join(".metadata/1.0").exists());
        assert!(!caskroom.join(".metadata/2.0/.previous").exists());
        assert!(
            caskroom
                .join(".metadata/2.0/20260101000000.000/Casks/demo.json")
                .is_file()
        );
        assert_eq!(
            std::fs::read_link(f.cfg.prefix.join("bin/tool")).unwrap(),
            caskroom.join("2.0/tool")
        );
        assert!(f.app.join("Contents/Info.plist").is_file());
        assert_eq!(
            crate::cask::installed_cask(&f.cfg, "demo").unwrap().version,
            "2.0"
        );
        let receipt: Value = serde_json::from_str(
            &std::fs::read_to_string(caskroom.join(".metadata/INSTALL_RECEIPT.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(receipt["source"]["version"], "2.0");
        assert!(receipt["source"].get("bundle_short_version").is_none());
        assert_eq!(receipt["time"], 42);
        assert_eq!(receipt["installed_on_request"], false);
    }

    /// A definition that installs something else needs a real upgrade.
    #[test]
    fn records_stay_when_the_artifacts_differ() {
        let f = fixture("2.0");
        for raw in [
            serde_json::json!([[":app", ["Demo.app"]], [":binary", ["other"]]]),
            serde_json::json!([
                [":app", ["Demo.app"]],
                [":binary", ["tool"]],
                [":pkg", ["x.pkg"]]
            ]),
        ] {
            let cask = entry("2.0", serde_json::json!({"raw_artifacts": raw}));
            assert!(!sweep(&f, &cask, false));
            assert!(f.cfg.caskroom().join("demo/1.0").is_dir());
        }
    }

    #[test]
    fn upgrades_are_listed_in_columns() {
        let f = fixture("1.0");
        let mut long = entry("latest", serde_json::json!({}));
        long.token = "long-name".into();
        let pairs = [
            (entry("1.1", serde_json::json!({})), f.installed.clone()),
            (
                long,
                InstalledCask {
                    version: "10.0,3".into(),
                    ..f.installed.clone()
                },
            ),
        ];
        let changes: Vec<VersionChange> = pairs.iter().map(version_change).collect();
        assert_eq!(
            version_changes(&changes),
            ["demo       1.0    -> 1.1", "long-name  10.0,3 -> latest"]
        );
    }

    #[test]
    fn manual_installers_are_recognised() {
        let with = |artifact: Value| {
            needs_manual_installer(&entry(
                "1",
                serde_json::json!({"raw_artifacts": [artifact]}),
            ))
        };
        assert!(with(
            serde_json::json!([":installer", {":manual": "Setup.app"}])
        ));
        assert!(!with(
            serde_json::json!([":installer", {":script": {":executable": "x"}}])
        ));
    }
}

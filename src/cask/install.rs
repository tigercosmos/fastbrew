//! `install --cask`, `reinstall --cask`, `upgrade --cask`, `fetch --cask`.
//!
//! The pipeline follows `docs/DESIGN.md` 8 and `Library/Homebrew/cask/installer.rb`.
//! Token-level entry points resolve names through [`crate::resolve::resolve_cask`]
//! and take the cask lock; all of the work lives in the entry-level functions
//! that take a `&CaskEntry`, so they can be driven directly from tests.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::api::index::Index;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::model::formula::{DeprecateDisableStatus, today};
use crate::model::{CaskEntry, sym};
use crate::ops::plan;
use crate::output;
use crate::platform::{Host, MacOsVersion};

use super::artifacts::{self, ArtifactOptions, ArtifactSpec, CaskContext, CaskTemp, Transition};
use super::auto_updates::{self, BundleVersion};
use super::config::CaskDirs;
use super::download::DownloadOptions;
use super::metadata::{self, ReceiptInput};
use super::{InstalledCask, directives, perms, quarantine, steps, unpack};

use super::upgrade;
pub use super::upgrade::{Greedy, is_outdated};

#[derive(Debug, Clone, Default)]
pub struct CaskInstallOptions {
    pub force: bool,
    pub adopt: bool,
    pub skip_cask_deps: bool,
    pub dry_run: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub reinstall: bool,
    pub explicit_dir_flags: Vec<String>,
    /// `--no-binaries`.
    pub skip_binaries: bool,
    /// `--require-sha`: refuse a cask whose `sha256` is `:no_check`.
    pub require_sha: bool,
    /// Installed to satisfy another cask or formula (`installed_on_request: false`).
    pub installed_as_dependency: bool,
    /// Reverse the artifacts with `zap` when replacing an installed version.
    pub zap: bool,
    /// Set while `upgrade_cask_entry` drives the install.
    pub upgrade: bool,
    /// Tokens of the casks whose dependency closure this install is part of,
    /// outermost first. Empty for a cask named on the command line.
    pub dependency_chain: Vec<String>,
    /// `--no-quarantine`: do not record the download with LaunchServices, so
    /// the staged app carries no `com.apple.quarantine` attribute.
    pub no_quarantine: bool,
    /// `--no-quit`: an upgrade leaves running applications alone.
    pub no_quit: bool,
}

impl CaskInstallOptions {
    fn download_options(&self) -> DownloadOptions {
        DownloadOptions {
            quiet: self.quiet,
            no_quarantine: self.no_quarantine,
            refresh: false,
        }
    }

    fn artifact_options(&self) -> ArtifactOptions {
        ArtifactOptions {
            force: self.force,
            adopt: self.adopt,
            verbose: self.verbose,
            dry_run: self.dry_run,
            skip_binaries: self.skip_binaries,
        }
    }
}

// ------------------------------------------------------- token entry points

pub fn install_casks(
    cfg: &Config,
    index: &Index,
    casks: &[CaskEntry],
    opts: &CaskInstallOptions,
) -> Result<()> {
    if opts.dry_run {
        return print_dry_run(cfg, casks, opts);
    }
    for cask in casks {
        let _lock = crate::keg::lock::lock_cask(cfg, &cask.token)?;
        let dirs = CaskDirs::resolve(cfg, &opts.explicit_dir_flags);
        // `cmd/install.rb`: `rescue => e; ofail "#{cask.full_name}: #{e}"`.
        // The run keeps going and ends up exiting 1, with no line of its own.
        if let Err(error) = install_cask_entry(cfg, Some(index), &dirs, cask, opts) {
            output::ofail(&with_token(cask, &error.to_string()));
        }
    }
    display_caveats();
    Ok(())
}

/// `error` after the cask's name, unless it is a requirement error, which
/// names the cask itself.
fn with_token(cask: &CaskEntry, error: &str) -> String {
    if error.starts_with(&format!("{}: ", cask.token)) {
        error.to_string()
    } else {
        format!("{}: {error}", cask.full_token())
    }
}

/// `Homebrew.messages`: the caveats of the casks this run has installed.
fn recorded_caveats() -> std::sync::MutexGuard<'static, Vec<(String, String)>> {
    static CAVEATS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
    CAVEATS.lock().unwrap_or_else(|e| e.into_inner())
}

/// `Messages#display_caveats`: one heading at the end of the run, then the
/// caveats of each cask under its name.
pub(super) fn display_caveats() {
    let caveats = std::mem::take(&mut *recorded_caveats());
    if caveats.is_empty() {
        return;
    }
    super::oh1("Caveats");
    for (token, text) in caveats {
        output::ohai_with(&token, text.trim_end_matches('\n'));
    }
}

/// `Install.print_dry_run_casks(casks, include_installed: false)`: what
/// `install --cask --dry-run` reports. An installed cask is left out
/// entirely, and nothing is fetched or written.
fn print_dry_run(cfg: &Config, casks: &[CaskEntry], opts: &CaskInstallOptions) -> Result<()> {
    let pending: Vec<&CaskEntry> = casks
        .iter()
        .filter(|c| super::installed_cask(cfg, &c.token).is_none())
        .collect();
    if !pending.is_empty() {
        output::ohai(&format!(
            "Would install {}:",
            output::plural(pending.len() as u64, "cask")
        ));
        println!(
            "{}",
            pending
                .iter()
                .map(|c| c.full_token())
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    for cask in casks {
        let mut deps: Vec<String> = Vec::new();
        if !opts.skip_cask_deps {
            deps.extend(
                cask.cask_dependencies()
                    .into_iter()
                    .filter(|token| super::installed_cask(cfg, token).is_none()),
            );
        }
        deps.extend(
            cask.formula_dependencies()
                .into_iter()
                .filter(|name| crate::keg::installed_kegs(cfg, name).is_empty()),
        );
        deps.dedup();
        if deps.is_empty() {
            continue;
        }
        output::ohai(&format!(
            "Would install {} {} for {}:",
            deps.len(),
            if deps.len() == 1 {
                "dependency"
            } else {
                "dependencies"
            },
            cask.full_token()
        ));
        println!("{}", deps.join(" "));
    }
    Ok(())
}

pub fn fetch_casks(
    cfg: &Config,
    casks: &[CaskEntry],
    force: bool,
    no_quarantine: bool,
) -> Result<()> {
    for cask in casks {
        fetch_cask_entry(cfg, cask, force, no_quarantine)?;
    }
    Ok(())
}

/// Download a cask's container without installing it.
pub fn fetch_cask_entry(
    cfg: &Config,
    cask: &CaskEntry,
    force: bool,
    no_quarantine: bool,
) -> Result<PathBuf> {
    if force && let Some(url) = cask.url() {
        let guessed = super::download::parse_basename(url, true);
        let cached = super::download::cached_location(cfg, url, &guessed);
        let _ = std::fs::remove_file(cached);
    }
    super::download::download_cask(
        cfg,
        cask,
        DownloadOptions {
            no_quarantine,
            ..DownloadOptions::default()
        },
    )
}

// -------------------------------------------------------- entry level

/// Install one resolved cask entry.
///
/// `index` is only needed to install formula dependencies; pass `None` when the
/// cask has none (which is what the tests do).
pub fn install_cask_entry(
    cfg: &Config,
    index: Option<&Index>,
    dirs: &CaskDirs,
    cask: &CaskEntry,
    opts: &CaskInstallOptions,
) -> Result<()> {
    let installed = super::installed_cask(cfg, &cask.token);
    if let Some(installed) = &installed
        && !opts.reinstall
        && !opts.upgrade
    {
        if cfg.no_install_upgrade {
            output::opoo(&format!("Cask '{}' is already installed.", cask.token));
            return Ok(());
        }
        // `cmd/install.rb` hands an installed cask to `Cask::Upgrade`, with
        // `--force` or without: installing is not reinstalling.
        if !upgrade::wants_upgrade(cfg, index, cask, installed, Greedy::ALL, true, opts) {
            return Ok(());
        }
        if super::is_pinned(cfg, &cask.token) {
            let pair = (cask.clone(), installed.clone());
            upgrade::report_pinned(&[pair], !opts.quiet);
            return Ok(());
        }
        return upgrade_cask_entry(cfg, index, dirs, cask, installed, opts);
    }

    prelude(cfg, cask)?;
    check_checksum(cask, opts)?;
    let version = cask.version.clone().unwrap_or_else(|| "latest".to_string());
    if opts.dry_run {
        println!("Would install cask {} {version}", cask.full_token());
        return Ok(());
    }

    // `Cask::Installer#install` fetches before it touches an installed version:
    // a download failure must leave the working install alone.
    let download = super::download::download_cask(cfg, cask, opts.download_options())?;
    install_dependencies(cfg, index, dirs, cask, opts)?;

    if let Some(installed) = &installed {
        return replace_installed(cfg, index, cask, installed, opts, &download);
    }
    let mut temp = CaskTemp::new(cfg, &cask.token);
    let mut ctx = CaskContext::from_entry(cfg, cask);
    ctx.temp = temp.path().to_path_buf();
    let job = Job {
        cfg,
        index,
        dirs,
        cask,
        opts,
        download: &download,
        ctx: &ctx,
        installed_on_request: !opts.installed_as_dependency,
    };
    job.run(&Transition::default(), false)?;
    println!("{}", summary(cfg, cask, false));
    temp.complete();
    Ok(())
}

/// One version on its way into the Caskroom.
struct Job<'a> {
    cfg: &'a Config,
    index: Option<&'a Index>,
    dirs: &'a CaskDirs,
    cask: &'a CaskEntry,
    opts: &'a CaskInstallOptions,
    download: &'a Path,
    ctx: &'a CaskContext,
    installed_on_request: bool,
}

impl Job<'_> {
    /// Stage the fetched container and install its artifacts, purging the
    /// version's files again when any step fails (`Cask::Installer#install`).
    /// `replacing` keeps the Caskroom entry in place, because a predecessor is
    /// backed up inside it.
    fn run(&self, transition: &Transition, replacing: bool) -> Result<()> {
        if !self.opts.upgrade {
            super::oh1(&format!("Installing Cask {}", self.cask.token));
        }
        let outcome = self.install(transition);
        if outcome.is_err() {
            purge_versioned_files(self.ctx, replacing);
        }
        outcome
    }

    /// An artifact the options skip (`--no-binaries`) is never installed, so
    /// it must not reach the receipt either: `uninstall_artifacts` is what a
    /// later uninstall reverses, and reversing a link this install never made
    /// would remove whatever else owns that target.
    fn specs(&self) -> Vec<ArtifactSpec> {
        wanted_specs(self.cfg, self.dirs, self.cask, self.opts)
    }

    fn install(&self, transition: &Transition) -> Result<()> {
        let Job {
            cfg,
            dirs,
            cask,
            opts,
            ctx,
            ..
        } = *self;
        let specs = self.specs();
        stage(cfg, cask, self.download, &ctx.staged_path, opts.verbose)?;

        let metadata_dir = ctx.caskroom_path.join(super::METADATA_SUBDIR);
        let mut input = ReceiptInput {
            cask,
            metadata_subdir: metadata_dir.join(&ctx.version).join(super::new_timestamp()),
            receipt_path: metadata_dir.join("INSTALL_RECEIPT.json"),
            config_path: metadata_dir.join("config.json"),
            uninstall_artifacts: artifacts::specs_to_json(&specs),
            installed_on_request: self.installed_on_request,
            origin: metadata::Origin::of(cfg, self.index, cask),
            runtime_dependencies: runtime_dependencies(cfg, self.index, cask),
            bundle: BundleVersion::default(),
        };
        // `save_caskfile` drops the timestamp directory the previous install left.
        let previous_metadata =
            super::installed_cask(cfg, &cask.token).and_then(|c| c.metadata_path);
        metadata::write_caskfile(
            &input,
            metadata::caskfile_artifact_list(cfg, dirs, ctx, cask, &specs),
            previous_metadata.as_deref(),
        )?;

        // The records are part of the same transaction as the artifacts: the
        // caller purges the staged files and the version metadata when this
        // returns an error, so an app that is already in the app directory has
        // to come back out first. Otherwise the install leaves a running app
        // that nothing on disk says is installed.
        artifacts::install_specs_with(
            cfg,
            dirs,
            &specs,
            ctx,
            opts.artifact_options(),
            transition,
            |adopted| {
                input.bundle = installed_bundle(cfg, dirs, ctx, cask, &specs, adopted);
                self.write_records(&input)
            },
        )?;

        if let Some(text) = caveats(cfg, dirs, cask).filter(|t| !t.is_empty()) {
            recorded_caveats().push((cask.token.clone(), text));
        }
        Ok(())
    }

    /// `Cask::Installer#save_config_file`, `#save_download_sha` and
    /// `Cask::Tab#write`: everything that records the install on disk.
    fn write_records(&self, input: &ReceiptInput<'_>) -> Result<()> {
        metadata::write_config(
            self.cfg,
            self.dirs,
            &input.config_path,
            &self.opts.explicit_dir_flags,
        )?;
        if self.cask.is_latest() {
            crate::keg::atomic_write(
                &self
                    .ctx
                    .caskroom_path
                    .join(super::METADATA_SUBDIR)
                    .join("LATEST_DOWNLOAD_SHA256"),
                super::download::file_sha256(self.download)?.as_bytes(),
            )?;
        }
        metadata::write_receipt(input)
    }
}

fn wanted_specs(
    cfg: &Config,
    dirs: &CaskDirs,
    cask: &CaskEntry,
    opts: &CaskInstallOptions,
) -> Vec<ArtifactSpec> {
    artifacts::artifact_specs(cfg, dirs, cask)
        .into_iter()
        .filter(|spec| !artifacts::skipped_by_options(spec, opts.artifact_options()))
        .collect()
}

/// The version `Tab.create` records for an app that updates itself. An app
/// that was adopted says nothing about what the cask installs.
fn installed_bundle(
    cfg: &Config,
    dirs: &CaskDirs,
    ctx: &CaskContext,
    cask: &CaskEntry,
    specs: &[ArtifactSpec],
    adopted: &[PathBuf],
) -> BundleVersion {
    if !auto_updates::is_auto_updates_app(cask) {
        return BundleVersion::default();
    }
    artifacts::moved_targets(cfg, dirs, ctx, specs)
        .into_iter()
        .find(|(kind, _)| kind == "app")
        .filter(|(_, target)| !adopted.contains(target))
        .and_then(|(_, target)| BundleVersion::of_app(&target))
        .unwrap_or_default()
}

/// Install the new version, then purge the predecessor
/// (`Cask::Upgrade.upgrade_cask`).
pub fn upgrade_cask_entry(
    cfg: &Config,
    index: Option<&Index>,
    dirs: &CaskDirs,
    cask: &CaskEntry,
    installed: &InstalledCask,
    opts: &CaskInstallOptions,
) -> Result<()> {
    let version = cask.version.as_deref().unwrap_or("latest");
    // A dry run reports the upgrade and stops: nothing installed is touched.
    if opts.dry_run {
        println!(
            "Would upgrade {} {} -> {version}",
            cask.full_token(),
            installed.version
        );
        return Ok(());
    }

    let mut opts = opts.clone();
    opts.upgrade = true;
    opts.reinstall = false;

    super::oh1(&format!("Upgrading {}", cask.token));
    println!("  {} -> {version}", installed.version);
    prelude(cfg, cask)?;
    check_checksum(cask, &opts)?;

    // `Cask::Upgrade.upgrade_cask` fetches the new version first, so a failed
    // download leaves the installed one running.
    let download = super::download::download_cask(cfg, cask, opts.download_options())?;
    install_dependencies(cfg, index, dirs, cask, &opts)?;
    replace_installed(cfg, index, cask, installed, &opts, &download)
}

/// Replace `installed` with a fetched `cask`, in `Cask::Upgrade.upgrade_cask`'s
/// order: move the predecessor's artifacts back into its staged directory,
/// rename that directory and its metadata aside (`Installer#backup`), install
/// the new version and only then purge the backup. Any failure puts the
/// predecessor back (`Installer#restore_backup`, `#revert_upgrade`).
///
/// The predecessor's artifacts live where its own `.metadata/config.json` says,
/// which is not where the defaults of this run point: a cask installed with
/// `--appdir` has to be reversed out of that directory, not left behind while a
/// second copy appears somewhere else. The replacement keeps those directories
/// too, with this run's flags on top
/// (`installer.rb`: `@cask.config = @cask.default_config.merge(old_config)`).
fn replace_installed(
    cfg: &Config,
    index: Option<&Index>,
    cask: &CaskEntry,
    installed: &InstalledCask,
    opts: &CaskInstallOptions,
    download: &Path,
) -> Result<()> {
    let config_path = installed.config_path();
    let predecessor_dirs = CaskDirs::read_or_resolve(cfg, &config_path, &opts.explicit_dir_flags);
    let mut opts = opts.clone();
    opts.explicit_dir_flags =
        CaskDirs::merged_explicit_flags(&config_path, &opts.explicit_dir_flags);
    let opts = &opts;
    let dirs = &CaskDirs::resolve(cfg, &opts.explicit_dir_flags);

    let mut temp = CaskTemp::new(cfg, &cask.token);
    let mut old_ctx = installed_context(cfg, installed);
    let mut new_ctx = CaskContext::from_entry(cfg, cask);
    old_ctx.temp = temp.path().to_path_buf();
    new_ctx.temp = temp.path().to_path_buf();
    let old_specs = installed_specs(cfg, &predecessor_dirs, installed, Some(cask));
    let new_specs = wanted_specs(cfg, dirs, cask, opts);
    let old_targets = artifacts::moved_targets(cfg, &predecessor_dirs, &old_ctx, &old_specs);
    let new_targets = artifacts::moved_targets(cfg, dirs, &new_ctx, &new_specs);

    let approval = (opts.upgrade && !opts.no_quarantine)
        .then(|| quarantine::Approval::of_apps(&app_paths(&old_targets)));
    // `uninstall_existing_cask` always forces; an upgrade does so only with
    // `--force`, so an app that has gone missing stops it.
    let old_opts = ArtifactOptions {
        force: opts.force || !opts.upgrade,
        ..opts.artifact_options()
    };
    let transition = |counterpart: &[(String, PathBuf)]| Transition {
        upgrade: opts.upgrade,
        reinstall: !opts.upgrade,
        skip_missing: !opts.upgrade,
        counterpart: Some(counterpart.to_vec()),
        no_quit: opts.no_quit,
        ..Transition::default()
    };
    let outgoing = transition(&new_targets);
    let job = Job {
        cfg,
        index,
        dirs,
        cask,
        opts,
        download,
        ctx: &new_ctx,
        installed_on_request: if opts.upgrade {
            metadata::receipt_installed_on_request(&installed.receipt_path())
        } else {
            !opts.installed_as_dependency
        },
    };

    // Nothing has changed yet, so a refusal here needs no way back.
    if opts.upgrade {
        check_app_management(&app_paths(&old_targets))?;
    } else {
        super::oh1(&format!("Uninstalling Cask {}", installed.token));
    }

    // Reversing the predecessor's artifacts is already destructive: an
    // `uninstall` directive that fails halfway has moved the app out of the
    // app directory, so the revert has to cover this step and the backup
    // rename as well, not just the install of the replacement.
    let records = Records::read(installed);
    let mut backup: Option<Backup> = None;
    let outcome = (|| -> Result<()> {
        artifacts::uninstall_specs_with(
            cfg,
            &predecessor_dirs,
            &old_specs,
            &old_ctx,
            opts.zap,
            old_opts,
            &outgoing,
        )?;
        backup = Some(Backup::create(installed)?);
        job.run(&transition(&old_targets), true)
    })();

    if let Err(error) = outcome {
        // `Cask::Installer#revert_upgrade`: the predecessor was working, so
        // put its staged files, metadata and artifacts back.
        output::opoo(&format!("Reverting upgrade for Cask {}", cask.token));
        if let Some(backup) = &backup {
            backup.restore();
        }
        records.restore();
        if let Err(rollback) = artifacts::reinstate_specs(
            cfg,
            &predecessor_dirs,
            &old_specs,
            &old_ctx,
            old_opts,
            &transition(&new_targets),
            backup.is_some(),
        ) {
            output::opoo(&format!(
                "Rolling back the failed upgrade of {} also failed: {rollback}",
                cask.token
            ));
        }
        return Err(error);
    }

    if let Some(approval) = approval {
        approval.pass_on(&cask.token, &app_paths(&new_targets), opts.verbose);
    }
    // `Cask::Installer#finalize_upgrade`.
    output::ohai(&format!(
        "Purging files for version {} of Cask {}",
        installed.version, cask.token
    ));
    if let Some(backup) = &backup {
        backup.purge();
    }
    println!("{}", summary(cfg, cask, opts.upgrade));
    temp.complete();
    if opts.upgrade {
        directives::reopen(&outgoing.reopen.take(), &app_paths(&new_targets));
    }
    Ok(())
}

fn app_paths(targets: &[(String, PathBuf)]) -> Vec<PathBuf> {
    targets
        .iter()
        .filter(|(kind, _)| kind == "app")
        .map(|(_, target)| target.clone())
        .collect()
}

/// The start of `Cask::Installer#start_upgrade`: from Ventura on, macOS may
/// refuse to change an app that belongs to someone else, even with `sudo`.
fn check_app_management(apps: &[PathBuf]) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if Host::detect().macos.is_none_or(|v| v.major < 13) {
        return Ok(());
    }
    for app in apps {
        let Ok(metadata) = std::fs::symlink_metadata(app) else {
            continue;
        };
        if metadata.is_dir() && metadata.uid() != nix::unistd::geteuid().as_raw() {
            perms::check_app_management(app, "upgrade")?;
        }
    }
    Ok(())
}

/// The records an install overwrites in place, kept until it has succeeded.
struct Records(Vec<(PathBuf, Option<Vec<u8>>)>);

impl Records {
    fn read(installed: &InstalledCask) -> Records {
        Records(
            [
                installed.config_path(),
                installed.receipt_path(),
                installed.download_sha_path(),
            ]
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(&path).ok();
                (path, bytes)
            })
            .collect(),
        )
    }

    fn restore(&self) {
        for (path, bytes) in &self.0 {
            let _ = match bytes {
                Some(bytes) => crate::keg::atomic_write(path, bytes),
                None => std::fs::remove_file(path),
            };
        }
    }
}

/// The predecessor moved aside while its replacement installs
/// (`Cask::Installer#backup_path` and `#backup_metadata_path`).
struct Backup {
    staged: PathBuf,
    staged_backup: PathBuf,
    metadata: PathBuf,
    metadata_backup: PathBuf,
}

impl Backup {
    /// `Cask::Installer#backup`.
    fn create(installed: &InstalledCask) -> Result<Backup> {
        let staged = installed.staged_path();
        let metadata = installed.metadata_versioned_path();
        let backup = Backup {
            staged_backup: super::backup_path(&staged),
            metadata_backup: super::backup_path(&metadata),
            staged,
            metadata,
        };
        for (from, to) in [
            (&backup.staged, &backup.staged_backup),
            (&backup.metadata, &backup.metadata_backup),
        ] {
            // A backup left behind by an interrupted run is stale.
            perms::remove(to)?;
            if (from.exists() || from.is_symlink())
                && let Err(error) = std::fs::rename(from, to)
            {
                // Put back whatever already moved: nothing may be lost here.
                backup.restore();
                return Err(error.into());
            }
        }
        Ok(backup)
    }

    /// `Cask::Installer#restore_backup`.
    fn restore(&self) {
        for (backup, original) in [
            (&self.staged_backup, &self.staged),
            (&self.metadata_backup, &self.metadata),
        ] {
            if !backup.is_dir() {
                continue;
            }
            let _ = perms::remove(original);
            if let Err(error) = std::fs::rename(backup, original) {
                output::opoo(&format!(
                    "Could not restore '{}' from '{}': {error}",
                    original.display(),
                    backup.display()
                ));
            }
        }
    }

    /// `Cask::Installer#purge_backed_up_versioned_files`.
    fn purge(&self) {
        for path in [&self.staged_backup, &self.metadata_backup] {
            if let Err(error) = perms::remove(path) {
                output::opoo(&format!("Could not remove '{}': {error}", path.display()));
            }
        }
    }
}

// ------------------------------------------------------------- checks

/// `Cask::Download#verify_has_sha`: `--require-sha` refuses a cask that has
/// no checksum to verify.
pub fn verify_has_sha(cask: &CaskEntry) -> Result<()> {
    let has_checksum = cask
        .sha256
        .as_deref()
        .is_some_and(|s| !s.starts_with(':') && !s.is_empty());
    if has_checksum {
        return Ok(());
    }
    Err(Error::user(format!(
        "Cask '{}' does not have a sha256 checksum defined.\nThis means you have the {} option set, perhaps in your `$HOMEBREW_CASK_OPTS`.",
        cask.token,
        output::green("--require-sha")
    )))
}

/// What `Cask::Download#fetch` checks before it downloads anything.
fn check_checksum(cask: &CaskEntry, opts: &CaskInstallOptions) -> Result<()> {
    if opts.require_sha {
        return verify_has_sha(cask);
    }
    let from_api = cask.tap_string.as_deref() == Some("homebrew/cask");
    if from_api && cask.sha256.as_deref().is_none_or(str::is_empty) {
        return Err(Error::user(format!(
            "Cask '{}' does not have a sha256 checksum defined for this platform.\nAdd an appropriate `depends_on` stanza if the cask does not support this platform.",
            cask.token
        )));
    }
    Ok(())
}

/// `Cask::Installer#prelude`.
pub fn prelude(cfg: &Config, cask: &CaskEntry) -> Result<()> {
    check_conflicts(cfg, cask)?;
    check_deprecate_disable(cask)?;
    check_requirements(cask)
}

/// `Cask::Installer#check_deprecate_disable`.
pub fn check_deprecate_disable(cask: &CaskEntry) -> Result<()> {
    let Some(message) = deprecate_disable_message(cask) else {
        return Ok(());
    };
    if is_disabled(cask) {
        // `CaskCannotBeInstalledError`.
        return Err(Error::user(format!(
            "Cask '{}' has been {message}",
            cask.token
        )));
    }
    output::opoo(&format!("{} has been {message}", cask.token));
    Ok(())
}

/// `DeprecateDisable::CASK_DEPRECATE_DISABLE_REASONS`: the sentence each
/// symbolic reason stands for.
fn cask_reason(symbol: &str) -> Option<&'static str> {
    Some(match symbol {
        "discontinued" => "is discontinued upstream",
        "moved_to_mas" => "is now exclusively distributed on the Mac App Store",
        "no_longer_available" => "is no longer available upstream",
        "no_longer_meets_criteria" => "no longer meets the criteria for acceptable casks",
        "unmaintained" => "is not maintained upstream",
        "fails_gatekeeper_check" => "does not pass the macOS Gatekeeper check",
        // `Cask::DSL#deprecate!` and `#disable!` rename this one.
        "unsigned" => "does not pass the macOS Gatekeeper check",
        "unreachable" => "is no longer reliably reachable upstream",
        _ => return None,
    })
}

/// What `deprecate!` and `disable!` come to on `today` (`YYYY-MM-DD`).
fn lifecycle(cask: &CaskEntry, today: &str) -> Option<DeprecateDisableStatus> {
    DeprecateDisableStatus::resolve(
        cask.deprecate_args.as_ref(),
        cask.disable_args.as_ref(),
        today,
    )
}

fn lifecycle_message(status: &DeprecateDisableStatus) -> String {
    let message = plan::lifecycle_message(status, |reason| {
        cask_reason(reason).unwrap_or(reason).to_string()
    });
    message.trim_end().to_string()
}

/// `Cask#disabled?`.
pub fn is_disabled(cask: &CaskEntry) -> bool {
    lifecycle(cask, &today()).is_some_and(|status| status.disabled)
}

/// `Cask#deprecated?`: not disabled yet.
pub fn is_deprecated(cask: &CaskEntry) -> bool {
    lifecycle(cask, &today()).is_some_and(|status| !status.disabled)
}

/// `DeprecateDisable.message`: `deprecated|disabled because it <reason>.` with
/// the disable date and the replacement, without a final newline.
pub fn deprecate_disable_message(cask: &CaskEntry) -> Option<String> {
    lifecycle(cask, &today()).map(|status| lifecycle_message(&status))
}

/// `Cask::Info.requirements_info`'s `Required:` line: the `depends_on macos`
/// and `arch` requirements as `MacOSRequirement#display_s` spells them.
pub fn requirement_display_strings(cask: &CaskEntry) -> Vec<(String, bool)> {
    let host = Host::detect();
    let mut out: Vec<(String, bool)> = Vec::new();
    // `CaskDependent#requirements` collects the architectures first, then
    // `linux`, `macos` and `maximum_macos`.
    if let Some(arch) = cask.arch_requirement() {
        let wanted: Vec<String> = match arch {
            Value::String(s) => vec![sym(s).to_string()],
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .map(|s| sym(s).to_string())
                .collect(),
            _ => vec![],
        };
        let current = match host.arch {
            crate::platform::Arch::Arm64 => "arm64",
            crate::platform::Arch::X86_64 => "intel",
        };
        for arch in wanted {
            let satisfied = arch == current || arch == host.arch.as_str();
            // `ArchRequirement` normalises the 64-bit DSL symbols.
            let shown = match arch.as_str() {
                "intel" => "x86_64".to_string(),
                "arm" => "arm64".to_string(),
                other => other.to_string(),
            };
            out.push((format!("{shown} architecture"), satisfied));
        }
    }
    if cask
        .depends_on_args
        .as_ref()
        .is_some_and(|d| d.get(":linux").is_some())
    {
        out.push(("Linux".to_string(), cfg!(target_os = "linux")));
    }
    for (requirement, default) in [
        (cask.macos_requirement(), ">="),
        (
            cask.depends_on_args
                .as_ref()
                .and_then(|d| d.get(":maximum_macos")),
            "<=",
        ),
    ] {
        let Some(requirement) = requirement else {
            continue;
        };
        let satisfied = host
            .macos
            .is_none_or(|current| macos_requirement_error(requirement, default, current).is_none());
        match parse_macos_requirement(requirement, default) {
            Some((comparator, symbols)) => {
                let versions: Vec<String> = symbols
                    .iter()
                    .filter_map(|s| MacOsVersion::major_for_symbol(s))
                    .map(|v| v.to_string())
                    .collect();
                if versions.is_empty() {
                    out.push(("macOS".to_string(), satisfied));
                } else {
                    out.push((
                        format!("macOS {comparator} {}", versions.join(" / ")),
                        satisfied,
                    ));
                }
            }
            // `depends_on macos: :any` and an empty hash are just "macOS".
            None => out.push(("macOS".to_string(), satisfied)),
        }
    }
    out
}

/// `Cask::Installer#check_conflicts`.
pub fn check_conflicts(cfg: &Config, cask: &CaskEntry) -> Result<()> {
    let Some(conflicts) = &cask.conflicts_with_args else {
        return Ok(());
    };
    // `Cask::DSL::ConflictsWith` knows casks only.
    let tokens: Vec<&str> = match conflicts.get(":cask") {
        Some(Value::String(s)) => vec![s],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    for token in tokens {
        if super::installed_cask(cfg, token).is_some() {
            return Err(Error::user(format!(
                "Cask '{}' conflicts with '{}'.",
                cask.token,
                super::token_from_full_token(token)
            )));
        }
    }
    Ok(())
}

/// `AbstractArtifact#requires_sudo?`: the kind of the first artifact that
/// cannot be installed without `sudo`.
fn sudo_artifact(cask: &CaskEntry) -> Option<String> {
    cask.artifacts()
        .into_iter()
        .find(|artifact| match artifact.kind.as_str() {
            "pkg" | "keyboard_layout" => true,
            "installer" => artifacts::spread(&artifact.args)
                .iter()
                .any(|arg| arg.pointer("/:script/:sudo") == Some(&Value::Bool(true))),
            "preflight_steps" | "postflight_steps" => {
                steps::sudo_required(&steps::steps_from_args(&artifacts::spread(&artifact.args)))
            }
            _ => false,
        })
        .map(|artifact| artifact.kind)
}

/// `Cask::Installer#check_requirements`: the operating system and its version,
/// the architecture, and `sudo`.
pub fn check_requirements(cask: &CaskEntry) -> Result<()> {
    let host = Host::detect();
    let requires = |key: &str| {
        cask.depends_on_args
            .as_ref()
            .is_some_and(|d| d.get(key).is_some())
    };
    if requires(":linux") && !requires(":macos") {
        return Err(Error::user(format!(
            "{}: This cask requires Linux.",
            cask.token
        )));
    }
    let from_api = cask.tap_string.as_deref() == Some("homebrew/cask");
    if from_api
        && !cask
            .artifacts()
            .iter()
            .any(|a| a.kind == "stage_only" || artifacts::has_install_phase(&a.kind))
    {
        return Err(Error::user(format!(
            "{}: This cask is not available on macOS.",
            cask.token
        )));
    }
    if let Some(requirement) = cask.macos_requirement()
        && let Some(current) = host.macos
        && let Some(message) = macos_requirement_error(requirement, ">=", current)
    {
        return Err(Error::user(format!("{}: {message}", cask.token)));
    }
    if let Some(requirement) = cask
        .depends_on_args
        .as_ref()
        .and_then(|d| d.get(":maximum_macos"))
        && let Some(current) = host.macos
        && let Some(message) = macos_requirement_error(requirement, "<=", current)
    {
        return Err(Error::user(format!("{}: {message}", cask.token)));
    }

    if let Some(arch) = cask.arch_requirement() {
        let wanted: Vec<String> = match arch {
            Value::String(s) => vec![sym(s).to_string()],
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .map(|s| sym(s).to_string())
                .collect(),
            _ => vec![],
        };
        let current = match host.arch {
            crate::platform::Arch::Arm64 => "arm64",
            crate::platform::Arch::X86_64 => "intel",
        };
        if !wanted.is_empty()
            && !wanted
                .iter()
                .any(|a| a == current || a == host.arch.as_str())
        {
            return Err(Error::user(format!(
                "{}: This cask depends on hardware architecture being one of [{}], but you are running {current}.",
                cask.token,
                wanted
                    .iter()
                    .map(|a| format!(":{a}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    if let Some(kind) = sudo_artifact(cask)
        && !perms::sudo_available()
    {
        return Err(Error::user(format!(
            "{}: The {kind} artifact requires sudo, but sudo is unavailable or HOMEBREW_NO_SUDO is set.",
            cask.token
        )));
    }
    Ok(())
}

/// `MacOSRequirement#allows?` plus the cask wording of `#message`.
///
/// A bare symbol is a `>=` requirement, an array is `==` against any of them,
/// and `{"<=": [":sonoma"]}` carries its own comparator.
fn macos_requirement_error(
    requirement: &Value,
    default_comparator: &str,
    current: MacOsVersion,
) -> Option<String> {
    let (comparator, symbols) = parse_macos_requirement(requirement, default_comparator)?;
    let versions: Vec<u32> = symbols
        .iter()
        .filter_map(|s| MacOsVersion::major_for_symbol(s))
        .collect();
    if versions.is_empty() {
        return None;
    }
    let allowed = match comparator.as_str() {
        ">=" => versions.iter().any(|v| current.major >= *v),
        "<=" => versions.iter().any(|v| current.major <= *v),
        ">" => versions.iter().any(|v| current.major > *v),
        "<" => versions.iter().any(|v| current.major < *v),
        _ => versions.contains(&current.major),
    };
    if allowed {
        return None;
    }
    let names: Vec<String> = symbols.iter().map(|s| pretty_name(s)).collect();
    Some(match comparator.as_str() {
        ">=" => format!(
            "This cask does not run on macOS versions older than {}.",
            names.join(", ")
        ),
        "<=" => format!(
            "This cask does not run on macOS versions newer than {}.",
            names.join(", ")
        ),
        _ if names.len() > 1 => {
            let (last, rest) = names.split_last().expect("non-empty");
            format!(
                "This cask does not run on macOS versions other than {} and {last}.",
                rest.join(", ")
            )
        }
        _ => format!(
            "This cask does not run on macOS versions other than {}.",
            names.join(", ")
        ),
    })
}

fn parse_macos_requirement(
    requirement: &Value,
    default_comparator: &str,
) -> Option<(String, Vec<String>)> {
    match requirement {
        Value::String(s) => {
            let symbol = sym(s);
            // `:any` means no requirement at all.
            (symbol != "any").then(|| (default_comparator.to_string(), vec![symbol.to_string()]))
        }
        Value::Array(items) => {
            let symbols: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(|s| sym(s).to_string())
                .collect();
            (!symbols.is_empty()).then_some(("==".to_string(), symbols))
        }
        Value::Object(map) => map.iter().next().map(|(comparator, value)| {
            let symbols = match value {
                Value::Array(a) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| sym(s).to_string())
                    .collect(),
                Value::String(s) => vec![sym(s).to_string()],
                _ => vec![],
            };
            (comparator.clone(), symbols)
        }),
        _ => None,
    }
}

/// `MacOSVersion#pretty_name`: `:big_sur` -> `Big Sur`.
pub fn pretty_name(symbol: &str) -> String {
    symbol
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ------------------------------------------------------- dependencies

/// `Cask::Installer#cask_and_formula_dependencies`' cycle checks, done along the
/// chain of casks that are installing each other rather than over a graph.
///
/// Without this a mutual dependency recurses until the dependency's own cask
/// lock is refused, which reports contention with this very process instead of
/// the loop that caused it.
fn check_dependency_cycle(
    cask: &CaskEntry,
    opts: &CaskInstallOptions,
    dependency: &str,
) -> Result<()> {
    let token = super::token_from_full_token(&cask.token);
    let dependency = super::token_from_full_token(dependency);
    if dependency == token {
        // `CaskSelfReferencingDependencyError`.
        return Err(Error::user(format!("Cask '{token}' depends on itself.")));
    }
    let Some(start) = opts.dependency_chain.iter().position(|t| t == dependency) else {
        return Ok(());
    };
    // `CaskCyclicDependencyError`: the cycle is named after the cask the run
    // started from, and lists the rest of the loop.
    let root = opts.dependency_chain.first().cloned().unwrap_or_default();
    let mut members: Vec<String> = opts.dependency_chain[start..].to_vec();
    members.push(token.to_string());
    members.retain(|t| *t != root);
    Err(Error::user(format!(
        "Cask '{root}' includes cyclic dependencies on other Casks: {}",
        crate::resolve::to_sentence(&members, "and")
    )))
}

fn install_dependencies(
    cfg: &Config,
    index: Option<&Index>,
    dirs: &CaskDirs,
    cask: &CaskEntry,
    opts: &CaskInstallOptions,
) -> Result<()> {
    // A loop is an error whether or not the cask it runs through happens to be
    // installed already, so it is checked before the installed ones drop out.
    for token in cask.cask_dependencies() {
        check_dependency_cycle(cask, opts, &token)?;
    }
    let formulae: Vec<String> = cask
        .formula_dependencies()
        .into_iter()
        .filter(|name| crate::keg::installed_kegs(cfg, name).is_empty())
        .collect();
    let casks: Vec<String> = cask
        .cask_dependencies()
        .into_iter()
        .filter(|token| super::installed_cask(cfg, token).is_none())
        .collect();
    if formulae.is_empty() && casks.is_empty() {
        let any = !cask.formula_dependencies().is_empty() || !cask.cask_dependencies().is_empty();
        if any && opts.dependency_chain.is_empty() {
            println!("All dependencies satisfied.");
        }
        return Ok(());
    }

    let mut all = casks.clone();
    all.extend(formulae.clone());
    output::ohai(&format!("Installing dependencies: {}", all.join(", ")));

    if !casks.is_empty() {
        if opts.skip_cask_deps {
            for token in &casks {
                output::opoo(&format!(
                    "`--skip-cask-deps` is set; skipping installation of {token}."
                ));
            }
        } else {
            let Some(index) = index else {
                return Err(Error::user(format!(
                    "Cask '{}' depends on the casks {} but no package index is available.",
                    cask.token,
                    casks.join(", ")
                )));
            };
            for token in &casks {
                let dependency = crate::resolve::resolve_cask(cfg, index, token)?;
                let mut dep_opts = opts.clone();
                dep_opts.installed_as_dependency = true;
                // `--force` is for the cask that was named.
                dep_opts.force = false;
                dep_opts.reinstall = false;
                dep_opts.upgrade = false;
                dep_opts
                    .dependency_chain
                    .push(super::token_from_full_token(&cask.token).to_string());
                // Installing a dependency writes its Caskroom entry and moves
                // its artifacts, so it needs its own lock exactly as a named
                // cask does (`Cask::Cask#lock`); the top-level lock the caller
                // holds only guards the cask that pulled it in.
                let _lock = crate::keg::lock::lock_cask(cfg, &dependency.token)?;
                install_cask_entry(cfg, Some(index), dirs, &dependency, &dep_opts)?;
            }
        }
    }

    if !formulae.is_empty() {
        let Some(index) = index else {
            return Err(Error::user(format!(
                "Cask '{}' depends on the formulae {} but no package index is available.",
                cask.token,
                formulae.join(", ")
            )));
        };
        let formula_opts = crate::ops::install::InstallOptions {
            quiet: opts.quiet,
            verbose: opts.verbose,
            on_request: false,
            ..Default::default()
        };
        crate::ops::install::install_formulae(cfg, index, &formulae, &formula_opts)?;
    }
    Ok(())
}

/// `Cask::Tab.runtime_deps_hash`: every dependency, direct or not, with the
/// version its definition has.
fn runtime_dependencies(cfg: &Config, index: Option<&Index>, cask: &CaskEntry) -> Value {
    let mut found = Dependencies::default();
    found.visit_cask(cfg, index, cask);
    let mut map = serde_json::Map::new();
    if !found.casks.is_empty() {
        let direct = cask.cask_dependencies();
        let entries = found.casks.iter().map(|(name, version)| {
            serde_json::json!({
                "full_name": name,
                "version": version,
                "declared_directly": direct.contains(name),
            })
        });
        map.insert("cask".into(), entries.collect());
    }
    if !found.formulae.is_empty() {
        let direct = cask.formula_dependencies();
        let entries = found.formulae.iter().map(|formula| {
            let name = formula.full_name();
            serde_json::to_value(crate::model::receipt::RuntimeDependency {
                version: formula.stable_version.clone().unwrap_or_default(),
                revision: formula.revision,
                bottle_rebuild: Some(formula.bottle_rebuild),
                pkg_version: formula.pkg_version(),
                declared_directly: direct.contains(&name),
                compatibility_version: formula.compatibility_version.map(Into::into),
                full_name: name,
            })
            .unwrap_or_default()
        });
        map.insert("formula".into(), entries.collect());
    }
    Value::Object(map)
}

/// `Utils::TopologicalHash.graph_package_dependencies`, flattened: each
/// package's dependencies in the order the packages are reached.
#[derive(Default)]
struct Dependencies {
    casks: Vec<(String, String)>,
    formulae: Vec<crate::model::FormulaEntry>,
    visited: std::collections::HashSet<String>,
}

impl Dependencies {
    fn visit_cask(&mut self, cfg: &Config, index: Option<&Index>, cask: &CaskEntry) {
        if !self.visited.insert(format!("cask {}", cask.full_token())) {
            return;
        }
        let Some(index) = index else {
            return;
        };
        let formulae: Vec<_> = cask
            .formula_dependencies()
            .iter()
            .filter_map(|name| crate::resolve::resolve_formula(cfg, index, name).ok())
            .collect();
        let casks: Vec<CaskEntry> = cask
            .cask_dependencies()
            .iter()
            .filter_map(|token| crate::resolve::resolve_cask(cfg, index, token).ok())
            .collect();
        self.add_formulae(&formulae);
        for cask in &casks {
            let name = cask.full_token();
            if !self.casks.iter().any(|(known, _)| *known == name) {
                self.casks
                    .push((name, cask.version.clone().unwrap_or_default()));
            }
        }
        for formula in &formulae {
            self.visit_formula(cfg, index, formula);
        }
        for cask in &casks {
            self.visit_cask(cfg, Some(index), cask);
        }
    }

    fn visit_formula(&mut self, cfg: &Config, index: &Index, formula: &crate::model::FormulaEntry) {
        if !self
            .visited
            .insert(format!("formula {}", formula.full_name()))
        {
            return;
        }
        let options = crate::deps::DepOptions {
            include_optional: true,
            ..Default::default()
        };
        let found: Vec<_> = crate::deps::entry_dependency_names(index, formula, options, true)
            .iter()
            .filter_map(|name| crate::resolve::resolve_dependency(cfg, index, name, formula).ok())
            .collect();
        self.add_formulae(&found);
        for formula in &found {
            self.visit_formula(cfg, index, formula);
        }
    }

    fn add_formulae(&mut self, formulae: &[crate::model::FormulaEntry]) {
        for formula in formulae {
            let name = formula.full_name();
            if !self.formulae.iter().any(|f| f.full_name() == name) {
                self.formulae.push(formula.clone());
            }
        }
    }
}

// ------------------------------------------------------------ staging

/// `Cask::Installer#stage`: unpack the download into the Caskroom and carry the
/// quarantine attribute over.
fn stage(
    cfg: &Config,
    cask: &CaskEntry,
    download: &Path,
    staged: &Path,
    verbose: bool,
) -> Result<()> {
    super::ensure_caskroom(cfg)?;
    if let Some(parent) = staged.parent() {
        std::fs::create_dir_all(parent)?;
    }
    perms::remove(staged)?;
    unpack::unpack_container_args(cfg, download, cask.container_args.as_ref(), staged, verbose)?;
    quarantine::propagate(download, staged)?;
    for (from, to) in rename_operations(cask) {
        perform_rename(staged, &from, &to)?;
    }
    Ok(())
}

/// The `rename` stanzas, as `(from, to)`.
fn rename_operations(cask: &CaskEntry) -> Vec<(String, String)> {
    cask.renames
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|pair| {
            let pair = pair.as_array()?;
            Some((
                pair.first()?.as_str()?.to_string(),
                pair.get(1)?.as_str()?.to_string(),
            ))
        })
        .collect()
}

/// `Cask::DSL::Rename#perform_rename`: give a staged file whose name changes
/// from release to release the name the artifacts use.
fn perform_rename(staged: &Path, from: &str, to: &str) -> Result<()> {
    for path in [from, to] {
        if path.starts_with('/') || path.split('/').any(|part| part == "..") {
            return Err(Error::user(
                "'rename' requires paths within the staged cask",
            ));
        }
    }
    let source = if from.contains('*') {
        // The Caskroom path itself is not a pattern.
        let root = glob::Pattern::escape(&staged.to_string_lossy());
        directives::glob_paths(&format!("{root}/{from}"))
            .into_iter()
            .next()
    } else {
        Some(staged.join(from)).filter(|path| path.exists())
    };
    let Some(source) = source else {
        return Ok(());
    };
    let target = staged.join(to);
    for path in [&source, &target] {
        if path
            .ancestors()
            .skip(1)
            .take_while(|parent| *parent != staged)
            .any(Path::is_symlink)
        {
            return Err(Error::user("'rename' path contains a symlink"));
        }
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(&source, &target)?;
    Ok(())
}

/// `Cask::Installer#purge_versioned_files` for a failed install.
fn purge_versioned_files(ctx: &CaskContext, replacing: bool) {
    output::ohai(&format!(
        "Purging files for version {} of Cask {}",
        ctx.version, ctx.token
    ));
    let metadata = ctx.caskroom_path.join(super::METADATA_SUBDIR);
    for path in [&ctx.staged_path, &metadata.join(&ctx.version)] {
        if let Err(error) = perms::remove(path) {
            output::opoo(&format!("Could not remove '{}': {error}", path.display()));
        }
    }
    if !replacing {
        let _ = std::fs::remove_dir(&metadata);
        let _ = std::fs::remove_dir(&ctx.caskroom_path);
    }
}

/// `Cask::Installer#summary`.
pub fn summary(cfg: &Config, cask: &CaskEntry, upgrade: bool) -> String {
    let verb = if upgrade { "upgraded" } else { "installed" };
    if cfg.no_emoji {
        format!("{} was successfully {verb}.", cask.token)
    } else {
        format!(
            "{}  {} was successfully {verb}.",
            cfg.install_badge, cask.token
        )
    }
}

/// `Hardware::CPU::ROSETTA_RUNTIME_PATH`.
const ROSETTA_RUNTIME_PATH: &str = "/Library/Apple/usr/libexec/oah/libRosettaRuntime";

/// Caveats with the API placeholders expanded.
pub fn caveats(cfg: &Config, dirs: &CaskDirs, cask: &CaskEntry) -> Option<String> {
    let needs_rosetta = cask.caveats_rosetta
        && Host::detect().arch == crate::platform::Arch::Arm64
        && !Path::new(ROSETTA_RUNTIME_PATH).exists();
    caveats_text(cfg, dirs, cask, needs_rosetta)
}

/// `Cask::DSL::Caveats#to_s`: the cask's own text, then `requires_rosetta`,
/// which the API leaves out because it depends on the machine.
fn caveats_text(
    cfg: &Config,
    dirs: &CaskDirs,
    cask: &CaskEntry,
    needs_rosetta: bool,
) -> Option<String> {
    let text = cask.caveats_text().map(|t| {
        cfg.expand_placeholders(&t)
            .replace("$APPDIR", &dirs.appdir.to_string_lossy())
    });
    if !needs_rosetta {
        return text;
    }
    let rosetta = format!(
        "{} was built for Intel Macs and requires Rosetta 2.\nRosetta 2 is difficult to remove. To accept the licence and install it, run:\n  softwareupdate --install-rosetta --agree-to-license\n",
        cask.token
    );
    Some(match text.filter(|t| !t.trim().is_empty()) {
        Some(own) => format!("{}\n\n{rosetta}", own.trim_end()),
        None => rosetta,
    })
}

/// Path recorded in the receipt's `source.path`.
pub fn api_file_path(cfg: &Config) -> String {
    let tag = Host::detect().bottle_tag();
    cfg.cache_api()
        .join(format!("internal/packages.{tag}.jws.json"))
        .to_string_lossy()
        .into_owned()
}

/// The artifacts recorded for an installed cask: the installed caskfile's
/// `artifacts` key overrides the receipt.
pub(super) fn recorded_artifacts(installed: &InstalledCask) -> Option<Vec<Value>> {
    installed
        .caskfile_path()
        .and_then(|p| metadata::caskfile_artifacts(&p))
        .or_else(|| metadata::receipt_uninstall_artifacts(&installed.receipt_path()))
}

/// Artifacts of an installed cask, preferring the recorded ones so an uninstall
/// removes exactly what the install created.
pub fn installed_specs(
    cfg: &Config,
    dirs: &CaskDirs,
    installed: &InstalledCask,
    entry: Option<&CaskEntry>,
) -> Vec<ArtifactSpec> {
    match (recorded_artifacts(installed), entry) {
        // An empty list is an answer too: the current definition may name
        // files that this version never installed.
        (Some(recorded), _) => artifacts::artifact_specs_from_receipt(cfg, dirs, &recorded),
        (None, Some(entry)) => artifacts::artifact_specs(cfg, dirs, entry),
        (None, None) => vec![],
    }
}

/// Artifact context for an already-installed cask.
pub fn installed_context(cfg: &Config, installed: &InstalledCask) -> CaskContext {
    CaskContext {
        token: installed.token.clone(),
        name: installed.token.clone(),
        version: installed.version.clone(),
        staged_path: installed.staged_path(),
        caskroom_path: installed.caskroom_path.clone(),
        only_path: installed
            .caskfile_path()
            .and_then(|p| metadata::caskfile_only_path(&p)),
        auto_updates: false,
        temp: artifacts::temp_path(cfg, &installed.token),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cask(json: Value) -> CaskEntry {
        let mut cask: CaskEntry = serde_json::from_value(json).unwrap();
        cask.token = "demo".into();
        cask
    }

    #[test]
    fn macos_requirements() {
        let ventura = MacOsVersion::parse("13.0").unwrap();
        let tahoe = MacOsVersion::parse("26.0").unwrap();

        // `:any` never fails.
        assert!(macos_requirement_error(&serde_json::json!(":any"), ">=", ventura).is_none());
        // A bare symbol is a minimum.
        assert!(macos_requirement_error(&serde_json::json!(":ventura"), ">=", tahoe).is_none());
        let message =
            macos_requirement_error(&serde_json::json!(":sequoia"), ">=", ventura).unwrap();
        assert_eq!(
            message,
            "This cask does not run on macOS versions older than Sequoia."
        );
        // An array is an exact set.
        assert!(
            macos_requirement_error(&serde_json::json!([":ventura", ":sonoma"]), ">=", ventura)
                .is_none()
        );
        let message =
            macos_requirement_error(&serde_json::json!([":ventura", ":sonoma"]), ">=", tahoe)
                .unwrap();
        assert_eq!(
            message,
            "This cask does not run on macOS versions other than Ventura and Sonoma."
        );
        // The comparator hash form.
        assert!(
            macos_requirement_error(&serde_json::json!({">=": [":ventura"]}), ">=", tahoe)
                .is_none()
        );
        let message = macos_requirement_error(&serde_json::json!(":sonoma"), "<=", tahoe).unwrap();
        assert_eq!(
            message,
            "This cask does not run on macOS versions newer than Sonoma."
        );
    }

    #[test]
    fn pretty_names() {
        assert_eq!(pretty_name("big_sur"), "Big Sur");
        assert_eq!(pretty_name("ventura"), "Ventura");
        assert_eq!(pretty_name("golden_gate"), "Golden Gate");
    }

    /// `(disabled, message)` on 2026-06-01.
    fn lifecycle(json: Value) -> Option<(bool, String)> {
        super::lifecycle(&cask(json), "2026-06-01").map(|s| (s.disabled, lifecycle_message(&s)))
    }

    #[test]
    fn deprecation_and_disabling() {
        // Deprecated, with the date `disable!` has set for the end.
        let both = |disable: &str| {
            lifecycle(serde_json::json!({
                "deprecate_args": {":date": "2025-06-11", ":because": ":unmaintained"},
                "disable_args": {":date": disable, ":because": ":discontinued"}
            }))
            .unwrap()
        };
        assert_eq!(
            both("2026-06-11"),
            (
                false,
                "deprecated because it is not maintained upstream. It will be disabled on 2026-06-11.".into()
            )
        );
        // Disabled wins once its day has come, and that day counts.
        assert_eq!(
            both("2026-06-01"),
            (
                true,
                "disabled because it is discontinued upstream. It was disabled on 2026-06-01."
                    .into()
            )
        );

        // `disable!` alone deprecates until its date.
        assert_eq!(
            lifecycle(serde_json::json!({
                "disable_args": {":date": "2026-09-01", ":because": ":unsigned"}
            })),
            Some((
                false,
                "deprecated because it does not pass the macOS Gatekeeper check. It will be disabled on 2026-09-01.".into()
            ))
        );

        // Without a disable date there is an estimate, while it is ahead.
        let alone = |date: &str| {
            lifecycle(serde_json::json!({
                "deprecate_args": {":date": date, ":because": "has a better successor"}
            }))
        };
        assert_eq!(
            alone("2026-01-31").unwrap().1,
            "deprecated because it has a better successor. The estimated disable date is 2027-01-31."
        );
        assert_eq!(
            alone("2024-01-31").unwrap().1,
            "deprecated because it has a better successor."
        );
        // A deprecation that has not started says nothing.
        assert_eq!(alone("2026-06-02"), None);
        assert_eq!(lifecycle(serde_json::json!({})), None);
    }

    #[test]
    fn replacements_are_suggested() {
        let message = |key: &str| {
            lifecycle(serde_json::json!({
                "disable_args": {":date": "2026-01-01", ":because": ":discontinued", key: "affinity"}
            }))
            .unwrap()
            .1
        };
        assert!(message(":replacement_cask").ends_with(
            "It was disabled on 2026-01-01.\nReplacement:\n  brew install --cask affinity"
        ));
        assert!(message(":replacement_formula").ends_with("  brew install --formula affinity"));
    }

    #[test]
    fn only_a_disabled_cask_is_refused() {
        let disabled = cask(serde_json::json!({
            "disable_args": {":date": "2025-01-01", ":because": ":discontinued"}
        }));
        assert_eq!(
            check_deprecate_disable(&disabled).unwrap_err().to_string(),
            "Cask 'demo' has been disabled because it is discontinued upstream. It was disabled on 2025-01-01."
        );
        let announced = cask(serde_json::json!({
            "disable_args": {":date": "2999-01-01", ":because": ":discontinued"}
        }));
        assert!(check_deprecate_disable(&announced).is_ok());
    }

    #[test]
    fn unusable_casks_are_refused_before_the_download() {
        let refusal = |json: Value| check_requirements(&cask(json)).err().map(|e| e.to_string());
        assert_eq!(
            refusal(serde_json::json!({"depends_on_args": {":linux": ":any"}})).unwrap(),
            "demo: This cask requires Linux."
        );
        assert_eq!(
            refusal(serde_json::json!({"tap_string": "homebrew/cask"})).unwrap(),
            "demo: This cask is not available on macOS."
        );
        // `sudo` counts as unavailable in unit tests.
        let sudo = |artifact: Value| refusal(serde_json::json!({"raw_artifacts": [artifact]}));
        assert_eq!(
            sudo(serde_json::json!([":pkg", ["Demo.pkg"]])).unwrap(),
            "demo: The pkg artifact requires sudo, but sudo is unavailable or HOMEBREW_NO_SUDO is set."
        );
        assert!(
            sudo(
                serde_json::json!([":installer", {":script": {":executable": "x", ":sudo": true}}])
            )
            .is_some()
        );
        assert!(
            sudo(serde_json::json!([":postflight_steps", {":steps": [{":type": "run", ":sudo": true}]}]))
                .is_some()
        );
        for harmless in [
            serde_json::json!([":app", ["Demo.app"]]),
            serde_json::json!([":installer", {":script": {":executable": "x"}}]),
            serde_json::json!([":installer", {":manual": "Setup.app"}]),
            serde_json::json!([":uninstall_postflight_steps", {":steps": [{":type": "run", ":sudo": true}]}]),
        ] {
            assert_eq!(sudo(harmless.clone()), None, "{harmless}");
        }
    }

    #[test]
    fn errors_name_the_cask_once() {
        let mut demo = cask(serde_json::json!({}));
        demo.tap_string = Some("fixture/casks".into());
        assert_eq!(
            with_token(&demo, "demo: This cask requires Linux."),
            "demo: This cask requires Linux."
        );
        assert_eq!(
            with_token(&demo, "It seems"),
            "fixture/casks/demo: It seems"
        );
    }

    #[test]
    fn checksums_are_required() {
        let check = |json: Value, require_sha: bool| {
            let opts = CaskInstallOptions {
                require_sha,
                force: true,
                ..Default::default()
            };
            check_checksum(&cask(json), &opts)
                .err()
                .map(|e| e.to_string())
        };
        let unchecked = serde_json::json!({"sha256": ":no_check", "tap_string": "homebrew/cask"});
        assert_eq!(check(unchecked.clone(), false), None);
        // Not even `--force` lifts `--require-sha`.
        assert!(check(unchecked, true).unwrap().contains("--require-sha"));
        assert!(
            check(serde_json::json!({"tap_string": "homebrew/cask"}), false)
                .unwrap()
                .starts_with(
                    "Cask 'demo' does not have a sha256 checksum defined for this platform."
                )
        );
    }

    #[test]
    fn renames_staged_files() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = tmp.path().join("a[b]/1.0");
        std::fs::create_dir_all(staged.join("Ecamm 5")).unwrap();
        std::fs::write(staged.join("Tool_Un12.pkg"), "x").unwrap();
        for (from, to) in [
            ("Tool_Un*.pkg", "sub/Uninstall.pkg"),
            ("Ecamm*/", "Ecamm/"),
            ("absent", "x"),
            ("absent*", "x"),
        ] {
            perform_rename(&staged, from, to).unwrap();
        }
        assert!(staged.join("sub/Uninstall.pkg").is_file());
        assert!(staged.join("Ecamm").is_dir());
        assert!(!staged.join("x").exists());

        assert!(perform_rename(&staged, "../x", "y").is_err());
        assert!(perform_rename(&staged, "Ecamm", "/tmp/y").is_err());
        std::os::unix::fs::symlink(tmp.path(), staged.join("out")).unwrap();
        assert!(perform_rename(&staged, "Ecamm", "out/Ecamm").is_err());
        assert!(staged.join("Ecamm").is_dir());
    }

    #[test]
    fn rosetta_caveat_follows_the_casks_own() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let dirs = CaskDirs::resolve(&cfg, &[]);
        let rosetta = "demo was built for Intel Macs and requires Rosetta 2.\nRosetta 2 is difficult to remove. To accept the licence and install it, run:\n  softwareupdate --install-rosetta --agree-to-license\n";
        let text = |json: Value, needed: bool| caveats_text(&cfg, &dirs, &cask(json), needed);
        let plain = serde_json::json!({"caveats_rosetta": true});
        assert_eq!(text(plain.clone(), true).as_deref(), Some(rosetta));
        assert_eq!(text(plain, false), None);
        assert_eq!(
            text(serde_json::json!({"raw_caveats": "Mind the gap.\n"}), true).unwrap(),
            format!("Mind the gap.\n\n{rosetta}")
        );
    }

    #[test]
    fn linux_requirement_is_displayed_after_the_architecture() {
        let shown = |json: Value| {
            requirement_display_strings(&cask(serde_json::json!({"depends_on_args": json})))
        };
        assert_eq!(
            shown(serde_json::json!({":linux": ":any"})),
            [("Linux".to_string(), false)]
        );
        let names: Vec<String> = shown(serde_json::json!({":linux": ":any", ":arch": ":x86_64"}))
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, ["x86_64 architecture", "Linux"]);
    }

    #[test]
    fn requirement_display() {
        let mac = cask(serde_json::json!({
            "depends_on_args": {":macos": {">=": [":ventura"]}}
        }));
        assert_eq!(
            requirement_display_strings(&mac)
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>(),
            ["macOS >= 13"]
        );

        // `depends_on macos: :any` carries no version to print.
        let any = cask(serde_json::json!({"depends_on_args": {":macos": ":any"}}));
        assert_eq!(requirement_display_strings(&any)[0].0, "macOS");

        // An exact set joins with ` / `, and an arch is its own line.
        let set = cask(serde_json::json!({
            "depends_on_args": {":macos": [":ventura", ":sonoma"], ":arch": ":arm64"}
        }));
        assert_eq!(
            requirement_display_strings(&set)
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>(),
            ["arm64 architecture", "macOS == 13 / 14"]
        );

        // `depends_on arch: :intel` is `x86_64` once `ArchRequirement` has
        // normalised it.
        let intel = cask(serde_json::json!({"depends_on_args": {":arch": ":intel"}}));
        assert_eq!(
            requirement_display_strings(&intel)[0].0,
            "x86_64 architecture"
        );

        assert!(requirement_display_strings(&cask(serde_json::json!({}))).is_empty());
    }

    #[test]
    fn outdated_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let installed = InstalledCask {
            token: "demo".into(),
            version: "1.0".into(),
            caskroom_path: tmp.path().join("Caskroom/demo"),
            metadata_path: None,
        };
        let plain = Greedy::default();
        assert!(is_outdated(
            &cfg,
            &cask(serde_json::json!({"version": "1.1"})),
            &installed,
            plain
        ));
        assert!(!is_outdated(
            &cfg,
            &cask(serde_json::json!({"version": "1.0"})),
            &installed,
            plain
        ));

        // An `auto_updates` cask keeps itself current, so it counts only for
        // `--greedy` or `--greedy-auto-updates`.
        let auto = cask(serde_json::json!({"version": "1.1", "auto_updates": true}));
        assert!(!is_outdated(&cfg, &auto, &installed, plain));
        assert!(!is_outdated(
            &cfg,
            &auto,
            &installed,
            Greedy {
                latest: true,
                ..plain
            }
        ));
        assert!(is_outdated(
            &cfg,
            &auto,
            &installed,
            Greedy {
                auto_updates: true,
                ..plain
            }
        ));
        assert!(is_outdated(&cfg, &auto, &installed, Greedy::ALL));

        // `version :latest` needs `--greedy-latest`; the checksum comparison
        // then has neither a recorded sha nor a reachable url, which
        // `checksumable?` treats as outdated.
        let latest = cask(serde_json::json!({
            "version": "latest",
            "url_args": ["http://127.0.0.1:9/demo.zip"],
        }));
        assert!(!is_outdated(&cfg, &latest, &installed, plain));
        assert!(!is_outdated(
            &cfg,
            &latest,
            &installed,
            Greedy {
                auto_updates: true,
                ..plain
            }
        ));
        assert!(is_outdated(
            &cfg,
            &latest,
            &installed,
            Greedy {
                latest: true,
                ..plain
            }
        ));
    }

    #[test]
    fn summary_line() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = crate::cask::tests_support::config(tmp.path());
        let cask = cask(serde_json::json!({"version": "1.0"}));
        assert_eq!(
            summary(&cfg, &cask, false),
            "🍺  demo was successfully installed."
        );
        assert_eq!(
            summary(&cfg, &cask, true),
            "🍺  demo was successfully upgraded."
        );
        cfg.no_emoji = true;
        assert_eq!(
            summary(&cfg, &cask, false),
            "demo was successfully installed."
        );
    }

    #[test]
    fn conflicts_with_installed_cask() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let conflicting = cask(serde_json::json!({
            "conflicts_with_args": {":cask": ["other"], ":formula": ["jq"]}
        }));
        // Homebrew has no conflicts between a cask and a formula.
        std::fs::create_dir_all(cfg.cellar.join("jq/1.8.2")).unwrap();
        assert!(check_conflicts(&cfg, &conflicting).is_ok());

        let meta = cfg
            .caskroom()
            .join("other/.metadata/1.0/20250101000000.000/Casks");
        std::fs::create_dir_all(&meta).unwrap();
        std::fs::write(meta.join("other.json"), "{}").unwrap();
        let error = check_conflicts(&cfg, &conflicting).unwrap_err().to_string();
        assert_eq!(error, "Cask 'demo' conflicts with 'other'.");
    }
}

//! `uninstall --cask [--zap]` (port of `Cask::Installer#uninstall` and `#zap`).

use crate::api::index::Index;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::model::CaskEntry;
use crate::output;

use super::artifacts::{ArtifactOptions, CaskTemp};
use super::config::CaskDirs;
use super::install;
use super::{InstalledCask, perms};

/// Flags of one `brew uninstall --cask` run.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaskUninstallOptions {
    /// `--zap`: reverse the artifacts and remove every staged version.
    pub zap: bool,
    /// `--force`: uninstall a pinned cask, and one that is not installed.
    pub force: bool,
    /// `--dry-run`: only list what would be removed (`cmd/uninstall.rb`).
    pub dry_run: bool,
}

/// `Cask::Uninstall.uninstall_casks` and `UninstallCmd#zap_casks`: every cask
/// is tried, and the failures are reported together.
pub fn uninstall_casks(
    cfg: &Config,
    casks: &[CaskEntry],
    opts: CaskUninstallOptions,
) -> Result<()> {
    let mut errors: Vec<String> = Vec::new();
    for entry in casks {
        if let Err(error) = uninstall_cask(cfg, entry, opts) {
            if opts.dry_run {
                output::ofail(&error.to_string());
            } else {
                errors.push(error.to_string());
            }
        }
    }
    match errors.as_slice() {
        [] => Ok(()),
        [only] => Err(Error::user(only.clone())),
        // `MultipleCaskErrors`.
        many => Err(Error::user(format!(
            "Problems with multiple casks:\n{}",
            many.join("\n")
        ))),
    }
}

fn uninstall_cask(cfg: &Config, entry: &CaskEntry, opts: CaskUninstallOptions) -> Result<()> {
    let token = &entry.token;
    let installed = match super::installed_cask(cfg, token) {
        Some(installed) => installed,
        None if opts.force => InstalledCask {
            token: token.clone(),
            version: entry
                .version
                .clone()
                .unwrap_or_else(|| "latest".to_string()),
            caskroom_path: super::caskroom_path(cfg, token),
            metadata_path: None,
        },
        None => {
            return Err(Error::user(format!("Cask '{token}' is not installed.")));
        }
    };
    // `Cask::Uninstall.unpin_for_removal?`.
    if super::is_pinned(cfg, token) && !opts.force {
        output::ofail(&format!(
            "{} is pinned. You must unpin it to uninstall.",
            entry.full_token()
        ));
        return Ok(());
    }
    let dirs = CaskDirs::read_or_resolve(cfg, &installed.config_path(), &[]);
    // A dry run changes nothing, so it needs no lock.
    if opts.dry_run {
        return uninstall_installed_cask(cfg, &dirs, &installed, Some(entry), opts);
    }
    let _lock = crate::keg::lock::lock_cask(cfg, token)?;
    if super::is_pinned(cfg, token) {
        super::unpin(cfg, token)?;
    }
    // The resolved entry carries the current artifact list; a cask that has
    // left the API resolves from the Caskroom, so it stays removable.
    uninstall_installed_cask(cfg, &dirs, &installed, Some(entry), opts)
}

/// `Cask::Uninstall.check_dependent_casks`: the refusal to uninstall casks that
/// another installed cask needs. `named_args` is what the user typed.
pub fn dependents_message(
    cfg: &Config,
    index: &Index,
    casks: &[CaskEntry],
    named_args: &[String],
) -> Option<String> {
    let named: Vec<&str> = casks.iter().map(|c| c.token.as_str()).collect();
    if named.is_empty() {
        return None;
    }
    let mut required: Vec<String> = Vec::new();
    let mut dependents: Vec<String> = Vec::new();
    for installed in super::installed_casks(cfg) {
        if named.contains(&installed.token.as_str()) {
            continue;
        }
        let reference = crate::deps::installed_cask_reference(cfg, &installed.token);
        let Ok(entry) = crate::resolve::resolve_cask(cfg, index, &reference) else {
            continue;
        };
        let needed: Vec<String> = entry
            .cask_dependencies()
            .iter()
            .map(|d| super::token_from_full_token(d).to_string())
            .filter(|d| named.contains(&d.as_str()) && super::installed_cask(cfg, d).is_some())
            .collect();
        if needed.is_empty() {
            continue;
        }
        dependents.push(installed.token);
        for token in needed {
            if !required.contains(&token) {
                required.push(token);
            }
        }
    }
    (!dependents.is_empty()).then(|| {
        format!(
            "Refusing to uninstall {}\nbecause {} required by {}, which {} currently installed.\nYou can override this and force removal with:\n  brew uninstall --ignore-dependencies {}",
            crate::resolve::to_sentence(&required, "and"),
            if required.len() == 1 { "it is" } else { "they are" },
            crate::resolve::to_sentence(&dependents, "and"),
            if dependents.len() == 1 { "is" } else { "are" },
            named_args.join(" ")
        )
    })
}

/// Uninstall one discovered Caskroom entry.
///
/// `entry` is the current API definition when one exists; the artifacts come
/// from the installed receipt whenever it records them, so fastbrew removes
/// exactly what it (or Homebrew) installed. The first failure stops the run
/// with the records still in place, so it can be tried again.
pub fn uninstall_installed_cask(
    cfg: &Config,
    dirs: &CaskDirs,
    installed: &InstalledCask,
    entry: Option<&CaskEntry>,
    opts: CaskUninstallOptions,
) -> Result<()> {
    let token = &installed.token;
    if opts.dry_run {
        println!("Would uninstall Cask {token}");
        return Ok(());
    }
    let specs = install::installed_specs(cfg, dirs, installed, entry);
    let mut temp = CaskTemp::new(cfg, token);
    let mut ctx = install::installed_context(cfg, installed);
    ctx.temp = temp.path().to_path_buf();
    super::oh1(&format!(
        "{} Cask {token}",
        if opts.zap { "Zapping" } else { "Uninstalling" }
    ));
    if specs.is_empty()
        && installed.metadata_path.is_some()
        && install::recorded_artifacts(installed).is_none()
    {
        output::opoo(&format!(
            "No uninstall artifact metadata is available for Cask '{token}'.\nHomebrew will remove its records, but files installed by the Cask may remain."
        ));
    }
    let artifact_opts = ArtifactOptions {
        force: opts.force,
        ..ArtifactOptions::default()
    };
    super::artifacts::uninstall_specs(cfg, dirs, &specs, &ctx, opts.zap, artifact_opts)?;

    if opts.zap {
        output::ohai(&format!("Removing all staged versions of Cask '{token}'"));
        perms::remove(&installed.caskroom_path)?;
    } else {
        for record in [
            installed.receipt_path(),
            installed.download_sha_path(),
            installed.config_path(),
        ] {
            perms::remove(&record)?;
        }
        output::ohai(&format!(
            "Purging files for version {} of Cask {token}",
            installed.version
        ));
        perms::remove(&installed.staged_path())?;
        perms::remove(&installed.metadata_versioned_path())?;
        let _ = std::fs::remove_dir(installed.metadata_main_container_path());
        let _ = std::fs::remove_dir(&installed.caskroom_path);
        if opts.force {
            perms::remove(&installed.caskroom_path)?;
        }
    }
    remove_broken_caskroom_symlinks(cfg, token);
    temp.complete();
    Ok(())
}

/// `Cask::Installer#remove_broken_caskroom_symlinks`: drop rename symlinks the
/// removal has broken.
fn remove_broken_caskroom_symlinks(cfg: &Config, token: &str) {
    let Ok(entries) = std::fs::read_dir(cfg.caskroom()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_symlink() || path.exists() {
            continue;
        }
        let points_at_token = std::fs::read_link(&path)
            .ok()
            .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()))
            .is_some_and(|name| name == token);
        if points_at_token {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::path::PathBuf;

    fn cask(raw: Value) -> CaskEntry {
        let mut cask: CaskEntry =
            serde_json::from_value(json!({"version": "1.0", "raw_artifacts": raw})).unwrap();
        cask.token = "demo".into();
        cask
    }

    /// Records of an installed `demo` 1.0 with `artifacts` in its receipt.
    fn install(cfg: &Config, artifacts: Value) -> PathBuf {
        let caskroom = cfg.caskroom().join("demo");
        let casks = caskroom.join(".metadata/1.0/20260101000000.000/Casks");
        std::fs::create_dir_all(&casks).unwrap();
        std::fs::create_dir_all(caskroom.join("1.0")).unwrap();
        std::fs::write(casks.join("demo.json"), "{}").unwrap();
        std::fs::write(
            caskroom.join(".metadata/INSTALL_RECEIPT.json"),
            json!({"uninstall_artifacts": artifacts}).to_string(),
        )
        .unwrap();
        caskroom
    }

    fn force() -> CaskUninstallOptions {
        CaskUninstallOptions {
            force: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_failed_uninstall_keeps_the_records() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let caskroom = install(
            &cfg,
            json!([{"uninstall": [{"script": {"executable": "missing.sh"}}]}]),
        );
        let entry = cask(json!([]));
        assert!(uninstall_casks(&cfg, &[entry], CaskUninstallOptions::default()).is_err());
        assert!(caskroom.join(".metadata/INSTALL_RECEIPT.json").is_file());
        assert!(super::super::installed_cask(&cfg, "demo").is_some());
    }

    /// An empty list means that nothing was installed, not that nothing is
    /// known: the current definition must not be consulted instead.
    #[test]
    fn only_recorded_artifacts_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let caskroom = install(&cfg, json!([]));
        let mine = cfg.home.join("mine");
        std::fs::create_dir_all(&cfg.home).unwrap();
        std::fs::write(&mine, "x").unwrap();
        let entry = cask(json!([[":uninstall", {":delete": mine.to_string_lossy()}]]));
        uninstall_casks(&cfg, &[entry], CaskUninstallOptions::default()).unwrap();
        assert!(mine.is_file());
        assert!(!caskroom.exists());
    }

    #[test]
    fn a_pinned_cask_needs_force() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let caskroom = install(&cfg, json!([]));
        let installed = super::super::installed_cask(&cfg, "demo").unwrap();
        super::super::pin(&cfg, &installed).unwrap();
        let entry = [cask(json!([]))];
        uninstall_casks(&cfg, &entry, CaskUninstallOptions::default()).unwrap();
        assert!(caskroom.join("1.0").is_dir());
        uninstall_casks(&cfg, &entry, force()).unwrap();
        assert!(!caskroom.exists());
        assert!(!super::super::pin_path(&cfg, "demo").is_symlink());
    }

    #[test]
    fn force_clears_what_an_unrecorded_install_left() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let caskroom = cfg.caskroom().join("demo");
        std::fs::create_dir_all(caskroom.join("0.9")).unwrap();
        let entry = [cask(json!([]))];
        let error = uninstall_casks(&cfg, &entry, CaskUninstallOptions::default()).unwrap_err();
        assert_eq!(error.to_string(), "Cask 'demo' is not installed.");
        uninstall_casks(&cfg, &entry, force()).unwrap();
        assert!(!caskroom.exists());
    }

    #[test]
    fn every_failure_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = crate::cask::tests_support::config(tmp.path());
        let mut other = cask(json!([]));
        other.token = "other".into();
        let casks = [cask(json!([])), other];
        let error = uninstall_casks(&cfg, &casks, CaskUninstallOptions::default()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Problems with multiple casks:\nCask 'demo' is not installed.\nCask 'other' is not installed."
        );
    }
}

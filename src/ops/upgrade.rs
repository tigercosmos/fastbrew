//! `upgrade` for formulae: work out what is outdated, print the plan, and
//! install the new versions over the old ones.
//!
//! Ports the outdated/pinned partition and the summaries of `cmd/upgrade.rb`
//! and `cmd/upgrade/*.rb`, and `Homebrew::Upgrade` (`upgrade.rb`).

use crate::api::index::Index;
use crate::bottle::fetch;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::keg::{self, Keg, installed};
use crate::model::FormulaEntry;
use crate::ops::install::{self, InstallOptions, Mode, pluralize};
use crate::ops::outdated::{self, OutdatedFormula};
use crate::ops::{cleanup, plan};
use crate::output;

#[derive(Debug, Clone, Default)]
pub struct UpgradeOptions {
    pub dry_run: bool,
    pub force: bool,
    pub quiet: bool,
    pub verbose: bool,
    /// `--minimum-version`: leave a formula alone that is not below this.
    pub minimum_version: Option<String>,
}

/// `VersionChange`: one package of an install or upgrade summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionChange {
    pub name: String,
    pub old_version: Option<String>,
    pub new_version: String,
    /// The size of the download, such as `2.4MB`.
    pub size: Option<String>,
}

/// The formulae one `upgrade` is about.
pub struct FormulaPlan {
    targets: Vec<(OutdatedFormula, VersionChange)>,
}

/// Work out what to upgrade and record it in `summary`. Empty `roots` means
/// everything outdated, unless names were given.
///
/// The entries are the ones the CLI resolved, so `upgrade user/repo/jq` keeps
/// meaning the tap's formula. Racks that were not named resolve through their
/// receipt's tap.
pub fn plan_formulae(
    cfg: &Config,
    index: &Index,
    roots: &[FormulaEntry],
    opts: &UpgradeOptions,
    summary: &mut Summary,
) -> Result<FormulaPlan> {
    let named = !roots.is_empty();
    let outdated = if named {
        select_named(cfg, roots, opts)
    } else {
        outdated::outdated_formulae(cfg, index)
    };
    let (pinned, upgradeable): (Vec<_>, Vec<_>) = outdated.into_iter().partition(|f| f.pinned);

    // Checking everything up front means a formula only the Ruby `brew` can
    // upgrade (built from HEAD, no bottle for this platform, still installed
    // under its old name) hands the whole command over before any output or
    // any keg is touched. `brew upgrade` then derives the outdated set itself.
    // A dry run needs no bottle, exactly as Homebrew's does not.
    let mut targets: Vec<(OutdatedFormula, VersionChange)> = Vec::new();
    for formula in upgradeable {
        if !opts.dry_run {
            if formula.head {
                return Err(delegate(&formula, "was installed with `--HEAD`"));
            }
            if let Some(old) = &formula.needs_migration {
                return Err(delegate(
                    &formula,
                    &format!("has to be migrated from {old}"),
                ));
            }
            match plan::require_bottle(cfg, &formula.entry) {
                Ok(_) => {}
                Err(e @ Error::NeedsDelegation { .. }) => return Err(e),
                Err(e) => {
                    output::ofail(&format!("{}: {e}", formula.name));
                    continue;
                }
            }
        }
        let change = version_change(cfg, &formula);
        targets.push((formula, change));
    }

    if named && !pinned.is_empty() {
        // Naming a pinned formula explicitly is an error; a bare `upgrade`
        // only lists it.
        output::ofail(&format!(
            "Not upgrading {} pinned {}:",
            pinned.len(),
            packages(pinned.len())
        ));
    }
    for formula in targets.iter().map(|(f, _)| f).chain(&pinned) {
        match formula.entry.deprecate_disable() {
            Some(status) if status.disabled => summary.disabled.push(formula.name.clone()),
            Some(_) => summary.deprecated.push(formula.name.clone()),
            None => {}
        }
    }
    let pinned = pinned.iter().map(|f| version_change(cfg, f));
    summary.pinned_formulae.extend(pinned);
    summary
        .planned
        .extend(targets.iter().map(|(_, change)| change.clone()));
    Ok(FormulaPlan { targets })
}

/// `UpgradeCmd#preview_upgrades` for formulae: what else the upgrade would
/// install or remove. The sizes of the downloads go into the summary, which is
/// what shows the formulae themselves.
///
/// Returns whether dependencies would change, which Homebrew asks about.
pub fn preview_formulae(
    cfg: &Config,
    index: &Index,
    plan: &FormulaPlan,
    summary: &mut Summary,
) -> bool {
    let planned: Vec<String> = plan
        .targets
        .iter()
        .map(|(f, _)| f.entry.full_name())
        .collect();
    let mut any = false;
    let mut seen = std::collections::HashSet::new();
    let mut dependencies: Vec<(plan::Action, VersionChange)> = Vec::new();
    for (formula, _) in &plan.targets {
        for (action, change) in install::dependency_changes(cfg, index, &formula.entry) {
            any = true;
            if !planned.contains(&change.name) && seen.insert(change.name.clone()) {
                dependencies.push((action, change));
            }
        }
    }
    install::print_dependency_changes(dependencies, None);

    let entries: Vec<FormulaEntry> = plan.targets.iter().map(|(f, _)| f.entry.clone()).collect();
    cleanup::preview_cleanup_after_install(cfg, index, &entries);

    let bottles: Vec<_> = entries.iter().map(|f| plan::bottle_for(cfg, f)).collect();
    for (name, size) in planned.iter().zip(fetch::download_sizes(cfg, &bottles)) {
        if let Some(change) = summary.planned.iter_mut().find(|c| c.name == *name) {
            change.size = size;
        }
    }
    any
}

/// Install the new versions. A failure is reported and does not stop the
/// others. Returns what was upgraded, for the caller to clean up after.
pub fn run_formulae(
    cfg: &Config,
    index: &Index,
    plan: &FormulaPlan,
    opts: &UpgradeOptions,
    summary: &mut Summary,
) -> Result<Vec<FormulaEntry>> {
    let mut upgraded = Vec::new();
    for (formula, change) in &plan.targets {
        // Already upgraded as a dependency of an earlier one.
        if outdated::check(cfg, &formula.entry, false, None).is_none() {
            summary.done.push(change.clone());
            upgraded.push(formula.entry.clone());
            continue;
        }
        if !opts.quiet {
            output::ohai(&format!("Upgrading {}", formula.name));
            // `Upgrade.print_upgrade_message` joins the (empty) option list
            // after the version transition, so the line ends in a space.
            let old = change.old_version.as_deref().unwrap_or_default();
            let space = if old.is_empty() { "" } else { " " };
            println!("  {old}{space}-> {} ", change.new_version);
        }
        let install_opts = InstallOptions {
            force: opts.force,
            quiet: opts.quiet,
            verbose: opts.verbose,
            on_request: installed_on_request(cfg, &formula.entry),
            ..Default::default()
        };
        let result = install::install_formulae_with(
            cfg,
            index,
            std::slice::from_ref(&formula.entry),
            &install_opts,
            Mode { upgrade: true },
        );
        match result {
            Ok(()) => {
                summary.done.push(change.clone());
                upgraded.push(formula.entry.clone());
            }
            // A dependency without a bottle surfaces here, past the root
            // check above: still the Ruby `brew`'s job, not an `ofail`.
            Err(e @ Error::NeedsDelegation { .. }) => return Err(e),
            Err(e) => output::ofail(&format!("{}: {e}", formula.name)),
        }
    }
    Ok(upgraded)
}

/// The formulae of the command line that are outdated. Each of the others gets
/// a notice, or a failure when it is not installed at all.
fn select_named(
    cfg: &Config,
    roots: &[FormulaEntry],
    opts: &UpgradeOptions,
) -> Vec<OutdatedFormula> {
    let mut out = Vec::new();
    for entry in roots {
        let full_name = entry.full_name();
        let head = installed::is_head_install(cfg, &entry.name);
        let Some(formula) = outdated::check(cfg, entry, head, None) else {
            let newest = installed::installed_kegs(cfg, entry)
                .into_iter()
                .max_by(Keg::cmp_scheme_and_version);
            match newest {
                None => output::ofail(&format!("{full_name} not installed")),
                Some(k) if !opts.quiet => {
                    output::opoo(&format!("{full_name} {} already installed", k.version));
                }
                Some(_) => {}
            }
            continue;
        };
        if let Some(minimum) = &opts.minimum_version
            && outdated::kegs_below(cfg, entry, minimum).is_empty()
        {
            if !opts.quiet {
                output::opoo(&format!(
                    "Not upgrading {full_name}, the installed version is not below \
                     the minimum version {minimum}"
                ));
            }
            continue;
        }
        out.push(formula);
    }
    out
}

fn delegate(formula: &OutdatedFormula, reason: &str) -> Error {
    Error::NeedsDelegation {
        reason: format!("{} {reason}", formula.name),
    }
}

/// `Upgrade.create_formula_installer`: the opt-linked keg says whether the
/// formula was asked for; without one it counts as asked for.
fn installed_on_request(cfg: &Config, entry: &FormulaEntry) -> bool {
    opt_keg(cfg, entry).is_none_or(|keg| keg.receipt().is_ok_and(|r| r.installed_on_request))
}

/// The keg `opt/<name>` points at (`Formula#optlinked?`).
pub fn opt_keg(cfg: &Config, entry: &FormulaEntry) -> Option<Keg> {
    keg::keg_at_record(cfg, &cfg.opt_record(&entry.name))
}

/// `UpgradeCmd#formula_version_changes`: from the opt-linked version, if any.
fn version_change(cfg: &Config, formula: &OutdatedFormula) -> VersionChange {
    VersionChange {
        name: formula.name.clone(),
        old_version: opt_keg(cfg, &formula.entry).map(|k| k.version.to_string()),
        new_version: if formula.head {
            "latest HEAD".into()
        } else {
            formula.entry.pkg_version()
        },
        size: None,
    }
}

/// `UpgradeCmd::FinalUpgradeSummary`: what one `upgrade` is about, formulae and
/// casks together.
#[derive(Debug, Default)]
pub struct Summary {
    /// Whether packages were named on the command line.
    pub named: bool,
    pub planned: Vec<VersionChange>,
    pub done: Vec<VersionChange>,
    pub pinned_formulae: Vec<VersionChange>,
    pub pinned_casks: Vec<VersionChange>,
    pub deprecated: Vec<String>,
    pub disabled: Vec<String>,
    /// The sections already printed, which are not repeated.
    shown: Vec<(String, Vec<String>)>,
}

impl Summary {
    pub fn new(named: bool) -> Summary {
        Summary {
            named,
            ..Default::default()
        }
    }

    /// `UpgradeCmd#show_final_upgrade_summary` for a plan.
    pub fn show_plan(&mut self) {
        let changes = self.planned.clone();
        self.show("Would upgrade", &changes);
    }

    /// `UpgradeCmd#show_final_upgrade_summary` at the end: what was upgraded
    /// only counts once `installed` packages are more than one.
    pub fn show_result(&mut self, installed: usize) {
        let changes = if installed >= 2 {
            self.shown.clear();
            self.done.clone()
        } else {
            vec![]
        };
        self.show("Upgraded", &changes);
    }

    fn show(&mut self, action: &str, changes: &[VersionChange]) {
        let count = changes.len();
        let requested = if self.named { "requested " } else { "" };
        self.section(
            format!("{action} {count} {requested}outdated {}", packages(count)),
            version_changes(changes),
        );
        self.section(
            pluralize("Pinned formula", self.pinned_formulae.len()),
            version_changes(&self.pinned_formulae),
        );
        self.section(
            pluralize("Pinned cask", self.pinned_casks.len()),
            version_changes(&self.pinned_casks),
        );
        let deprecated = self.deprecated.iter().map(|n| format!("{n} (deprecated)"));
        let disabled = self.disabled.iter().map(|n| format!("{n} (disabled)"));
        let both: Vec<String> = deprecated.chain(disabled).collect();
        self.section(
            format!(
                "{} Deprecated or disabled {}",
                both.len(),
                packages(both.len())
            ),
            both,
        );
    }

    fn section(&mut self, title: String, lines: Vec<String>) {
        let section = (title, lines);
        if section.1.is_empty() || self.shown.contains(&section) {
            return;
        }
        output::ohai(&section.0);
        println!("{}", section.1.join("\n"));
        self.shown.push(section);
    }
}

/// `Formatter.version_changes`: `name old -> new` or `name version`, in
/// columns, followed by the download size when it is known. Versions too long
/// for the terminal are cut; redirected output has them in full.
pub fn version_changes(changes: &[VersionChange]) -> Vec<String> {
    let width = output::stdout_is_tty().then(output::terminal_width);
    align_version_changes(changes, width)
}

fn align_version_changes(changes: &[VersionChange], width: Option<usize>) -> Vec<String> {
    let len = |s: &str| s.chars().count();
    let name_width = changes.iter().map(|c| len(&c.name)).max().unwrap_or(0);
    let separator = if changes.len() == 1 { " " } else { "  " };
    let first = |c: &VersionChange| len(c.old_version.as_ref().unwrap_or(&c.new_version));
    let mut old_width = changes.iter().map(first).max().unwrap_or(0);
    let mut new_width = changes
        .iter()
        .filter(|c| c.old_version.is_some())
        .map(|c| len(&c.new_version))
        .max()
        .unwrap_or(0);
    if let Some(width) = width {
        const ARROW: usize = 4;
        // Room for XXX.YYY.ZZZ and "...", even if a narrow terminal must wrap.
        const MINIMUM: usize = 14;
        let arrow = if new_width > 0 { ARROW } else { 0 };
        let size = changes.iter().filter_map(|c| c.size.as_deref().map(len));
        let size = size.max().map_or(0, |size| size + 2 + separator.len());
        let available = width.saturating_sub(name_width + separator.len() + size + arrow);
        // Share the space evenly, but let a long version use what a short one
        // leaves over.
        old_width = old_width.min(
            available
                .saturating_sub(new_width)
                .max(available / 2)
                .max(MINIMUM),
        );
        new_width = available.saturating_sub(old_width).max(MINIMUM);
    }
    let truncate = |s: &str, max: usize| {
        if len(s) <= max {
            return s.to_string();
        }
        let kept: String = s.chars().take(max.saturating_sub(3)).collect();
        format!("{kept}...")
    };
    let versions: Vec<String> = changes
        .iter()
        .map(|c| match &c.old_version {
            None => truncate(&c.new_version, old_width),
            Some(old) => format!(
                "{:old_width$} -> {}",
                truncate(old, old_width),
                truncate(&c.new_version, new_width)
            ),
        })
        .collect();
    let versions_width = versions.iter().map(|v| len(v)).max().unwrap_or(0);
    changes
        .iter()
        .zip(versions)
        .map(|(c, versions)| {
            let size = c.size.as_ref().map(|s| format!("({s})"));
            let size = size.unwrap_or_default();
            let line = format!(
                "{:name_width$}{separator}{versions:versions_width$}{separator}{size}",
                c.name
            );
            line.trim_end().to_string()
        })
        .collect()
}

/// `Utils.pluralize("package", n)` without the count, which the headers above
/// print themselves.
pub fn packages(count: usize) -> &'static str {
    if count == 1 { "package" } else { "packages" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(name: &str, old: Option<&str>, new: &str) -> VersionChange {
        VersionChange {
            name: name.into(),
            old_version: old.map(str::to_string),
            new_version: new.into(),
            size: None,
        }
    }

    #[test]
    fn a_single_change_is_not_padded() {
        assert_eq!(
            align_version_changes(&[change("jq", Some("1.8.1"), "1.8.2")], None),
            ["jq 1.8.1 -> 1.8.2"]
        );
        assert_eq!(
            align_version_changes(&[change("jq", None, "1.8.2")], None),
            ["jq 1.8.2"]
        );
    }

    #[test]
    fn several_changes_are_column_aligned() {
        assert_eq!(
            align_version_changes(
                &[
                    change("jq", Some("1.8.1"), "1.8.2"),
                    change("oniguruma", Some("6.9.10"), "6.9.11"),
                    change("xz", None, "5.8"),
                ],
                None
            ),
            [
                "jq         1.8.1  -> 1.8.2",
                "oniguruma  6.9.10 -> 6.9.11",
                "xz         5.8",
            ]
        );
    }

    #[test]
    fn sizes_have_their_own_column() {
        let sized = |name, old, new, size: &str| VersionChange {
            size: Some(size.into()),
            ..change(name, old, new)
        };
        assert_eq!(
            align_version_changes(
                &[
                    sized("sqlite", None, "3.55.0", "1.9MB"),
                    sized("ripgrep", Some("0.0.1"), "16.0.0", "2.2MB"),
                    change("jq", None, "1.8.2"),
                ],
                None
            ),
            [
                "sqlite   3.55.0            (1.9MB)",
                "ripgrep  0.0.1  -> 16.0.0  (2.2MB)",
                "jq       1.8.2",
            ]
        );
    }

    #[test]
    fn long_versions_are_cut_to_the_terminal() {
        let long = "2026-01-02-0123456789abcdef0123456789abcdef";
        let lines = align_version_changes(&[change("tool", Some(long), long)], Some(60));
        assert_eq!(lines[0].len(), 60);
        assert_eq!(lines[0].matches("...").count(), 2);
        // Without a terminal they stay whole.
        let lines = align_version_changes(&[change("tool", Some(long), long)], None);
        assert_eq!(lines[0], format!("tool {long} -> {long}"));
    }
}

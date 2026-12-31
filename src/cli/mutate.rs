//! Mutating commands: parse Homebrew's flags and hand the work to `ops`,
//! `cask`, `services` and `tap`.
//!
//! The heavy lifting lives in those modules; this file only builds their
//! option structs, resolves names and applies the delegation rules from
//! `docs/DESIGN.md` 5 (source builds and `--HEAD` go to the Ruby `brew`).

use clap::Args;

use crate::cask::install::CaskInstallOptions;
use crate::cask::upgrade::{self as cask_upgrade, Greedy};
use crate::error::{Error, Result};
use crate::keg::installed;
use crate::ops::caveats;
use crate::ops::cleanup::CleanupOptions;
use crate::ops::install::InstallOptions;
use crate::ops::uninstall::UninstallOptions;
use crate::ops::upgrade::{self, Summary, UpgradeOptions};
use crate::output;
use crate::resolve::{self, Kind};

use super::Ctx;

fn kind_of(formula: bool, cask: bool) -> Kind {
    match (formula, cask) {
        (true, false) => Kind::Formula,
        (false, true) => Kind::Cask,
        _ => Kind::Any,
    }
}

/// Split names into resolved formulae and casks.
///
/// The resolved entry is what reaches `ops` and `cask`, not its bare name:
/// re-resolving `user/repo/jq` downstream would give core's `jq`, because the
/// API loader runs before any tap loader, and the same holds for a cask a tap
/// qualifies.
///
/// `acting_on_installed` names the command for
/// [`resolve::check_installed_tap`], which refuses a tap-qualified name whose
/// rack holds another tap's package. `fetch` passes `None`: it only downloads,
/// and never touches the rack.
fn partition(
    ctx: &Ctx,
    names: &[String],
    kind: Kind,
    acting_on_installed: Option<&str>,
) -> Result<(
    Vec<crate::model::FormulaEntry>,
    Vec<crate::model::CaskEntry>,
)> {
    let index = ctx.index()?;
    let mut formulae = Vec::new();
    let mut casks = Vec::new();
    for name in names {
        match resolve::resolve(&ctx.cfg, index, name, kind)? {
            resolve::Resolved::Formula(f) => {
                if let Some(action) = acting_on_installed {
                    resolve::check_installed_tap(&ctx.cfg, name, &f, action)?;
                }
                formulae.push(f);
            }
            resolve::Resolved::Cask(c) => casks.push(c),
        }
    }
    Ok((formulae, casks))
}

#[derive(Args, Debug)]
pub struct InstallArgs {
    #[arg(value_name = "formula|cask", required = true)]
    pub names: Vec<String>,
    // Homebrew: `conflicts "--formula", "--cask"`.
    #[arg(long, visible_alias = "formulae", conflicts_with = "cask")]
    pub formula: bool,
    #[arg(long, visible_alias = "casks")]
    pub cask: bool,
    /// Install the dependencies but not the formula itself.
    #[arg(long)]
    pub only_dependencies: bool,
    /// Skip installing any dependencies.
    #[arg(long)]
    pub ignore_dependencies: bool,
    #[arg(short = 'f', long)]
    pub force: bool,
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// Delete files that already exist in the prefix while linking.
    #[arg(long)]
    pub overwrite: bool,
    #[arg(long)]
    pub skip_post_install: bool,
    /// Compile from source instead of pouring a bottle (delegates to brew).
    #[arg(short = 's', long)]
    pub build_from_source: bool,
    /// Install the HEAD version (delegates to brew).
    #[arg(long = "HEAD")]
    pub head: bool,
    #[arg(long)]
    pub keep_tmp: bool,
    /// Adopt an existing app at the target path (casks).
    #[arg(long)]
    pub adopt: bool,
    #[arg(long)]
    pub skip_cask_deps: bool,
    /// Require all casks to have a checksum.
    #[arg(long)]
    pub require_sha: bool,
    /// Disable linking of a cask's helper executables.
    #[arg(long)]
    pub no_binaries: bool,
    /// Enable linking of a cask's helper executables (the default).
    #[arg(long, conflicts_with = "no_binaries")]
    pub binaries: bool,
    /// Do not quarantine a cask's download and staged files.
    #[arg(long)]
    pub no_quarantine: bool,
    /// Quarantine a cask's download and staged files (the default).
    #[arg(long, conflicts_with = "no_quarantine")]
    pub quarantine: bool,
    /// Install without marking the package as installed on request.
    #[arg(long)]
    pub as_dependency: bool,
    /// Remove all files associated with a cask before reinstalling it.
    #[arg(long)]
    pub zap: bool,
    #[arg(long, value_name = "path")]
    pub appdir: Option<String>,
    #[arg(long, value_name = "path")]
    pub fontdir: Option<String>,
}

pub fn install(ctx: &Ctx, args: &InstallArgs, reinstall: bool) -> Result<()> {
    if args.build_from_source || args.head {
        let reason = if args.head {
            "`--HEAD` installs need the Ruby formula DSL"
        } else {
            "`--build-from-source` needs the Ruby formula DSL"
        };
        return ctx.delegate(reason);
    }
    crate::update::auto_update_if_needed(&ctx.cfg, "install", &args.names);
    let action = if reinstall { "reinstall" } else { "install" };
    let (formulae, casks) = partition(
        ctx,
        &args.names,
        kind_of(args.formula, args.cask),
        Some(action),
    )?;
    let index = ctx.index()?;

    if !formulae.is_empty() {
        let opts = InstallOptions {
            only_dependencies: args.only_dependencies,
            ignore_dependencies: args.ignore_dependencies,
            force: args.force,
            dry_run: args.dry_run,
            overwrite: args.overwrite,
            skip_post_install: args.skip_post_install,
            quiet: ctx.quiet,
            verbose: ctx.verbose,
            reinstall,
            on_request: !args.as_dependency,
            build_from_source: args.build_from_source,
            head: args.head,
            keep_tmp: args.keep_tmp,
        };
        crate::ops::install::install_formulae_entries(&ctx.cfg, index, &formulae, &opts)?;
    }
    if !casks.is_empty() {
        let opts = cask_options(ctx, args, reinstall);
        let before = installed_cask_versions(ctx);
        crate::cask::install::install_casks(&ctx.cfg, index, &casks, &opts)?;
        clean_changed_casks(ctx, &before, &casks)?;
    }
    crate::ops::cleanup::periodic_cleanup(&ctx.cfg, index, args.dry_run);
    Ok(())
}

/// Every installed cask with its version.
fn installed_cask_versions(ctx: &Ctx) -> Vec<(String, String)> {
    crate::cask::installed_casks(&ctx.cfg)
        .into_iter()
        .map(|c| (c.token, c.version))
        .collect()
}

/// The casks whose installed version is another one than `before`, and the
/// `named` ones.
fn changed_casks(
    ctx: &Ctx,
    before: &[(String, String)],
    named: &[crate::model::CaskEntry],
) -> Vec<String> {
    installed_cask_versions(ctx)
        .into_iter()
        .filter(|c| !before.contains(c) || named.iter().any(|n| n.token == c.0))
        .map(|(token, _)| token)
        .collect()
}

/// The cask half of `Cleanup.install_clean!`.
fn clean_changed_casks(
    ctx: &Ctx,
    before: &[(String, String)],
    named: &[crate::model::CaskEntry],
) -> Result<()> {
    let changed = changed_casks(ctx, before, named);
    crate::ops::cleanup::cleanup_after_install(&ctx.cfg, ctx.index()?, &[], &changed);
    Ok(())
}

fn cask_options(ctx: &Ctx, args: &InstallArgs, reinstall: bool) -> CaskInstallOptions {
    let mut explicit_dir_flags = Vec::new();
    if let Some(d) = &args.appdir {
        explicit_dir_flags.push(format!("--appdir={d}"));
    }
    if let Some(d) = &args.fontdir {
        explicit_dir_flags.push(format!("--fontdir={d}"));
    }
    // `cask_options`: the switches come from the command line first, then
    // from `HOMEBREW_CASK_OPTS`.
    let env = &ctx.cfg.cask_opts;
    let binaries = switch(ctx, args.binaries, args.no_binaries, "binaries");
    let quarantine = switch(ctx, args.quarantine, args.no_quarantine, "quarantine");
    CaskInstallOptions {
        force: args.force,
        adopt: args.adopt,
        skip_cask_deps: args.skip_cask_deps,
        dry_run: args.dry_run,
        quiet: ctx.quiet,
        verbose: ctx.verbose,
        reinstall,
        explicit_dir_flags,
        skip_binaries: binaries == Some(false),
        require_sha: args.require_sha
            || crate::cask::config::bool_flag(env, "require-sha").unwrap_or(false),
        installed_as_dependency: args.as_dependency,
        zap: args.zap,
        upgrade: false,
        dependency_chain: Vec::new(),
        no_quarantine: quarantine == Some(false),
        no_quit: false,
    }
}

/// A cask switch: the command line first, then `HOMEBREW_CASK_OPTS`.
fn switch(ctx: &Ctx, on: bool, off: bool, name: &str) -> Option<bool> {
    match (on, off) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => crate::cask::config::bool_flag(&ctx.cfg.cask_opts, name),
    }
}

#[derive(Args, Debug)]
pub struct UpgradeArgs {
    #[arg(value_name = "formula|cask")]
    pub names: Vec<String>,
    // Homebrew: `conflicts "--formula", "--cask"`.
    #[arg(long, visible_alias = "formulae", conflicts_with = "cask")]
    pub formula: bool,
    #[arg(long, visible_alias = "casks")]
    pub cask: bool,
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    #[arg(short = 'f', long)]
    pub force: bool,
    #[arg(short = 'g', long)]
    pub greedy: bool,
    /// Also upgrade casks with `version :latest`.
    #[arg(long)]
    pub greedy_latest: bool,
    /// Also upgrade casks with `auto_updates true`.
    #[arg(long)]
    pub greedy_auto_updates: bool,
    /// Do not quarantine a cask's download and staged files.
    #[arg(long)]
    pub no_quarantine: bool,
    /// Quarantine a cask's download and staged files (the default).
    #[arg(long, conflicts_with = "no_quarantine")]
    pub quarantine: bool,
    /// Only upgrade a package whose installed version is below this.
    #[arg(long, visible_alias = "min-version", value_name = "version")]
    pub minimum_version: Option<String>,
    /// Only formulae with known vulnerabilities (delegates to brew).
    #[arg(long, conflicts_with = "cask")]
    pub vulnerable: bool,
    /// Only vulnerabilities of at least this severity (delegates to brew).
    #[arg(long, requires = "vulnerable")]
    pub severity: Option<String>,
    /// Check HEAD installations against upstream (delegates to brew).
    #[arg(long = "fetch-HEAD", conflicts_with = "cask")]
    pub fetch_head: bool,
    /// Do not print the plan before upgrading.
    #[arg(short = 'y', long, visible_alias = "no-ask")]
    pub yes: bool,
    #[arg(long, hide = true, conflicts_with = "yes")]
    pub ask: bool,
    /// Do not quit running cask applications.
    #[arg(long)]
    pub no_quit: bool,
    /// Skip installing cask dependencies.
    #[arg(long)]
    pub skip_cask_deps: bool,
    /// Require all casks to have a checksum.
    #[arg(long)]
    pub require_sha: bool,
    /// Disable linking of a cask's helper executables.
    #[arg(long)]
    pub no_binaries: bool,
    /// Enable linking of a cask's helper executables (the default).
    #[arg(long, conflicts_with = "no_binaries")]
    pub binaries: bool,
}

pub fn upgrade(ctx: &Ctx, args: &UpgradeArgs) -> Result<()> {
    if args.ask {
        return Err(Error::user(
            "Calling the `--ask` switch is disabled. Use the default behaviour instead.",
        ));
    }
    if args.minimum_version.is_some() && args.names.len() != 1 {
        return Err(Error::user(
            "Invalid usage: `--minimum-version` requires exactly one formula or cask argument.",
        ));
    }
    if args.vulnerable {
        return ctx.delegate("`--vulnerable` needs the Ruby `brew`'s OSV.dev scanner");
    }
    if args.fetch_head {
        return ctx.delegate("`--fetch-HEAD` needs the Ruby formula DSL");
    }
    crate::update::auto_update_if_needed(&ctx.cfg, "upgrade", &args.names);
    let index = ctx.index()?;
    // A name nothing goes by does not stop the others; it is reported last.
    let mut formulae = Vec::new();
    let mut casks = Vec::new();
    let mut unavailable = Vec::new();
    for name in &args.names {
        match partition(
            ctx,
            std::slice::from_ref(name),
            kind_of(args.formula, args.cask),
            Some("upgrade"),
        ) {
            // `to_resolved_formulae`: a bare name means what is installed by
            // it, which may come from a tap that shadows homebrew/core.
            Ok((f, _)) if !f.is_empty() => {
                match crate::ops::outdated::resolve_named(&ctx.cfg, index, name) {
                    Ok((formula, _)) => formulae.push(formula),
                    Err(e) => unavailable.push(e),
                }
            }
            Ok((_, c)) => casks.extend(c),
            Err(e @ Error::NeedsDelegation { .. }) => return Err(e),
            Err(e) => unavailable.push(e),
        }
    }
    let want_formulae = !args.cask || args.formula;
    let want_casks = !args.formula || args.cask;

    let mut summary = Summary::new(!args.names.is_empty());
    let no_ask = args.yes || crate::config::env_flag("HOMEBREW_NO_ASK");
    // Homebrew asks before it goes on; fastbrew only shows what it would ask
    // about.
    let preview = args.dry_run || !no_ask;

    let formula_opts = UpgradeOptions {
        dry_run: args.dry_run,
        force: args.force,
        quiet: ctx.quiet,
        verbose: ctx.verbose,
        minimum_version: args.minimum_version.clone(),
    };
    let mut formula_plan = None;
    let mut dependencies_change = false;
    if want_formulae && (args.names.is_empty() || !formulae.is_empty()) {
        let plan = upgrade::plan_formulae(&ctx.cfg, index, &formulae, &formula_opts, &mut summary)?;
        if preview {
            dependencies_change = upgrade::preview_formulae(&ctx.cfg, index, &plan, &mut summary);
        }
        formula_plan = Some(plan);
    }

    if let Some(minimum) = &args.minimum_version {
        casks.retain(|cask| {
            let below = crate::ops::outdated::cask_installed_below(&ctx.cfg, &cask.token, minimum);
            if !below && !ctx.quiet {
                output::opoo(&format!(
                    "Not upgrading {}, the installed version is not below the minimum version {minimum}",
                    cask.token
                ));
            }
            below
        });
    }
    let quarantine = switch(ctx, args.quarantine, args.no_quarantine, "quarantine");
    let binaries = switch(ctx, args.binaries, args.no_binaries, "binaries");
    let cask_opts = CaskInstallOptions {
        force: args.force,
        dry_run: args.dry_run,
        quiet: ctx.quiet,
        verbose: ctx.verbose,
        no_quarantine: quarantine == Some(false),
        no_quit: args.no_quit || crate::config::env_flag("HOMEBREW_NO_UPGRADE_QUIT_CASKS"),
        skip_cask_deps: args.skip_cask_deps,
        require_sha: switch(ctx, args.require_sha, false, "require-sha") == Some(true),
        skip_binaries: binaries == Some(false),
        ..Default::default()
    };
    let mut cask_plan = Vec::new();
    if want_casks && (args.names.is_empty() || !casks.is_empty()) {
        let greedy = Greedy {
            all: args.greedy,
            latest: args.greedy_latest,
            auto_updates: args.greedy_auto_updates,
        };
        match cask_upgrade::plan_casks(
            &ctx.cfg,
            index,
            &casks,
            greedy,
            &cask_opts,
            preview,
            &mut summary,
        ) {
            Ok(plan) => cask_plan = plan,
            // This does not keep the formulae from upgrading.
            Err(e) => output::ofail(&e.to_string()),
        }
    }

    // `Install.ask_prompt_needed?`: with names given, only a plan that goes
    // beyond them.
    let unasked = summary
        .planned
        .iter()
        .any(|c| !args.names.contains(&c.name));
    let beyond_names = args.names.is_empty() || dependencies_change || unasked;
    if !args.dry_run && preview && !summary.planned.is_empty() && beyond_names {
        summary.show_plan();
    }

    let before = output::packages_installed();
    let mut upgraded = Vec::new();
    let mut upgraded_casks = Vec::new();
    if !args.dry_run {
        if let Some(plan) = &formula_plan {
            upgraded = upgrade::run_formulae(&ctx.cfg, index, plan, &formula_opts, &mut summary)?;
        }
        let versions = installed_cask_versions(ctx);
        cask_upgrade::run_casks(&ctx.cfg, index, &cask_plan, &cask_opts, &mut summary);
        upgraded_casks = changed_casks(ctx, &versions, &[]);
    }
    for error in unavailable {
        output::ofail(&error.to_string());
    }
    if !args.dry_run {
        crate::ops::cleanup::cleanup_after_install(&ctx.cfg, index, &upgraded, &upgraded_casks);
    }
    crate::ops::cleanup::periodic_cleanup(&ctx.cfg, index, args.dry_run);
    if args.dry_run {
        summary.show_plan();
    } else {
        summary.show_result(output::packages_installed() - before);
    }
    Ok(())
}

#[derive(Args, Debug)]
pub struct UninstallArgs {
    #[arg(value_name = "formula|cask", required = true)]
    pub names: Vec<String>,
    // Homebrew: `conflicts "--formula", "--cask"`.
    #[arg(long, visible_alias = "formulae", conflicts_with = "cask")]
    pub formula: bool,
    #[arg(long, visible_alias = "casks")]
    pub cask: bool,
    #[arg(short = 'f', long)]
    pub force: bool,
    #[arg(long)]
    pub ignore_dependencies: bool,
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// Also remove all files associated with a cask.
    #[arg(long)]
    pub zap: bool,
}

pub fn uninstall(ctx: &Ctx, args: &UninstallArgs) -> Result<()> {
    let index = ctx.index()?;
    // A name that is unknown or not installed does not stop the others; it is
    // reported once they are done.
    let mut formulae = Vec::new();
    let mut casks = Vec::new();
    let mut errors = Vec::new();
    for name in &args.names {
        match partition(
            ctx,
            std::slice::from_ref(name),
            kind_of(args.formula, args.cask),
            Some("uninstall"),
        ) {
            Ok((f, c)) => {
                formulae.extend(f);
                casks.extend(c);
            }
            Err(e @ Error::NeedsDelegation { .. }) => return Err(e),
            Err(e) => errors.push(e),
        }
    }
    let (racks, missing) =
        crate::ops::uninstall::select_kegs(&ctx.cfg, index, &formulae, args.force)?;
    errors.extend(missing);

    let opts = UninstallOptions {
        force: args.force,
        ignore_dependencies: args.ignore_dependencies,
        dry_run: args.dry_run,
    };
    let cask_tokens: Vec<String> = casks.iter().map(|c| c.token.clone()).collect();
    // `Cask::Uninstall.check_dependent_casks`; `uninstall_kegs` then refuses
    // the formulae along with the casks.
    if !args.ignore_dependencies
        && let Some(message) =
            crate::cask::uninstall::dependents_message(&ctx.cfg, index, &casks, &args.names)
    {
        return Err(Error::user(message));
    }
    let removed = crate::ops::uninstall::uninstall_kegs(
        &ctx.cfg,
        index,
        &racks,
        &cask_tokens,
        &args.names,
        &opts,
    )?;
    // A pinned formula is skipped without stopping the others.
    let skipped = racks.iter().map(|(_, kegs)| kegs.len()).sum::<usize>() > removed.len();
    let mut cask_failed = false;
    if !casks.is_empty() {
        let opts = crate::cask::uninstall::CaskUninstallOptions {
            zap: args.zap,
            force: args.force,
            dry_run: args.dry_run,
        };
        if let Err(e) = crate::cask::uninstall::uninstall_casks(&ctx.cfg, &casks, opts) {
            output::ofail(&e.to_string());
            cask_failed = true;
        }
    }

    if !args.dry_run {
        crate::ops::autoremove::warn_about_autoremove_variable();
    }
    let removes_something = !(removed.is_empty() && casks.is_empty());
    // It removes nothing once something has failed, like Homebrew's.
    if !ctx.cfg.no_autoremove() && !cask_failed && (!args.dry_run || removes_something) {
        // A dry run has to be told what would be gone by now.
        let (kegs, casks) = if args.dry_run {
            (removed, cask_tokens)
        } else {
            (vec![], vec![])
        };
        crate::ops::autoremove::autoremove(&ctx.cfg, index, args.dry_run, &kegs, &casks)?;
    }

    if skipped {
        output::set_failed();
    }
    if !args.force {
        for error in errors {
            output::ofail(&error.to_string());
        }
    }
    Ok(())
}

#[derive(Args, Debug)]
pub struct AutoremoveArgs {
    #[arg(short = 'n', long)]
    pub dry_run: bool,
}

pub fn autoremove(ctx: &Ctx, args: &AutoremoveArgs) -> Result<()> {
    let index = ctx.index()?;
    crate::ops::autoremove::autoremove(&ctx.cfg, index, args.dry_run, &[], &[])
}

#[derive(Args, Debug)]
pub struct CleanupArgs {
    #[arg(value_name = "formula|cask")]
    pub names: Vec<String>,
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// Scrub the cache, removing all downloads.
    #[arg(short = 's', long)]
    pub scrub: bool,
    /// Remove all cache files older than this many days.
    #[arg(long, value_name = "days")]
    pub prune: Option<String>,
    /// Only prune the symlinks and directories from the prefix.
    #[arg(long)]
    pub prune_prefix: bool,
}

pub fn cleanup(ctx: &Ctx, args: &CleanupArgs) -> Result<()> {
    let index = ctx.index()?;
    let prune_days =
        match args.prune.as_deref() {
            None => None,
            Some("all") => Some(0),
            Some(days) => Some(days.parse::<u64>().map_err(|_| {
                Error::user("Invalid usage: `--prune` expects an integer or `all`.")
            })?),
        };
    let opts = CleanupOptions {
        dry_run: args.dry_run,
        scrub: args.scrub,
        prune_days,
        prune_prefix: args.prune_prefix,
        quiet: ctx.quiet,
    };
    crate::ops::cleanup::cleanup(&ctx.cfg, index, &args.names, &opts)
}

#[derive(Args, Debug)]
pub struct LinkArgs {
    #[arg(value_name = "formula", required = true)]
    pub names: Vec<String>,
    /// Delete files that already exist in the prefix while linking.
    #[arg(long)]
    pub overwrite: bool,
    /// Allow keg-only formulae to be linked.
    #[arg(short = 'f', long)]
    pub force: bool,
    /// List the files that would be linked or deleted.
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    // Homebrew: `conflicts "--formula", "--cask"`.
    #[arg(long, visible_alias = "formulae", conflicts_with = "cask")]
    pub formula: bool,
    /// Link a cask's binaries, manpages and completions (delegates to brew).
    #[arg(long, visible_alias = "casks")]
    pub cask: bool,
}

/// The keg `link`/`unlink`/`postinstall` operate on: the latest installed
/// version (`NamedArgs#resolve_latest_keg`), or `NoSuchKegError`.
fn latest_keg(ctx: &Ctx, name: &str) -> Result<crate::keg::Keg> {
    crate::keg::latest_keg(&ctx.cfg, name).ok_or_else(|| no_such_keg(ctx, name))
}

/// `NoSuchKegError`, or the unknown name's own error when nothing by that name
/// exists at all.
pub(super) fn no_such_keg(ctx: &Ctx, name: &str) -> Error {
    let known = ctx
        .index()
        .and_then(|index| resolve::resolve_formula(&ctx.cfg, index, name));
    match known {
        Err(error @ Error::Unavailable { .. }) => error,
        _ => Error::user(format!("No such keg: {}", ctx.cfg.rack(name).display())),
    }
}

pub fn link(ctx: &Ctx, args: &LinkArgs, link_it: bool) -> Result<()> {
    if args.cask {
        let what = if link_it { "link" } else { "unlink" };
        return ctx.delegate(&format!("`{what} --cask` is not implemented by fastbrew"));
    }
    let index = ctx.index()?;
    let opts = crate::keg::link::LinkOptions {
        overwrite: args.overwrite,
        dry_run: args.dry_run,
        verbose: ctx.verbose,
    };
    for name in &args.names {
        // A keg may outlive its formula; fall back to the rack's name. The
        // rack's own receipt picks the tap (`Formulary.from_rack`).
        let formula = resolve::resolve_installed(&ctx.cfg, index, name).ok();
        if let Some(f) = formula.as_ref() {
            let action = if link_it { "link" } else { "unlink" };
            resolve::check_installed_tap(&ctx.cfg, name, f, action)?;
        }
        let short = formula
            .as_ref()
            .map(|f| f.name.clone())
            .unwrap_or_else(|| name.rsplit('/').next().unwrap_or(name).to_string());
        // `link` takes the newest keg (`resolve_latest_keg`), `unlink` the one
        // whose records are actually in the prefix (`resolve_default_keg`).
        let keg = if link_it {
            latest_keg(ctx, &short)?
        } else {
            crate::keg::default_keg(&ctx.cfg, &short).ok_or_else(|| no_such_keg(ctx, &short))?
        };
        // Linking and unlinking rewrite the prefix records of this rack, so
        // they take the same lock every other destructive operation does. A
        // `--dry-run` only lists, so it stays lock-free.
        let _lock = if args.dry_run {
            None
        } else {
            Some(crate::keg::lock::lock_formula(&ctx.cfg, &short)?)
        };

        if !link_it {
            if args.dry_run {
                println!("Would remove:");
            }
            if !args.dry_run {
                print!("Unlinking {}... ", keg.path.display());
                if ctx.verbose {
                    println!();
                }
                output::flush();
            }
            let removed = crate::keg::link::unlink(&ctx.cfg, &keg, opts)?;
            if !args.dry_run {
                println!("{removed} symlinks removed.");
            }
            continue;
        }

        if keg.is_linked(&ctx.cfg) {
            output::opoo(&format!("Already linked: {}", keg.path.display()));
            let keg_only = formula.as_ref().is_some_and(|f| f.is_keg_only());
            let flag = if keg_only && !is_versioned_keg_only(formula.as_ref()) {
                "--force "
            } else {
                ""
            };
            println!("To relink, run:\n  brew unlink {short} && brew link {flag}{short}");
            continue;
        }

        if args.dry_run {
            println!(
                "{}",
                if args.overwrite {
                    "Would remove:"
                } else {
                    "Would link:"
                }
            );
            let globs = formula
                .as_ref()
                .map(|f| f.link_overwrite_paths.clone())
                .unwrap_or_default();
            crate::keg::link::link(&ctx.cfg, &keg, &globs, opts)?;
            if formula.as_ref().is_some_and(|f| f.is_keg_only())
                && !is_versioned_keg_only(formula.as_ref())
            {
                print!("{}", keg_only_path_message(ctx, &keg));
            }
            continue;
        }

        if let Some(f) = formula.as_ref().filter(|f| f.is_keg_only()) {
            let by_macos = matches!(
                f.keg_only().map(|(reason, _)| reason),
                Some(crate::model::KegOnly::ProvidedByMacos)
                    | Some(crate::model::KegOnly::ShadowedByMacos)
            );
            if by_macos && ctx.cfg.is_default_prefix() {
                let current = crate::keg::Keg::new(&ctx.cfg, &f.name, &f.pkg_version());
                let hints = caveats::keg_only_text(&ctx.cfg, f, &current, false, true)
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty())
                    .map(|text| format!("\n{text}"))
                    .unwrap_or_default();
                output::opoo(&format!(
                    "Did not link {short} because it would override software provided by macOS.{hints}"
                ));
                continue;
            }
            if !args.force && !is_versioned_keg_only(formula.as_ref()) {
                output::opoo(&format!(
                    "{short} is keg-only and must be linked with `--force`."
                ));
                print!("{}", keg_only_path_message(ctx, &keg));
                continue;
            }
        }

        print!("Linking {}... ", keg.path.display());
        if ctx.verbose {
            println!();
        }
        output::flush();
        let globs = formula
            .as_ref()
            .map(|f| f.link_overwrite_paths.clone())
            .unwrap_or_default();
        match crate::keg::link::link(&ctx.cfg, &keg, &globs, opts) {
            Ok(n) => println!("{n} symlinks created."),
            Err(e) => {
                println!();
                return Err(e);
            }
        }
        if formula.as_ref().is_some_and(|f| f.is_keg_only())
            && !is_versioned_keg_only(formula.as_ref())
        {
            print!("{}", keg_only_path_message(ctx, &keg));
        }
    }
    Ok(())
}

fn is_versioned_keg_only(formula: Option<&crate::model::FormulaEntry>) -> bool {
    formula
        .and_then(|f| f.keg_only())
        .map(|(reason, _)| reason == crate::model::KegOnly::VersionedFormula)
        .unwrap_or(false)
}

/// `Link#puts_keg_only_path_message`.
fn keg_only_path_message(ctx: &Ctx, keg: &crate::keg::Keg) -> String {
    let bin = keg.path.join("bin").is_dir();
    let sbin = keg.path.join("sbin").is_dir();
    if !bin && !sbin {
        return String::new();
    }
    let opt = ctx.cfg.opt_record(&keg.name);
    let shell = crate::shell::Shell::preferred();
    let mut out = format!("\nTo put {} first in your PATH, run:\n", keg.name);
    if bin {
        out.push_str(&format!(
            "  {}\n",
            shell.prepend_path_in_profile(&opt.join("bin"))
        ));
    }
    if sbin {
        out.push_str(&format!(
            "  {}\n",
            shell.prepend_path_in_profile(&opt.join("sbin"))
        ));
    }
    out
}

#[derive(Args, Debug)]
pub struct PinArgs {
    #[arg(value_name = "formula|cask", required = true)]
    pub names: Vec<String>,
    // Homebrew: `conflicts "--formula", "--cask"`.
    #[arg(long, visible_alias = "formulae", conflicts_with = "cask")]
    pub formula: bool,
    #[arg(long, visible_alias = "casks")]
    pub cask: bool,
}

pub fn pin(ctx: &Ctx, args: &PinArgs, pin_it: bool) -> Result<()> {
    let index = ctx.index()?;
    for name in &args.names {
        // `NamedArgs#to_resolved_formulae_to_casks`: a bare name may be
        // either, and `--cask` makes every name a cask.
        if args.cask || (!args.formula && is_cask_name(ctx, name)) {
            pin_cask(ctx, name, pin_it)?;
            continue;
        }
        // Pinning acts on an installed keg, so the rack's receipt picks the tap.
        let formula = resolve::resolve_installed(&ctx.cfg, index, name)?;
        let action = if pin_it { "pin" } else { "unpin" };
        resolve::check_installed_tap(&ctx.cfg, name, &formula, action)?;
        let full = formula.full_name();
        let pinned = installed::is_pinned(&ctx.cfg, &formula);
        // `Formula#pinnable?`: there has to be a keg to pin.
        let pinnable = !installed::installed_kegs(&ctx.cfg, &formula).is_empty();
        if pin_it {
            if pinned {
                output::opoo(&format!("{full} already pinned"));
            } else if !pinnable {
                output::ofail(&format!("{full} not installed"));
            } else {
                crate::ops::pin::pin(&ctx.cfg, &formula)?;
            }
        } else if pinned {
            crate::ops::pin::unpin(&ctx.cfg, &formula)?;
        } else if !pinnable {
            // `cmd/unpin.rb` uses `onoe`, which does not set the exit status.
            output::onoe(&format!("{full} not installed"));
        } else {
            output::opoo(&format!("{full} not pinned"));
        }
    }
    Ok(())
}

/// Whether a bare name means a cask here: only an installed one, so a name a
/// formula also carries keeps meaning the formula (`to_resolved_formulae_to_casks`
/// resolves formulae first).
fn is_cask_name(ctx: &Ctx, name: &str) -> bool {
    crate::keg::installed_kegs(&ctx.cfg, name.rsplit('/').next().unwrap_or(name)).is_empty()
        && crate::cask::installed_cask(&ctx.cfg, name).is_some()
}

/// `cmd/pin.rb` and `cmd/unpin.rb` for a cask.
fn pin_cask(ctx: &Ctx, name: &str, pin_it: bool) -> Result<()> {
    let index = ctx.index()?;
    let cask = resolve::resolve_cask(&ctx.cfg, index, name)?;
    let full = cask.full_token();
    let installed = crate::cask::installed_cask(&ctx.cfg, &cask.token);
    let pinned = crate::cask::is_pinned(&ctx.cfg, &cask.token);
    if pin_it {
        if pinned {
            output::opoo(&format!("{full} already pinned"));
        } else if let Some(installed) = &installed {
            crate::cask::pin(&ctx.cfg, installed)?;
            if cask.auto_updates {
                output::opoo(&format!(
                    "{full} has `auto_updates true` and may update itself outside Homebrew despite being pinned."
                ));
            }
        } else {
            output::ofail(&format!("{full} not installed"));
        }
        return Ok(());
    }
    // `cmd/unpin.rb` drops a dangling record too.
    if pinned || crate::cask::pin_path(&ctx.cfg, &cask.token).is_symlink() {
        crate::cask::unpin(&ctx.cfg, &cask.token)?;
    } else if installed.is_none() {
        output::onoe(&format!("{full} not installed"));
    } else {
        output::opoo(&format!("{full} not pinned"));
    }
    Ok(())
}

#[derive(Args, Debug)]
pub struct PostinstallArgs {
    #[arg(value_name = "formula", required = true)]
    pub names: Vec<String>,
}

pub fn postinstall(ctx: &Ctx, args: &PostinstallArgs) -> Result<()> {
    let index = ctx.index()?;
    for name in &args.names {
        let formula = resolve::resolve_installed(&ctx.cfg, index, name)?;
        resolve::check_installed_tap(&ctx.cfg, name, &formula, "postinstall")?;
        let keg = latest_keg(ctx, &formula.name)?;
        // A Ruby `post_install` is the Ruby `brew`'s job; `postinstall` is a
        // whole command, so it hands the invocation over rather than
        // shelling out mid-run.
        if crate::ops::postinstall::needs_ruby_post_install(&formula) {
            return ctx.delegate(&format!(
                "`{}`'s post_install needs the Ruby formula DSL",
                formula.full_name()
            ));
        }
        crate::ops::postinstall::run_post_install(&ctx.cfg, &formula, &keg)?;
    }
    Ok(())
}

#[derive(Args, Debug)]
pub struct FetchArgs {
    #[arg(value_name = "formula|cask", required = true)]
    pub names: Vec<String>,
    // Homebrew: `conflicts "--formula", "--cask"`.
    #[arg(long, visible_alias = "formulae", conflicts_with = "cask")]
    pub formula: bool,
    #[arg(long, visible_alias = "casks")]
    pub cask: bool,
    #[arg(short = 'f', long)]
    pub force: bool,
    /// Also download the dependencies.
    #[arg(long)]
    pub deps: bool,
    /// Do not quarantine a cask's download.
    #[arg(long)]
    pub no_quarantine: bool,
    /// Quarantine a cask's download (the default).
    #[arg(long, conflicts_with = "no_quarantine")]
    pub quarantine: bool,
}

pub fn fetch(ctx: &Ctx, args: &FetchArgs) -> Result<()> {
    let index = ctx.index()?;
    let (formulae, casks) = partition(ctx, &args.names, kind_of(args.formula, args.cask), None)?;
    if !formulae.is_empty() {
        crate::ops::install::fetch_formulae(&ctx.cfg, index, &formulae, args.deps, args.force)?;
    }
    if !casks.is_empty() {
        let no_quarantine = if args.quarantine {
            false
        } else {
            args.no_quarantine
                || crate::cask::config::bool_flag(&ctx.cfg.cask_opts, "quarantine") == Some(false)
        };
        crate::cask::install::fetch_casks(&ctx.cfg, &casks, args.force, no_quarantine)?;
    }
    Ok(())
}

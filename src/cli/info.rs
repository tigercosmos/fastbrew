//! `brew info` for people: a port of `cmd/info/*.rb`, `cask/info.rb` and
//! `utils/info_display.rb`. `info --json` lives in [`super::query`].

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

use crate::api::index::Index;
use crate::bottle::BottleTab;
use crate::bottle::fetch as bottle_fetch;
use crate::bottle::relocate::compatible_locations;
use crate::cask;
use crate::cask::artifacts::ArtifactSpec;
use crate::config::Config;
use crate::deps::{self, DepOptions};
use crate::error::{Error, Result};
use crate::keg::{self, Keg};
use crate::model::{
    CaskEntry, CaskReceipt, Dependency, FormulaEntry, FormulaReceipt, Requirement, sym,
};
use crate::ops::{caveats, outdated as outdated_ops, plan};
use crate::output;
use crate::platform::MacOsVersion;
use crate::resolve::{self, Resolved};

use super::commands::InfoArgs;
use super::fmt::{self, Status, pretty_install_status};
use super::{Ctx, misc, query};

pub fn info(ctx: &Ctx, args: &InfoArgs) -> Result<()> {
    let index = ctx.index()?;
    if let Some(version) = &args.json {
        return query::info_json(ctx, args, version);
    }
    if args.installed {
        return print_installed(ctx, args);
    }
    if args.github {
        for name in &args.names {
            let formula = resolve::resolve_formula(&ctx.cfg, index, name)?;
            misc::open_url(&github_url(&ctx.cfg, &formula))?;
        }
        return Ok(());
    }
    if args.names.is_empty() {
        return print_statistics(ctx);
    }

    let kind = query::kind_of(args.formula, args.cask);
    let mut seen = BTreeSet::new();
    let mut first = true;
    for name in &args.names {
        let resolved = match resolve::resolve(&ctx.cfg, index, name, kind) {
            Ok(resolved) => resolved,
            // One unknown name does not keep the others from being shown.
            Err(error @ Error::Unavailable { .. }) => {
                separate(&mut first);
                output::flush();
                output::ofail(&error.to_string());
                continue;
            }
            Err(error) => return Err(error),
        };
        let qualified = name.contains('/');
        let text = match resolved {
            Resolved::Formula(formula) => {
                let installed = (!qualified)
                    .then(|| installed_from_other_tap(&ctx.cfg, index, &formula))
                    .flatten();
                let (formula, shadowed_by) = match installed {
                    Some(other) => (other, Some(tap_name(&formula.tap).to_string())),
                    None => (formula, None),
                };
                if !seen.insert(format!("{}/{}", tap_name(&formula.tap), formula.name)) {
                    continue;
                }
                if ctx.quiet {
                    formula_summary(ctx, index, &formula)
                } else {
                    formula_info(ctx, index, &formula, shadowed_by.as_deref())
                }
            }
            Resolved::Cask(cask) => {
                let installed = (!qualified)
                    .then(|| cask_from_other_tap(&ctx.cfg, index, &cask))
                    .flatten();
                let (cask, shadowed_by) = match installed {
                    Some(other) => (other, Some(cask.tap().to_string())),
                    None => (cask, None),
                };
                if !seen.insert(format!("cask {}/{}", cask.tap(), cask.token)) {
                    continue;
                }
                if ctx.quiet {
                    cask_summary(ctx, index, &cask)
                } else {
                    cask_info(ctx, index, &cask, shadowed_by.as_deref())
                }
            }
        };
        separate(&mut first);
        print!("{text}");
    }
    Ok(())
}

fn separate(first: &mut bool) {
    if !std::mem::replace(first, false) {
        println!();
    }
}

/// `brew info --installed`: a short inventory, or everything with `--verbose`.
fn print_installed(ctx: &Ctx, args: &InfoArgs) -> Result<()> {
    let index = ctx.index()?;
    let mut first = true;
    if !args.cask {
        for name in keg::installed_formula_names(&ctx.cfg) {
            let formula = match resolve::resolve_installed(&ctx.cfg, index, &name) {
                Ok(formula) => formula,
                // `Formula.installed` leaves out racks nothing provides.
                Err(Error::Unavailable { .. }) => continue,
                Err(error) => return Err(error),
            };
            separate(&mut first);
            if ctx.verbose {
                print!("{}", formula_info(ctx, index, &formula, None));
            } else {
                print!("{}", formula_summary(ctx, index, &formula));
            }
        }
    }
    if !args.formula {
        for token in deps::installed_cask_tokens(&ctx.cfg) {
            let cask = match resolve::resolve_cask(
                &ctx.cfg,
                index,
                &deps::installed_cask_reference(&ctx.cfg, &token),
            ) {
                Ok(cask) => cask,
                Err(Error::Unavailable { .. }) => continue,
                Err(error) => return Err(error),
            };
            separate(&mut first);
            if ctx.verbose {
                print!("{}", cask_info(ctx, index, &cask, None));
            } else {
                print!("{}", cask_summary(ctx, index, &cask));
            }
        }
    }
    Ok(())
}

/// `brew info` with no arguments: rack count and Cellar size.
fn print_statistics(ctx: &Ctx) -> Result<()> {
    if !ctx.cfg.cellar.exists() {
        return Ok(());
    }
    let racks = keg::installed_formula_names(&ctx.cfg).len();
    let (files, bytes) = keg::disk_usage(&ctx.cfg.cellar);
    println!(
        "{}, {}",
        output::plural(racks as u64, "keg"),
        fmt::abv(files, bytes)
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Where a package comes from
// ---------------------------------------------------------------------------

fn tap_name(tap: &str) -> &str {
    if resolve::is_core_tap(tap) {
        "homebrew/core"
    } else {
        tap
    }
}

/// `Info#github_remote_path`: a GitHub remote becomes a `blob/HEAD` URL,
/// anything else is joined as-is.
fn github_remote_path(remote: &str, path: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"^(?:https?://|git(?:@|://))github\.com[:/](.+)/(.+?)(?:\.git)?$")
            .expect("static regex")
    });
    match re.captures(remote) {
        Some(c) => format!("https://github.com/{}/{}/blob/HEAD/{path}", &c[1], &c[2]),
        None => format!("{remote}/{path}"),
    }
}

/// `Info#github_info`: the formula file on its tap's remote.
fn github_url(cfg: &Config, formula: &FormulaEntry) -> String {
    let remote = match crate::tap::Tap::parse(tap_name(&formula.tap)) {
        Some(t) => t.remote(cfg).unwrap_or_else(|| t.default_remote()),
        None => "https://github.com/Homebrew/homebrew-core".to_string(),
    };
    github_remote_path(&remote, &formula.ruby_path())
}

/// `Cask::Info.repo_url`.
fn cask_url(cfg: &Config, cask: &CaskEntry) -> Option<String> {
    let tap = crate::tap::Tap::parse(cask.tap())?;
    let default = tap.default_remote();
    match tap.remote(cfg) {
        Some(remote) if remote.trim_end_matches(".git") != default => Some(remote),
        _ => Some(format!(
            "{default}/blob/HEAD/{}",
            cask.ruby_source_path.as_deref()?
        )),
    }
}

/// `Tab#other_tap_name` for a formula: the qualified name of what is really
/// installed when a keg of this name came from another tap.
///
/// A receipt can name a tap that no longer provides the formula; the keg then
/// belongs to homebrew/core's formula, if there is one.
fn other_tap_name(
    cfg: &Config,
    index: &Index,
    formula: &FormulaEntry,
    receipt: &FormulaReceipt,
    keg_name: &str,
) -> Option<String> {
    let installed = receipt.tap()?;
    let own = tap_name(&formula.tap);
    if installed == own {
        return None;
    }
    let provided = |tap: &str| {
        if resolve::is_core_tap(tap) {
            index.formula(keg_name)
        } else {
            resolve::resolve_formula(cfg, index, &format!("{tap}/{keg_name}")).ok()
        }
    };
    let owner = provided(installed).or_else(|| provided("homebrew/core"))?;
    (owner.name != formula.name || tap_name(&owner.tap) != own)
        .then(|| format!("{installed}/{keg_name}"))
}

/// `Info#installed_resolution`: the formula the installed keg came from, when
/// that is a formula of the same name in another tap.
fn installed_from_other_tap(
    cfg: &Config,
    index: &Index,
    formula: &FormulaEntry,
) -> Option<FormulaEntry> {
    let keg = keg::latest_keg(cfg, &formula.name)?;
    let name = other_tap_name(cfg, index, formula, &keg.receipt().ok()?, &keg.name)?;
    resolve::resolve_formula(cfg, index, &name).ok()
}

fn cask_receipt(cfg: &Config, token: &str) -> Option<CaskReceipt> {
    CaskReceipt::read(&cask::installed_cask(cfg, token)?.receipt_path()).ok()
}

/// `Cask#installed_name_from_other_tap`, resolved.
fn cask_from_other_tap(cfg: &Config, index: &Index, cask: &CaskEntry) -> Option<CaskEntry> {
    let tap = cask_receipt(cfg, &cask.token)?.source.tap?;
    if tap == cask.tap() {
        return None;
    }
    resolve::resolve_cask(cfg, index, &format!("{tap}/{}", cask.token)).ok()
}

// ---------------------------------------------------------------------------
// Shared layout (`Utils::InfoDisplay`)
// ---------------------------------------------------------------------------

/// `Utils::InfoDisplay::Title` plus the package fields `package_title` reads.
#[derive(Debug, Default)]
struct Title {
    name: String,
    display_names: Vec<String>,
    /// The version text, `stable ` prefix included for a formula.
    version: Option<String>,
    /// Shown before an arrow when the package is outdated.
    installed_version: Option<String>,
    installed: bool,
    bottled: bool,
    head: bool,
    keg_only: bool,
    auto_updates: bool,
    deprecated: bool,
    disabled: bool,
    incompatible: bool,
    package_type: &'static str,
}

impl Title {
    fn render(&self) -> String {
        let name = pretty_install_status(
            &self.name,
            Status {
                installed: self.installed,
                outdated: self.installed_version.is_some(),
                deprecated: self.deprecated,
                disabled: self.disabled,
                incompatible: self.incompatible,
                cannot_install: self.disabled || self.incompatible,
                bold: true,
                ..Status::default()
            },
        );
        let mut heading = output::format_oh1(&name);
        if !self.display_names.is_empty() {
            heading.push_str(&format!(" ({})", self.display_names.join(", ")));
        }
        let mut versions = Vec::new();
        if let Some(version) = &self.version {
            let bottled = if self.bottled { " (bottled)" } else { "" };
            versions.push(format!("{version}{bottled}"));
        }
        if self.head {
            versions.push("HEAD".to_string());
        }
        if let (Some(installed), Some(first)) = (&self.installed_version, versions.first_mut()) {
            *first = format!("{installed} → {first}");
        }
        heading.push_str(&format!(": {}", versions.join(", ")));
        if self.auto_updates {
            heading.push_str(" (auto updates)");
        }
        heading.push_str(&format!(" ({})", self.package_type));
        if self.keg_only {
            heading.push_str(" [keg-only]");
        }
        heading
    }
}

/// `Utils::InfoDisplay::InstalledVersion`.
#[derive(Debug, Default)]
struct InstalledVersion {
    /// The name as printed, with its status mark and colors.
    name: String,
    /// Its width without them.
    name_width: usize,
    version: String,
    size: String,
    linked: bool,
    details: Vec<String>,
    warning: Option<String>,
}

fn section(title: &str, lines: &[String]) -> String {
    let mut out = format!("{}\n", output::format_ohai(title));
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// `Utils::InfoDisplay.installed_versions_section`.
fn installed_versions_section(rows: &[InstalledVersion], title: &str, details: bool) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let width = |s: &str| s.chars().count();
    let pad = |s: &str, own: usize, to: usize| format!("{s}{}", " ".repeat(to.saturating_sub(own)));
    let widest = |of: &dyn Fn(&InstalledVersion) -> usize| rows.iter().map(of).max().unwrap_or(0);
    let names = widest(&|r| r.name_width);
    let versions = widest(&|r| width(&r.version));
    let sizes = widest(&|r| width(&r.size));

    let mut lines = Vec::new();
    for row in rows {
        let mut line = format!(
            "{} {}",
            pad(&row.name, row.name_width, names),
            pad(&row.version, width(&row.version), versions)
        );
        if row.linked {
            line.push_str(&format!(
                " {} [Linked]",
                pad(&row.size, width(&row.size), sizes)
            ));
        } else if !row.size.is_empty() {
            line.push_str(&format!(" {}", row.size));
        }
        lines.push(line);
        lines.extend(row.warning.iter().map(|warning| format!("  {warning}")));
        if details {
            lines.extend(row.details.iter().map(|detail| format!("  {detail}")));
        }
    }
    section(title, &lines)
}

fn installation_status(installed_on_request: bool) -> String {
    if installed_on_request {
        "Installed (on request)".to_string()
    } else {
        "Installed (as dependency)".to_string()
    }
}

/// `Utils::InfoDisplay.recursive_runtime_line`.
fn recursive_runtime_line(installed: usize, total: usize, mark_uninstalled: bool) -> String {
    let check = output::green("✔");
    let status = if installed == total {
        format!("all installed {check}")
    } else {
        let missing = if mark_uninstalled {
            format!("missing {}", output::red("✘"))
        } else {
            "not installed".to_string()
        };
        format!(
            "{installed} installed {check}, {} {missing}",
            total - installed
        )
    };
    format!("Recursive Runtime ({total}): {status}")
}

fn conflict_lines(installed: &[String], all: &[String]) -> Vec<String> {
    if !installed.is_empty() {
        vec![format!(
            "{}\n  {}",
            output::yellow("Conflicts with installed:"),
            installed.join("\n  ")
        )]
    } else if !all.is_empty() {
        vec![format!("Conflicts with:\n  {}", all.join("\n  "))]
    } else {
        vec![]
    }
}

fn shadow_warning(name: &str, shadowed_by: Option<&str>) -> Option<String> {
    shadowed_by.map(|tap| output::format_warning(&format!("`{name}` shadows `{tap}/{name}`.")))
}

/// `DeprecateDisable.message`, chomped and with its first letter upcased.
fn sentence_case(message: &str) -> String {
    let message = message.strip_suffix('\n').unwrap_or(message);
    let mut chars = message.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn pinned_line(version: Option<String>, record: &Path) -> Option<String> {
    let mut line = format!("Pinned: {}", version?);
    let time = std::fs::symlink_metadata(record)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    if let Some(time) = time {
        line.push_str(&format!(" on {}", fmt::local_time(time.as_secs())));
    }
    Some(line)
}

/// `Utils::InfoDisplay.binaries_section`.
fn binaries_section(mut binaries: Vec<String>, additional: Option<String>) -> String {
    binaries.sort();
    binaries.dedup();
    let mut out = format!("{}\n", output::format_ohai("Binaries"));
    if !binaries.is_empty() {
        out.push_str(&output::columns_text(&binaries));
        if additional.is_some() {
            out.push('\n');
        }
    }
    out.push_str(&additional.unwrap_or_default());
    out
}

/// `Info#info_formula_summary`'s and its cask twin's shared shape.
fn summary(
    name: &str,
    description: Option<String>,
    kind: &str,
    source: &str,
    installed: Option<(String, bool)>,
) -> String {
    let mut title = if installed.is_some() {
        fmt::pretty_installed(name)
    } else {
        name.to_string()
    };
    if let Some(description) = description.filter(|d| !d.is_empty()) {
        title.push_str(&format!(": {description}"));
    }
    let status = match installed {
        Some((version, on_request)) => {
            let reason = if on_request {
                "on request"
            } else {
                "dependency"
            };
            format!("Installed: {version} ({reason})")
        }
        None => "Not installed".to_string(),
    };
    format!(
        "{}\n{kind} from {source}\n{status}\n",
        output::format_oh1(&title)
    )
}

// ---------------------------------------------------------------------------
// Formulae
// ---------------------------------------------------------------------------

/// A keg with the receipt every part of the display reads.
struct InstalledKeg {
    keg: Keg,
    receipt: FormulaReceipt,
}

impl InstalledKeg {
    fn scheme(&self) -> u32 {
        self.receipt
            .source
            .versions
            .as_ref()
            .map_or(0, |v| v.version_scheme)
    }

    /// `Keg#scheme_and_version`.
    fn cmp_version(&self, other: &InstalledKeg) -> std::cmp::Ordering {
        self.scheme()
            .cmp(&other.scheme())
            .then_with(|| self.keg.version.cmp(&other.keg.version))
    }
}

/// `Formula#installed_kegs(from_tap: true)` in `Info#ordered_kegs`' order:
/// `HEAD` kegs first, then the others from oldest to newest.
fn installed_kegs(cfg: &Config, index: &Index, formula: &FormulaEntry) -> Vec<InstalledKeg> {
    let mut kegs: Vec<InstalledKeg> = keg::installed_kegs(cfg, &formula.name)
        .into_iter()
        .map(|keg| InstalledKeg {
            receipt: keg.receipt().unwrap_or_default(),
            keg,
        })
        .filter(|k| other_tap_name(cfg, index, formula, &k.receipt, &k.keg.name).is_none())
        .collect();
    kegs.sort_by(|a, b| {
        let head = |k: &InstalledKeg| k.keg.version.is_head();
        head(b).cmp(&head(a)).then_with(|| {
            if head(a) {
                b.receipt.time.cmp(&a.receipt.time)
            } else {
                a.cmp_version(b)
            }
        })
    });
    kegs
}

fn newest(kegs: &[InstalledKeg]) -> Option<&InstalledKeg> {
    kegs.iter().max_by(|a, b| a.cmp_version(b))
}

fn is_outdated(cfg: &Config, formula: &FormulaEntry) -> bool {
    !outdated_ops::outdated_kegs_for(cfg, formula).is_empty()
}

/// `stable.bottled? && formula.pour_bottle?`.
fn is_bottled(cfg: &Config, formula: &FormulaEntry) -> bool {
    has_usable_bottle(cfg, formula) && plan::pour_bottle_unsatisfied_reason(cfg, formula).is_none()
}

/// `SoftwareSpec#bottled?`: there is a bottle and this prefix can take it.
fn has_usable_bottle(cfg: &Config, formula: &FormulaEntry) -> bool {
    formula.has_bottle()
        && compatible_locations(cfg, &formula.bottle_cellar_kind(), &BottleTab::default())
}

fn formula_summary(ctx: &Ctx, index: &Index, formula: &FormulaEntry) -> String {
    let cfg = &ctx.cfg;
    let mut kegs = installed_kegs(cfg, index, formula);
    kegs.sort_by(InstalledKeg::cmp_version);
    let installed = kegs.last().map(|last| {
        let versions: Vec<String> = kegs.iter().map(|k| k.keg.version.to_string()).collect();
        (versions.join(", "), last.receipt.installed_on_request)
    });
    let source = if installed.is_some() {
        tap_name(&formula.tap).to_string()
    } else {
        github_url(cfg, formula)
    };
    summary(
        &formula.full_name(),
        formula.desc.clone(),
        "Formula",
        &source,
        installed,
    )
}

/// `Info#info_formula`.
fn formula_info(
    ctx: &Ctx,
    index: &Index,
    formula: &FormulaEntry,
    shadowed_by: Option<&str>,
) -> String {
    let cfg = &ctx.cfg;
    let tty = output::stdout_is_tty();
    let shadowing = installed_from_other_tap(cfg, index, formula);
    let kegs = installed_kegs(cfg, index, formula);
    let installed = !kegs.is_empty();
    let outdated = installed && is_outdated(cfg, formula);
    let lifecycle = formula.deprecate_disable();
    let disabled = lifecycle.as_ref().is_some_and(|s| s.disabled);

    let title = Title {
        name: if shadowing.is_some() {
            format!("{}/{}", tap_name(&formula.tap), formula.name)
        } else {
            formula.full_name()
        },
        // The spec's own version, without the revision an installed keg's
        // `PkgVersion` carries; the two are only comparable when outdated.
        version: formula.stable_version.as_ref().map(|version| {
            if outdated {
                format!("stable {}", formula.pkg_version())
            } else {
                format!("stable {version}")
            }
        }),
        installed_version: outdated
            .then(|| {
                keg_at(&cfg.linked_record(&formula.name))
                    .or_else(|| newest(&kegs).map(|k| k.keg.version.to_string()))
            })
            .flatten(),
        installed,
        bottled: is_bottled(cfg, formula),
        head: !formula.head_url_args.is_empty(),
        keg_only: formula.is_keg_only(),
        deprecated: lifecycle.is_some() && !disabled,
        disabled,
        incompatible: formula.incompatible,
        package_type: "Formula",
        ..Title::default()
    };

    let mut lines = vec![title.render()];
    lines.extend(shadow_warning(&formula.name, shadowed_by));
    lines.extend(formula.desc.clone());
    lines.extend(formula.homepage.as_deref().map(output::format_url));
    lines.extend(plan::deprecate_disable_message(formula).map(|m| sentence_case(&m)));
    if !formula.aliases.is_empty() {
        lines.push(format!("Aliases: {}", formula.aliases.join(", ")));
    }
    if !formula.oldnames.is_empty() {
        lines.push(format!("Old Names: {}", formula.oldnames.join(", ")));
    }
    let (installed_conflicts, conflicts) = formula_conflicts(cfg, index, formula);
    lines.extend(conflict_lines(&installed_conflicts, &conflicts));

    let manifest = (!installed)
        .then(|| bottle_manifest(ctx, formula))
        .flatten();
    if installed {
        // `Tab.for_formula`: the opt keg's receipt, else the newest one's.
        let on_request = keg::default_keg(cfg, &formula.name)
            .and_then(|k| k.receipt().ok())
            .is_some_and(|r| r.installed_on_request);
        lines.push(installation_status(on_request));
    } else {
        lines.push("Not installed".to_string());
        if let Some(manifest) = &manifest {
            for (label, size) in [
                ("Bottle Size", manifest.bottle_size),
                ("Installed Size", manifest.installed_size),
            ] {
                lines.extend(size.map(|s| format!("{label}: {}", keg::disk_usage_readable(s))));
            }
        }
    }
    if !tap_name(&formula.tap).starts_with("homebrew/") {
        lines.push(format!("Tap: {}", formula.tap));
    }
    lines.push(format!(
        "From: {}",
        output::format_url(&github_url(cfg, formula))
    ));
    lines.extend(formula.license_string().map(|l| format!("License: {l}")));
    let from_source = !installed && !disabled && !formula.incompatible && !is_bottled(cfg, formula);
    if tty {
        if installed && keg::installed::is_pinned(cfg, formula) {
            lines.extend(pinned_line(
                keg::installed::pinned_version(cfg, formula).map(|v| v.to_string()),
                &keg::installed::pin_record(cfg, formula),
            ));
        } else if from_source {
            lines.push("Installs from source: yes".to_string());
        }
    }

    let mut out = lines.join("\n");
    out.push('\n');
    let rows = installed_rows(ctx, index, shadowing.as_ref().unwrap_or(formula));
    let heading = if ctx.verbose {
        "Installed Kegs and Versions"
    } else {
        "Installed Versions"
    };
    out.push_str(&installed_versions_section(&rows, heading, ctx.verbose));
    out.push_str(&formula_dependencies(
        ctx,
        index,
        formula,
        &kegs,
        outdated,
        from_source,
    ));
    out.push_str(&formula_requirements(formula));
    if !formula.head_url_args.is_empty() {
        out.push_str(&section(
            "Options",
            &["--HEAD\n\tInstall HEAD version".into()],
        ));
    }
    if ctx.verbose {
        let binaries = match kegs.iter().find(|k| k.keg.is_linked(cfg)).or(kegs.last()) {
            Some(k) => keg_binaries(&k.keg),
            None => manifest
                .and_then(|m| m.path_exec_files)
                .unwrap_or_default()
                .iter()
                .map(|path| path.rsplit('/').next().unwrap_or(path).to_string())
                .collect(),
        };
        if !binaries.is_empty() {
            let shadowed = caveats::shadowed_path_executables(cfg, formula);
            let own = binaries
                .into_iter()
                .filter(|name| !shadowed.iter().any(|(other, _)| other == name))
                .collect();
            let warning = caveats::shadowed_path_text(cfg, formula);
            out.push_str(&binaries_section(own, warning));
        }
    }
    if let Some(text) = caveats::caveats_text(cfg, formula, !ctx.verbose) {
        out.push_str(&section("Caveats", &[]));
        out.push_str(&text);
        if !text.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// The version directory a prefix record points at.
fn keg_at(record: &Path) -> Option<String> {
    let target = std::fs::canonicalize(record).ok()?;
    Some(target.file_name()?.to_str()?.to_string())
}

/// The bottle's manifest: downloaded with `--verbose`, otherwise only read
/// when an earlier command has left it in the cache.
fn bottle_manifest(ctx: &Ctx, formula: &FormulaEntry) -> Option<bottle_fetch::ManifestInfo> {
    if !has_usable_bottle(&ctx.cfg, formula) {
        return None;
    }
    let bottle = plan::bottle_for(&ctx.cfg, formula)?;
    if ctx.verbose {
        bottle_fetch::fetch_manifest(&ctx.cfg, &bottle, true).ok()
    } else {
        bottle_fetch::cached_manifest(&ctx.cfg, &bottle)
    }
}

/// `Info#formula_binaries` for an installed keg.
fn keg_binaries(keg: &Keg) -> Vec<String> {
    use std::os::unix::fs::PermissionsExt;
    ["bin", "sbin"]
        .iter()
        .filter_map(|dir| std::fs::read_dir(keg.path.join(dir)).ok())
        .flat_map(|entries| entries.flatten())
        .filter(|entry| {
            std::fs::metadata(entry.path())
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .collect()
}

/// `Info#formula_conflicts`: the installed ones, then all of them.
fn formula_conflicts(
    cfg: &Config,
    index: &Index,
    formula: &FormulaEntry,
) -> (Vec<String>, Vec<String>) {
    let mut installed = Vec::new();
    let mut all = Vec::new();
    for (name, reason) in formula.conflicts_with() {
        let resolved = resolve::resolve_formula(cfg, index, &name).ok();
        let full_name = resolved.as_ref().map(FormulaEntry::full_name);
        if full_name.as_deref() == Some(&formula.full_name()) {
            continue;
        }
        let mut line = full_name.unwrap_or(name);
        if let Some(reason) = reason {
            line.push_str(&format!(" (because {reason})"));
        }
        if resolved.is_some_and(|f| !keg::installed_kegs(cfg, &f.name).is_empty()) {
            installed.push(line.clone());
        }
        all.push(line);
    }
    installed.sort();
    all.sort();
    (installed, all)
}

/// `Info#installed_section_rows`: this formula's kegs and those of its other
/// versions, the newest formula first. Without `--verbose` a formula shows its
/// newest keg and whichever one is linked.
fn installed_rows(ctx: &Ctx, index: &Index, formula: &FormulaEntry) -> Vec<InstalledVersion> {
    let cfg = &ctx.cfg;
    let mut related = vec![formula.clone()];
    for name in formula
        .unversioned_name()
        .iter()
        .chain(&formula.versioned_formulae)
    {
        // Only an installed sibling is worth resolving.
        if keg::installed_kegs(cfg, name).is_empty() {
            continue;
        }
        let reference = if resolve::is_core_tap(&formula.tap) {
            name.clone()
        } else {
            format!("{}/{name}", formula.tap)
        };
        if let Ok(other) = resolve::resolve_formula(cfg, index, &reference)
            && !related.iter().any(|f| f.full_name() == other.full_name())
        {
            related.push(other);
        }
    }
    let mut installed: Vec<(FormulaEntry, Vec<InstalledKeg>)> = related
        .into_iter()
        .map(|f| {
            let kegs = installed_kegs(cfg, index, &f);
            (f, kegs)
        })
        .filter(|(_, kegs)| !kegs.is_empty())
        .collect();
    installed.sort_by(|a, b| match (newest(&a.1), newest(&b.1)) {
        (Some(a), Some(b)) => b.cmp_version(a),
        _ => std::cmp::Ordering::Equal,
    });

    let mut rows = Vec::new();
    for (other, kegs) in &installed {
        let outdated = is_outdated(cfg, other);
        let name = other.full_name();
        // `newest_first`: `HEAD` kegs stay in front.
        let heads = kegs.iter().take_while(|k| k.keg.version.is_head()).count();
        let ordered = kegs[..heads].iter().chain(kegs[heads..].iter().rev());
        for (i, k) in ordered.enumerate() {
            let linked = k.keg.is_linked(cfg);
            if !ctx.verbose && i > 0 && !linked {
                continue;
            }
            let mut version = k.keg.version.to_string();
            let latest = other.pkg_version();
            if i == 0 && outdated && latest != version {
                version = format!("{version} → {latest}");
            }
            let (files, bytes) = k.keg.disk_usage();
            let status = Status {
                installed: true,
                outdated,
                bold: true,
                ..Status::default()
            };
            rows.push(InstalledVersion {
                name_width: fmt::status_width(&name, status),
                name: pretty_install_status(&name, status),
                version,
                size: format!("({})", fmt::abv(files, bytes)),
                linked,
                details: vec![
                    format!("Cellar: {}", k.keg.path.display()),
                    fmt::tab_line(&k.receipt),
                ],
                warning: None,
            });
        }
    }
    rows
}

/// `Info#print_formula_dependencies`.
///
/// DIFFERENCE: Homebrew also names libraries an installed keg links to that
/// are gone (`Missing libraries`), from its linkage cache; fastbrew has no
/// linkage checker.
fn formula_dependencies(
    ctx: &Ctx,
    index: &Index,
    formula: &FormulaEntry,
    kegs: &[InstalledKeg],
    outdated: bool,
    from_source: bool,
) -> String {
    let cfg = &ctx.cfg;
    let installed = !kegs.is_empty();
    let is_installed = |name: &str| !keg::installed_kegs(cfg, deps::short_name(name)).is_empty();
    let receipt_deps: Option<Vec<String>> = kegs
        .last()
        .and_then(|k| k.receipt.runtime_dependencies.as_ref())
        .map(|deps| deps.iter().map(|d| d.full_name.clone()).collect());
    let runtime = if outdated {
        deps::recursive_dependency_references(cfg, index, formula, DepOptions::default())
    } else {
        receipt_deps.clone().unwrap_or_default()
    };

    let mut declared: Vec<Dependency> = Vec::new();
    let from_macos = formula.uses_from_macos().into_iter().filter(|u| {
        let since = u.since.as_deref().and_then(MacOsVersion::major_for_symbol);
        deps::uses_from_macos_is_dependency(since.unwrap_or(0))
    });
    for dep in formula
        .dependencies()
        .into_iter()
        .chain(from_macos.map(|u| u.dep))
    {
        if !declared.contains(&dep) {
            declared.push(dep);
        }
    }

    let built_from_source = kegs.iter().any(|k| !k.receipt.poured_from_bottle);
    let mut lines = Vec::new();
    type Pick = fn(&Dependency) -> bool;
    let kinds: [(&str, Pick); 4] = [
        ("Build", Dependency::is_build),
        ("Required", |d| {
            !d.is_build() && !d.is_test() && !d.is_optional() && !d.is_recommended()
        }),
        ("Recommended", Dependency::is_recommended),
        ("Optional", Dependency::is_optional),
    ];
    for (kind, pick) in kinds {
        if kind == "Build" && !built_from_source && !from_source {
            continue;
        }
        let selected: Vec<&Dependency> = declared.iter().filter(|d| pick(d)).collect();
        if selected.is_empty() {
            continue;
        }
        let rendered: Vec<String> = selected
            .iter()
            .map(|dep| {
                let recorded = receipt_deps
                    .as_ref()
                    .filter(|_| installed && kind == "Required")
                    .map(|deps| {
                        deps.iter()
                            .any(|d| *d == dep.name || deps::short_name(d) == dep.name)
                    });
                let has = is_installed(&dep.name);
                let status = Status {
                    installed: has,
                    outdated: has
                        && resolve::resolve_dependency(cfg, index, &dep.name, formula)
                            .is_ok_and(|f| is_outdated(cfg, &f)),
                    // An outdated keg only misses what it was built against.
                    mark_uninstalled: match recorded {
                        Some(recorded) if outdated => recorded,
                        _ => installed && matches!(kind, "Build" | "Required"),
                    },
                    bold: true,
                    ..Status::default()
                };
                pretty_install_status(&dep.name, status)
            })
            .collect();
        lines.push(format!(
            "{kind} ({}): {}",
            selected.len(),
            rendered.join(", ")
        ));
    }
    if !runtime.is_empty() {
        let count = runtime.iter().filter(|name| is_installed(name)).count();
        lines.push(recursive_runtime_line(count, runtime.len(), !outdated));
    }
    if output::stdout_is_tty() && installed {
        for (kind, build) in [("Dependents", false), ("Build dependents", true)] {
            let names = installed_dependents(cfg, index, formula, build);
            if names.is_empty() {
                continue;
            }
            lines.push(if ctx.verbose {
                format!("{kind} ({}): {}", names.len(), names.join(", "))
            } else {
                format!("{kind}: {}", names.len())
            });
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        section("Dependencies", &lines)
    }
}

/// `Utils::InfoDisplay.requirements_section`.
fn formula_requirements(formula: &FormulaEntry) -> String {
    let requirements = formula.requirements();
    if requirements.is_empty() {
        return String::new();
    }
    type Pick = fn(&Requirement) -> bool;
    let kinds: [(&str, Pick); 4] = [
        ("Build", Requirement::is_build),
        ("Required", Requirement::is_required),
        ("Recommended", Requirement::is_recommended),
        ("Optional", Requirement::is_optional),
    ];
    let mut lines = Vec::new();
    for (kind, pick) in kinds {
        let rendered: Vec<String> = requirements
            .iter()
            .filter(|requirement| pick(requirement))
            .map(|requirement| {
                let status = Status {
                    installed: requirement.is_satisfied(),
                    mark_uninstalled: true,
                    bold: true,
                    ..Status::default()
                };
                pretty_install_status(&requirement.display(), status)
            })
            .collect();
        if !rendered.is_empty() {
            lines.push(format!("{kind}: {}", rendered.join(", ")));
        }
    }
    section("Requirements", &lines)
}

/// `Info.installed_dependent_names`: installed formulae whose receipts list
/// this one, or with `build` the ones built from source that needed it.
fn installed_dependents(
    cfg: &Config,
    index: &Index,
    formula: &FormulaEntry,
    build: bool,
) -> Vec<String> {
    let mut names: Vec<&str> = vec![&formula.name];
    names.extend(formula.oldnames.iter().map(String::as_str));
    names.extend(formula.aliases.iter().map(String::as_str));
    keg::installed_formula_names(cfg)
        .into_iter()
        .filter(|rack| {
            let Some(receipt) = keg::default_keg(cfg, rack).and_then(|k| k.receipt().ok()) else {
                return false;
            };
            if build && receipt.poured_from_bottle {
                return false;
            }
            let dependencies: Vec<String> = match (&receipt.runtime_dependencies, build) {
                (Some(deps), false) => deps.iter().map(|d| d.full_name.clone()).collect(),
                _ => match resolve::resolve_installed(cfg, index, rack) {
                    Ok(f) if build => f
                        .dependencies()
                        .into_iter()
                        .filter(Dependency::is_build)
                        .map(|d| d.name)
                        .collect(),
                    Ok(f) => {
                        deps::recursive_dependency_references(cfg, index, &f, DepOptions::default())
                    }
                    Err(_) => return false,
                },
            };
            dependencies
                .iter()
                .any(|d| names.contains(&deps::short_name(d)))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Casks
// ---------------------------------------------------------------------------

/// `Cask#outdated?`.
fn is_cask_outdated(cfg: &Config, cask: &CaskEntry) -> bool {
    cask::installed_cask(cfg, &cask.token).is_some_and(|installed| {
        cask::install::is_outdated(cfg, cask, &installed, cask::install::Greedy::default())
    })
}

fn cask_summary(ctx: &Ctx, index: &Index, cask: &CaskEntry) -> String {
    let cfg = &ctx.cfg;
    let installed = cask::installed_cask(cfg, &cask.token)
        .filter(|_| cask_from_other_tap(cfg, index, cask).is_none())
        .map(|installed| {
            let on_request = cask_receipt(cfg, &cask.token).is_some_and(|r| r.installed_on_request);
            (installed.version, on_request)
        });
    let description = cask.desc.as_ref().map(|desc| {
        if cask.names.is_empty() {
            desc.clone()
        } else {
            format!("({}) {desc}", cask.names.join(", "))
        }
    });
    let source = if installed.is_some() {
        cask.tap().to_string()
    } else {
        cask_url(cfg, cask).unwrap_or_default()
    };
    summary(&cask.full_token(), description, "Cask", &source, installed)
}

/// `Cask::Info.get_info`.
fn cask_info(ctx: &Ctx, index: &Index, cask: &CaskEntry, shadowed_by: Option<&str>) -> String {
    let cfg = &ctx.cfg;
    let shadowed = cask_from_other_tap(cfg, index, cask).is_some();
    let installed = cask::installed_cask(cfg, &cask.token).filter(|_| !shadowed);
    let outdated = installed.is_some() && is_cask_outdated(cfg, cask);
    let message = cask::install::deprecate_disable_message(cask);
    let disabled = message
        .as_deref()
        .is_some_and(|m| m.starts_with("disabled"));

    let title = Title {
        name: if shadowed {
            format!("{}/{}", cask.tap(), cask.token)
        } else {
            cask.full_token()
        },
        display_names: cask.names.clone(),
        version: Some(cask.version.clone().unwrap_or_default()),
        installed_version: installed
            .as_ref()
            .filter(|_| outdated)
            .map(|i| i.version.clone()),
        installed: installed.is_some(),
        auto_updates: cask.auto_updates,
        deprecated: message.is_some() && !disabled,
        disabled,
        incompatible: cask.incompatible,
        package_type: "Cask",
        ..Title::default()
    };
    let mut lines = vec![title.render()];
    lines.extend(shadow_warning(&cask.token, shadowed_by));
    lines.extend(cask.desc.clone());
    lines.extend(cask.homepage.as_deref().map(output::format_url));
    lines.extend(message.map(|m| sentence_case(&m)));
    let mut conflicts = cask.conflicting_casks();
    conflicts.sort();
    let installed_conflicts: Vec<String> = conflicts
        .iter()
        .filter(|token| cask::installed_cask(cfg, token).is_some())
        .cloned()
        .collect();
    lines.extend(conflict_lines(&installed_conflicts, &conflicts));
    lines.push(match &installed {
        Some(_) => installation_status(
            cask_receipt(cfg, &cask.token).is_some_and(|r| r.installed_on_request),
        ),
        None => "Not installed".to_string(),
    });
    if !cask.tap().starts_with("homebrew/") {
        lines.push(format!("Tap: {}", cask.tap()));
    }
    lines.extend(cask_url(cfg, cask).map(|url| format!("From: {}", output::format_url(&url))));
    if output::stdout_is_tty() && installed.is_some() {
        lines.extend(pinned_line(
            cask::pinned_version(cfg, &cask.token),
            &cask::pin_path(cfg, &cask.token),
        ));
    }

    let mut out = lines.join("\n");
    out.push('\n');
    out.push_str(&installed_versions_section(
        &installed_cask_rows(cfg, index, cask),
        "Installed Versions",
        ctx.verbose,
    ));
    out.push_str(&cask_dependencies(cfg, index, cask, installed.is_some()));

    // `Cask::Info`: macOS-only casks drop the "(or Linux)" of the requirement,
    // which is how fastbrew spells it to begin with.
    let requirements = cask::install::requirement_display_strings(cask);
    if !requirements.is_empty() {
        let rendered: Vec<String> = requirements
            .iter()
            .map(|(text, satisfied)| {
                pretty_install_status(
                    text,
                    Status {
                        installed: *satisfied,
                        mark_uninstalled: true,
                        bold: *satisfied,
                        ..Status::default()
                    },
                )
            })
            .collect();
        out.push_str(&section(
            "Requirements",
            &[format!("Required: {}", rendered.join(", "))],
        ));
    }
    if !cask.languages.is_empty() {
        out.push_str(&section("Languages", &[cask.languages.join(", ")]));
    }
    out.push_str(&cask_artifacts(cfg, cask));
    if ctx.verbose {
        let binaries = cask_binaries(cask);
        if !binaries.is_empty() {
            out.push_str(&binaries_section(binaries, None));
        }
    }
    let dirs = cask::config::CaskDirs::resolve(cfg, &[]);
    if let Some(text) = cask::install::caveats(cfg, &dirs, cask).filter(|t| !t.is_empty()) {
        out.push_str(&section("Caveats", &[text]));
    }
    out
}

/// `Cask::Info.installed_section_rows`: this cask and its other versions
/// (`firefox` and `firefox@beta`), by full name.
fn installed_cask_rows(cfg: &Config, index: &Index, cask: &CaskEntry) -> Vec<InstalledVersion> {
    let base = cask.token.split('@').next().unwrap_or(&cask.token);
    let related = |token: &str| {
        token
            .strip_prefix(base)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('@'))
    };
    let mut casks: Vec<(CaskEntry, cask::InstalledCask)> = cask::installed_casks(cfg)
        .into_iter()
        .filter(|installed| related(&installed.token))
        .filter_map(|installed| {
            let entry = if installed.token == cask.token {
                cask.clone()
            } else {
                let reference = deps::installed_cask_reference(cfg, &installed.token);
                resolve::resolve_cask(cfg, index, &reference).ok()?
            };
            cask_from_other_tap(cfg, index, &entry)
                .is_none()
                .then_some((entry, installed))
        })
        .collect();
    casks.sort_by_key(|(entry, _)| entry.full_token());

    casks
        .into_iter()
        .map(|(entry, installed)| {
            let staged = installed.staged_path();
            let exists = staged.exists();
            let mut details = Vec::new();
            if exists {
                details.push(format!("Caskroom: {}", staged.display()));
            }
            if let Ok(receipt) = CaskReceipt::read(&installed.receipt_path()) {
                details.push(fmt::cask_tab_line(&receipt));
            }
            let status = Status {
                installed: true,
                outdated: is_cask_outdated(cfg, &entry),
                bold: true,
                ..Status::default()
            };
            let latest = entry.version.clone().unwrap_or_default();
            let version = if status.outdated && latest != installed.version {
                format!("{} → {latest}", installed.version)
            } else {
                installed.version.clone()
            };
            let name = entry.full_token();
            InstalledVersion {
                name_width: fmt::status_width(&name, status),
                name: pretty_install_status(&name, status),
                version,
                size: if exists {
                    format!("({})", keg::disk_usage_readable(keg::disk_usage(&staged).1))
                } else {
                    String::new()
                },
                linked: false,
                details,
                warning: (!exists)
                    .then(|| format!("{} ({})", staged.display(), output::red("does not exist"))),
            }
        })
        .collect()
}

/// `Cask::Info.deps_info`.
fn cask_dependencies(cfg: &Config, index: &Index, cask: &CaskEntry, installed: bool) -> String {
    let has_formula = |name: &str| !keg::installed_kegs(cfg, deps::short_name(name)).is_empty();
    let has_cask = |token: &str| cask::caskroom_path(cfg, token).is_dir();
    let decorate = |name: &str, has: bool| {
        pretty_install_status(
            name,
            Status {
                installed: has,
                mark_uninstalled: installed,
                bold: has,
                ..Status::default()
            },
        )
    };
    let mut direct: Vec<String> = cask
        .formula_dependencies()
        .iter()
        .map(|name| decorate(name, has_formula(name)))
        .collect();
    direct.extend(
        cask.cask_dependencies()
            .iter()
            .map(|token| decorate(&format!("{token} (cask)"), has_cask(token))),
    );
    if direct.is_empty() {
        return String::new();
    }

    // `Utils::InfoDisplay.collect_cask_dependency_names`: an installed formula
    // brings along what its receipt lists.
    let mut formulae = BTreeSet::new();
    let mut casks = BTreeSet::new();
    let mut visited = BTreeSet::from([cask.token.clone()]);
    let mut queue = vec![cask.clone()];
    while let Some(next) = queue.pop() {
        for name in next.formula_dependencies() {
            if let Some(receipt) =
                keg::default_keg(cfg, deps::short_name(&name)).and_then(|k| k.receipt().ok())
            {
                let recorded = receipt.runtime_dependencies.unwrap_or_default();
                formulae.extend(recorded.into_iter().map(|d| d.full_name));
            }
            formulae.insert(name);
        }
        for token in next.cask_dependencies() {
            if visited.insert(token.clone()) {
                queue.extend(resolve::resolve_cask(cfg, index, &token).ok());
                casks.insert(token);
            }
        }
    }
    let mut lines = vec![format!(
        "Required ({}): {}",
        direct.len(),
        direct.join(", ")
    )];
    let total = formulae.len() + casks.len();
    if total > 0 {
        let count = formulae.iter().filter(|name| has_formula(name)).count()
            + casks.iter().filter(|token| has_cask(token)).count();
        lines.push(recursive_runtime_line(count, total, true));
    }
    section("Dependencies", &lines)
}

/// The `target:` a `Relocated` artifact is renamed to, exactly as written.
fn artifact_target(args: &[Value]) -> Option<&str> {
    args.iter()
        .filter_map(Value::as_object)
        .find_map(|m| m.get(":target").or_else(|| m.get("target")))
        .and_then(Value::as_str)
}

/// `Cask::Info.artifact_info`.
///
/// DIFFERENCE: artifacts of one kind keep the cask's order; Homebrew sorts
/// them with Ruby's unstable `sort`, which swaps a few of them around.
fn cask_artifacts(cfg: &Config, cask: &CaskEntry) -> String {
    let dirs = cask::config::CaskDirs::resolve(cfg, &[]);
    let mut groups: [(&str, Vec<String>); 5] =
        ["Apps", "Fonts", "Manpages", "Plugins", "Artifacts"].map(|name| (name, Vec::new()));
    for spec in cask::artifacts::artifact_specs(cfg, &dirs, cask) {
        let kind = spec.kind.as_str();
        // `DSL::ORDINARY_ARTIFACT_CLASSES` with an install phase; binaries, and
        // the wrappers derived from them, have a section of their own.
        if matches!(kind, "uninstall" | "zap" | "stage_only")
            || is_binary(kind)
            || kind.ends_with("flight")
            || kind.ends_with("_steps")
        {
            continue;
        }
        let summary = artifact_summary(&spec);
        let group = match kind {
            "app" | "app_image" | "appimage" => 0,
            "font" => 1,
            "manpage" => 2,
            "audio_unit_plugin" | "colorpicker" | "internet_plugin" | "qlplugin" | "vst_plugin"
            | "vst3_plugin" => 3,
            _ => 4,
        };
        groups[group].1.push(if group < 3 {
            summary
        } else {
            format!("{summary} ({})", cask::artifacts::english_name(kind))
        });
    }
    groups
        .iter()
        .filter(|(_, lines)| !lines.is_empty())
        .map(|(heading, lines)| section(heading, lines))
        .collect()
}

/// `CommandWrapper` is a subclass of `Binary`.
fn is_binary(kind: &str) -> bool {
    matches!(kind, "binary" | "command_wrapper")
}

/// `AbstractArtifact#summarize`.
fn artifact_summary(spec: &ArtifactSpec) -> String {
    let words: Vec<&str> = spec.args.iter().filter_map(Value::as_str).collect();
    let options = spec.args.iter().find_map(Value::as_object);
    let option = |key: &str| options.and_then(|map| map.get(key));
    let source = words.first().copied().unwrap_or_default();
    match spec.kind.as_str() {
        "installer" => option("manual")
            .or_else(|| {
                let script = option("script")?;
                script.get("executable").or(Some(script))
            })
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        "generate_completions_from_executable" => {
            let base_name = option("base_name")
                .and_then(Value::as_str)
                .unwrap_or_else(|| source.rsplit('/').next().unwrap_or(source));
            let shells: Vec<&str> = option("shells")
                .and_then(Value::as_array)
                .map(|shells| shells.iter().filter_map(Value::as_str).map(sym).collect())
                .unwrap_or_else(|| vec!["bash", "zsh", "fish"]);
            format!(
                "{} (base_name: {base_name}, shells: {})",
                words.join(" "),
                shells.join(", ")
            )
        }
        _ => match artifact_target(&spec.args) {
            Some(target) => format!("{source} -> {target}"),
            None => source.to_string(),
        },
    }
}

/// The names a cask's `binary` stanzas put on `PATH`.
fn cask_binaries(cask: &CaskEntry) -> Vec<String> {
    cask.artifacts()
        .into_iter()
        .filter(|artifact| is_binary(&artifact.kind))
        .filter_map(|artifact| {
            let args = cask::artifacts::spread(&artifact.args);
            let path = artifact_target(&args).or_else(|| args.first()?.as_str())?;
            Some(path.rsplit('/').next()?.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn github_urls() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(dir.path());
        let f = FormulaEntry {
            name: "hello".into(),
            tap: "homebrew/core".into(),
            ..Default::default()
        };
        assert_eq!(
            github_url(&cfg, &f),
            "https://github.com/Homebrew/homebrew-core/blob/HEAD/Formula/h/hello.rb"
        );
        let lib = FormulaEntry {
            name: "libpng".into(),
            tap: "homebrew/core".into(),
            ..Default::default()
        };
        assert_eq!(
            github_url(&cfg, &lib),
            "https://github.com/Homebrew/homebrew-core/blob/HEAD/Formula/lib/libpng.rb"
        );
        // A tap formula links to its own file in its own repository.
        let tapped = FormulaEntry {
            name: "bun".into(),
            tap: "oven-sh/bun".into(),
            ruby_source_path: Some("Formula/bun.rb".into()),
            ..Default::default()
        };
        assert_eq!(
            github_url(&cfg, &tapped),
            "https://github.com/oven-sh/homebrew-bun/blob/HEAD/Formula/bun.rb"
        );
    }

    #[test]
    fn non_github_remotes_are_joined() {
        assert_eq!(
            github_remote_path("https://example.com/x/homebrew-y", "Formula/foo.rb"),
            "https://example.com/x/homebrew-y/Formula/foo.rb"
        );
        assert_eq!(
            github_remote_path("git@github.com:user/homebrew-tap.git", "Formula/foo.rb"),
            "https://github.com/user/homebrew-tap/blob/HEAD/Formula/foo.rb"
        );
    }

    #[test]
    fn titles() {
        let mut title = Title {
            name: "jq".into(),
            version: Some("stable 1.8.2".into()),
            bottled: true,
            package_type: "Formula",
            ..Title::default()
        };
        assert_eq!(title.render(), "==> jq: stable 1.8.2 (bottled) (Formula)");
        title.head = true;
        title.keg_only = true;
        title.installed = true;
        title.installed_version = Some("1.8.1".into());
        assert_eq!(
            title.render(),
            "==> jq: 1.8.1 → stable 1.8.2 (bottled), HEAD (Formula) [keg-only]"
        );
        let cask = Title {
            name: "ghostty".into(),
            display_names: vec!["Ghostty".into()],
            version: Some("1.2.0".into()),
            auto_updates: true,
            package_type: "Cask",
            ..Title::default()
        };
        assert_eq!(
            cask.render(),
            "==> ghostty (Ghostty): 1.2.0 (auto updates) (Cask)"
        );
    }

    #[test]
    fn installed_versions_line_up() {
        let row = |name: &str, version: &str, size: &str, linked: bool| InstalledVersion {
            name: name.into(),
            name_width: name.len(),
            version: version.into(),
            size: size.into(),
            linked,
            details: vec!["Cellar: /c".into()],
            warning: None,
        };
        let rows = [
            row("node", "26.1.0 → 26.2.0", "(2,000 files, 90MB)", false),
            row("node@24", "24.9.0", "(9 files, 1KB)", true),
        ];
        assert_eq!(
            installed_versions_section(&rows, "Installed Versions", false),
            "==> Installed Versions\n\
             node    26.1.0 → 26.2.0 (2,000 files, 90MB)\n\
             node@24 24.9.0          (9 files, 1KB)      [Linked]\n"
        );
        assert!(installed_versions_section(&rows, "X", true).ends_with("[Linked]\n  Cellar: /c\n"));
        assert_eq!(installed_versions_section(&[], "X", true), "");
    }

    #[test]
    fn recursive_runtime_counts() {
        assert_eq!(
            recursive_runtime_line(2, 2, true),
            "Recursive Runtime (2): all installed ✔"
        );
        assert_eq!(
            recursive_runtime_line(1, 3, true),
            "Recursive Runtime (3): 1 installed ✔, 2 missing ✘"
        );
        assert_eq!(
            recursive_runtime_line(0, 1, false),
            "Recursive Runtime (1): 0 installed ✔, 1 not installed"
        );
    }

    #[test]
    fn cask_artifacts_are_grouped() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(dir.path());
        let cask: CaskEntry = serde_json::from_value(json!({
            "raw_artifacts": [
                [":binary", ["$APPDIR/X.app/Contents/MacOS/x", {":target": "xx"}]],
                [":pkg", ["X.pkg"]],
                [":app", ["X.app", {":target": "Y.app"}]],
                [":qlplugin", ["X.qlgenerator"]],
                [":installer", {":script": {":executable": "install.sh", ":sudo": true}}],
                [":command_wrapper", ["wrapped"]],
                [":generate_completions_from_executable", ["bin/x", "completion"], {":shells": [":bash", ":zsh"]}],
                [":zap", {":trash": ["~/x"]}]
            ]
        }))
        .unwrap();
        assert_eq!(
            cask_artifacts(&cfg, &cask),
            "==> Apps\nX.app -> Y.app\n\
             ==> Plugins\nX.qlgenerator (Quick Look Plugin)\n\
             ==> Artifacts\ninstall.sh (Installer)\nX.pkg (Pkg)\n\
             bin/x completion (base_name: x, shells: bash, zsh) (Generated Completion)\n"
        );
        assert_eq!(cask_binaries(&cask), vec!["xx", "wrapped"]);
    }

    #[test]
    fn deprecation_messages_start_a_sentence() {
        assert_eq!(
            sentence_case("deprecated because it is old.\nReplacement:\n  brew install x\n"),
            "Deprecated because it is old.\nReplacement:\n  brew install x"
        );
    }
}

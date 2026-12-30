//! Whether an app that updates itself is behind the cask (port of
//! `cask/cask/auto_updates.rb`, `cask/cask/outdated.rb` and
//! `bundle_version.rb`).
//!
//! The version recorded in the Caskroom says little about such an app, so the
//! versions in its `Info.plist` are compared instead.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::model::CaskEntry;
use crate::version::Version;

use super::InstalledCask;
use super::artifacts::{self, ArtifactSpec};
use super::config::CaskDirs;

/// `Homebrew::BundleVersion`: `CFBundleShortVersionString` and
/// `CFBundleVersion`, at least one of them present.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleVersion {
    pub short: Option<String>,
    pub long: Option<String>,
}

impl BundleVersion {
    fn new(short: Option<&str>, long: Option<&str>) -> Option<BundleVersion> {
        let present = |s: Option<&str>| s.filter(|s| !s.trim().is_empty()).map(str::to_string);
        let long = present(long);
        let mut short = present(short);
        // Some apps spell the build into the short version: `1.2 (345)`.
        if let (Some(s), Some(l)) = (&short, &long)
            && let Some(stripped) = s.strip_suffix(&format!("({l})"))
        {
            short = present(Some(stripped.trim_end()));
        }
        (short.is_some() || long.is_some()).then_some(BundleVersion { short, long })
    }

    /// The version of the app bundle at `app`.
    pub fn of_app(app: &Path) -> Option<BundleVersion> {
        let value = plist::Value::from_file(app.join("Contents/Info.plist")).ok()?;
        let dict = value.as_dictionary()?;
        let read = |key: &str| dict.get(key).and_then(plist::Value::as_string);
        BundleVersion::new(read("CFBundleShortVersionString"), read("CFBundleVersion"))
    }
}

/// `Cask#auto_updates_app?`.
pub fn is_auto_updates_app(cask: &CaskEntry) -> bool {
    cask.auto_updates
        && cask.version.as_deref().is_some_and(|v| !v.is_empty())
        && !cask.is_latest()
        && cask.artifacts().iter().filter(|a| a.kind == "app").count() == 1
}

/// The one app of an installed cask, or `None` when it has none or several.
pub fn installed_app(cfg: &Config, installed: &InstalledCask) -> Option<PathBuf> {
    let dirs = CaskDirs::read_or_resolve(cfg, &installed.config_path(), &[]);
    let specs: Vec<ArtifactSpec> = super::install::installed_specs(cfg, &dirs, installed, None);
    let ctx = super::install::installed_context(cfg, installed);
    let mut apps = artifacts::moved_targets(cfg, &dirs, &ctx, &specs)
        .into_iter()
        .filter(|(kind, _)| kind == "app");
    match (apps.next(), apps.next()) {
        (Some((_, target)), None) => Some(target),
        _ => None,
    }
}

/// What the installed app says about an `auto_updates` cask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Verdict {
    /// The app is older than the cask.
    pub outdated: bool,
    /// The app has updated itself past the recorded version, so the records
    /// can follow it (the block `auto_updates_bundle_outdated?` yields to).
    pub self_updated: bool,
}

/// `Cask#auto_updates_bundle_outdated?`.
pub fn check(cfg: &Config, cask: &CaskEntry, installed: &InstalledCask) -> Verdict {
    let Some(version) = cask.version.as_deref() else {
        return Verdict::default();
    };
    let Some(bundle) = installed_app(cfg, installed).and_then(|app| BundleVersion::of_app(&app))
    else {
        return Verdict::default();
    };
    let recorded = super::metadata::receipt_bundle_version(&installed.receipt_path());
    compare(version, &installed.version, &bundle, &recorded)
}

fn usable(version: Option<&String>) -> Option<&str> {
    version
        .map(String::as_str)
        .filter(|v| !matches!(*v, "0" | "0.0"))
}

/// `PLAIN_VERSION_REGEX`: digits separated by single dots.
fn plain(version: &str) -> bool {
    !version.is_empty()
        && version
            .split('.')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// `sub(/\A[A-Z]+-(\d+(?:\.\d+)*)\z/, '\1')`: `IU-251.123` is build `251.123`.
fn strip_product_code(build: &str) -> &str {
    match build.split_once('-') {
        Some((code, rest))
            if !code.is_empty() && code.bytes().all(|b| b.is_ascii_uppercase()) && plain(rest) =>
        {
            rest
        }
        _ => build,
    }
}

fn compare(
    version: &str,
    installed_version: &str,
    bundle: &BundleVersion,
    recorded: &BundleVersion,
) -> Verdict {
    let short = usable(bundle.short.as_ref());
    let raw_build = usable(bundle.long.as_ref());
    let bundle_versions: Vec<&str> = [short, raw_build].into_iter().flatten().collect();
    if bundle_versions.is_empty() {
        return Verdict::default();
    }
    let mut exact: Vec<String> = bundle_versions.iter().map(|v| (*v).to_string()).collect();
    exact.push(bundle_versions.join(","));
    exact.push(bundle_versions.join("-"));

    let tap_versions: Vec<&str> = version.split(',').collect();
    let tap_builds = &tap_versions[1..];
    let mut build = raw_build;
    if !tap_builds.is_empty() && tap_builds.iter().all(|b| plain(b)) {
        build = raw_build.map(strip_product_code);
        if tap_builds.len() == 1 {
            let parts: Vec<&str> = [short, build].into_iter().flatten().collect();
            exact.push(parts.join(","));
        }
    }

    let recorded_outdated = recorded_version_outdated(installed_version, version);
    if exact.iter().any(|v| v == version) {
        return Verdict {
            outdated: false,
            self_updated: recorded_outdated,
        };
    }

    let tap_short = Some(tap_versions[0])
        .filter(|v| !v.is_empty())
        .unwrap_or(version);
    let short_comparison = compare_strings(short, tap_short);
    if !tap_builds.is_empty() && short_comparison == Some(Ordering::Equal) {
        let comparisons: Vec<Option<Ordering>> = tap_builds
            .iter()
            .map(|candidate| compare_strings(build, candidate))
            .collect();
        if comparisons
            .iter()
            .any(|c| matches!(c, Some(Ordering::Equal | Ordering::Greater)))
        {
            return Verdict::default();
        }
        if comparisons.iter().all(|c| *c == Some(Ordering::Less)) {
            return Verdict {
                outdated: true,
                self_updated: false,
            };
        }
    }

    // The bundle is the one the install recorded, so the app has not updated
    // itself and the recorded version is the truth.
    let app_unchanged = recorded == bundle;
    let mut parts = installed_version.split(',');
    let recorded_short = parts.next();
    let recorded_build_matches = parts.next().is_some_and(|recorded_build| {
        recorded_short == short && [raw_build, build].contains(&Some(recorded_build))
    });
    if app_unchanged || recorded_build_matches {
        return Verdict {
            outdated: recorded_outdated,
            self_updated: false,
        };
    }

    let compared = [installed_version, short.unwrap_or_default(), version];
    let dots = |v: &str| v.matches('.').count();
    let order_trusted =
        compared.iter().all(|v| plain(v)) && compared.iter().all(|v| dots(v) == dots(version));
    Verdict {
        outdated: bundle_outdated(
            installed_version,
            short,
            build,
            &tap_versions,
            tap_short,
            short_comparison,
        ),
        self_updated: recorded_outdated
            && order_trusted
            && short_comparison == Some(Ordering::Greater),
    }
}

/// `Cask#bundle_version_outdated?`.
fn bundle_outdated(
    installed_version: &str,
    short: Option<&str>,
    build: Option<&str>,
    tap_versions: &[&str],
    tap_short: &str,
    short_comparison: Option<Ordering>,
) -> bool {
    let compare_all = |installed: Option<&str>| -> Vec<Ordering> {
        tap_versions
            .iter()
            .filter_map(|candidate| compare_strings(installed, candidate))
            .collect()
    };
    if let (Some(short), Some(build)) = (short, build) {
        let comparisons = compare_all(Some(&format!("{short}-{build}")));
        if comparisons.contains(&Ordering::Equal)
            || (!comparisons.is_empty() && !comparisons.contains(&Ordering::Less))
            || (comparisons.is_empty()
                && tap_short.rsplit_once('-').is_some_and(|(s, _)| s == short))
        {
            return false;
        }
    }
    if compare_strings(build, tap_short) == Some(Ordering::Equal) {
        return false;
    }
    if let Some(comparison) = short_comparison {
        return comparison == Ordering::Less;
    }
    if tap_versions.len() == 1 && short == Some(installed_version) {
        return Version::new(installed_version) < Version::new(tap_short);
    }
    let comparisons = compare_all(build);
    if comparisons.contains(&Ordering::Equal) {
        return false;
    }
    let short_segments: Vec<&str> = short.unwrap_or_default().split('.').collect();
    let tap_segments: Vec<&str> = tap_short.split('.').collect();
    if comparisons.is_empty() || (short_segments.len() > 1 && tap_segments.len() > 1) {
        match compare_numeric_prefixes(&short_segments, &tap_segments) {
            Some(Ordering::Greater) => return false,
            Some(Ordering::Less) => return comparisons.iter().all(|c| *c == Ordering::Less),
            _ => {}
        }
    }
    comparisons.contains(&Ordering::Less)
}

/// `Cask.compare_numeric_prefixes`: the first difference between the leading
/// numeric segments.
fn compare_numeric_prefixes(installed: &[&str], tap: &[&str]) -> Option<Ordering> {
    let number = |s: &str| -> Option<u128> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    installed
        .iter()
        .zip(tap)
        .map_while(|(a, b)| Some(number(a)?.cmp(&number(b)?)))
        .find(|o| *o != Ordering::Equal)
}

/// `Cask#compare_version_strings`: no answer for a version that is missing or
/// has another number of segments.
fn compare_strings(first: Option<&str>, second: &str) -> Option<Ordering> {
    let first = first.filter(|v| !v.trim().is_empty())?;
    if second.trim().is_empty() || first.split('.').count() != second.split('.').count() {
        return None;
    }
    Version::new(first).partial_cmp(&Version::new(second))
}

/// `Cask#recorded_version_outdated?`: whether the version the Caskroom records
/// is older than the cask.
pub fn recorded_version_outdated(installed_version: &str, version: &str) -> bool {
    let mut recorded = installed_version.split(',');
    let mut tap = version.split(',');
    let recorded = (recorded.next(), recorded.next());
    let tap_short = tap.next().unwrap_or_default();
    let tap_builds: Vec<&str> = tap.collect();
    let (Some(short), Some(build)) = recorded else {
        return Version::new(installed_version) < Version::new(version);
    };
    if short.is_empty() || build.is_empty() || tap_short.is_empty() || tap_builds.is_empty() {
        return Version::new(installed_version) < Version::new(version);
    }
    let (short, tap_short) = (Version::new(short), Version::new(tap_short));
    if short.cmp(&tap_short) != Ordering::Equal {
        return short < tap_short;
    }
    let build = Version::new(build);
    tap_builds.iter().all(|tap| build < Version::new(tap))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle(short: &str, long: &str) -> BundleVersion {
        BundleVersion::new(Some(short), Some(long)).unwrap_or_default()
    }

    /// The verdict for an app the install did not record a bundle version of.
    fn verdict(version: &str, installed: &str, short: &str, long: &str) -> Verdict {
        compare(
            version,
            installed,
            &bundle(short, long),
            &BundleVersion::default(),
        )
    }

    #[test]
    fn bundle_versions() {
        assert_eq!(bundle("1.2 (345)", "345").short.as_deref(), Some("1.2"));
        assert_eq!(
            bundle("1.2 (345)", "99").short.as_deref(),
            Some("1.2 (345)")
        );
        assert_eq!(BundleVersion::new(Some(""), None), None);
        assert_eq!(bundle("", "7").short, None);
    }

    #[test]
    fn an_app_that_updated_itself_is_not_outdated() {
        // Recorded 1.0, the app is at the cask's 2.0 already.
        let v = verdict("2.0", "1.0", "2.0", "200");
        assert_eq!((v.outdated, v.self_updated), (false, true));
        // Past the cask: trusted, because all three are plain versions of one
        // shape.
        let v = verdict("2.0", "1.0", "2.1", "210");
        assert_eq!((v.outdated, v.self_updated), (false, true));
        // `short,build` in the cask.
        let v = verdict("2.0,200", "1.0,100", "2.0", "200");
        assert_eq!((v.outdated, v.self_updated), (false, true));
        // Another shape is not outdated, but not refreshed either.
        let v = verdict("2.0", "1.0", "2.0.1", "201");
        assert!(!v.self_updated);
    }

    #[test]
    fn an_app_behind_the_cask_is_outdated() {
        assert!(verdict("2.0", "1.0", "1.0", "100").outdated);
        assert!(verdict("2.0", "1.0", "1.5", "150").outdated);
        // The same short version with an older build.
        assert!(verdict("2.0,200", "2.0,100", "2.0", "150").outdated);
        assert!(!verdict("2.0,200", "2.0,100", "2.0", "250").outdated);
    }

    #[test]
    fn jetbrains_builds() {
        let v = verdict("2025.1,251.123", "2024.3,243.1", "2025.1", "IU-251.123");
        assert_eq!((v.outdated, v.self_updated), (false, true));
        assert!(verdict("2025.1,251.123", "2024.3,243.1", "2025.1", "IU-251.99").outdated);
    }

    #[test]
    fn unusable_bundle_versions_say_nothing() {
        assert_eq!(verdict("2.0", "1.0", "0.0", "0"), Verdict::default());
    }

    /// The receipt records what the install put there. When the app still is
    /// that version, a bundle version unrelated to the cask's does not matter.
    #[test]
    fn unchanged_app_uses_the_recorded_version() {
        let app = bundle("3.1", "9");
        assert!(compare("2.0-beta", "1.0-beta", &app, &app).outdated);
        assert!(!compare("1.0-beta", "1.0-beta", &app, &app).outdated);
        assert!(!compare("2.0-beta", "1.0-beta", &app, &BundleVersion::default()).outdated);
    }

    #[test]
    fn recorded_versions() {
        assert!(recorded_version_outdated("1.0", "1.1"));
        assert!(!recorded_version_outdated("1.1", "1.0"));
        assert!(recorded_version_outdated("1.0,5", "1.0,6"));
        assert!(!recorded_version_outdated("1.0,7", "1.0,6"));
        assert!(recorded_version_outdated("1.0,7", "1.1,6"));
        assert!(!recorded_version_outdated("1.0,5", "1.0,4,6"));
    }

    #[test]
    fn numeric_prefixes() {
        assert_eq!(
            compare_numeric_prefixes(&["1", "2", "x"], &["1", "3", "y"]),
            Some(Ordering::Less)
        );
        assert_eq!(compare_numeric_prefixes(&["1", "x"], &["1", "3"]), None);
    }
}

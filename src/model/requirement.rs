//! `depends_on :linux`, `macos:`, `maximum_macos:`, `arch:` and `xcode:`: what
//! a formula needs from the machine rather than from another formula.
//!
//! The internal API lists them among the dependencies, told apart by a symbol
//! where a dependency has a name (`":linux"`, `{":xcode": ["15.0", ":build"]}`).

use serde_json::Value;

use super::formula::{DependencyTag, parse_tag};
use super::sym;
use crate::platform::{Arch, Host, MacOsVersion, xcode_version};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequirementKind {
    Linux,
    /// `maximum` is `maximum_macos:`; no version means any macOS.
    MacOs {
        major: Option<u32>,
        maximum: bool,
    },
    Arch(String),
    Xcode(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requirement {
    pub kind: RequirementKind,
    pub tags: Vec<DependencyTag>,
}

/// Whether a dependency entry's name is one of `DependencyCollector`'s symbols.
pub fn is_requirement(name: &str) -> bool {
    name.starts_with(':')
}

/// `DependencyCollector#parse_symbol_spec`. `None` for a plain dependency.
pub fn parse_requirement(v: &Value) -> Option<Requirement> {
    let (name, args): (&str, Vec<&str>) = match v {
        Value::String(name) => (name, vec![]),
        Value::Object(map) => {
            let (name, args) = map.iter().next()?;
            let args = match args {
                Value::String(s) => vec![s.as_str()],
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                _ => vec![],
            };
            (name, args)
        }
        _ => return None,
    };
    if !is_requirement(name) {
        return None;
    }
    let first = args.first().copied();
    let macos = |maximum| RequirementKind::MacOs {
        major: first.and_then(|s| MacOsVersion::major_for_symbol(sym(s))),
        maximum,
    };
    let kind = match sym(name) {
        "linux" => RequirementKind::Linux,
        "macos" => macos(false),
        "maximum_macos" => macos(true),
        "arch" => RequirementKind::Arch(sym(first?).to_string()),
        "xcode" => RequirementKind::Xcode(
            first
                .filter(|s| s.starts_with(|c: char| c.is_ascii_digit()))
                .map(str::to_string),
        ),
        _ => return None,
    };
    Some(Requirement {
        kind,
        tags: args.iter().filter_map(|tag| parse_tag(tag)).collect(),
    })
}

impl Requirement {
    fn has(&self, tag: DependencyTag) -> bool {
        self.tags.contains(&tag)
    }

    pub fn is_build(&self) -> bool {
        self.has(DependencyTag::Build)
    }

    pub fn is_recommended(&self) -> bool {
        self.has(DependencyTag::Recommended)
    }

    pub fn is_optional(&self) -> bool {
        self.has(DependencyTag::Optional)
    }

    /// `Dependable#required?`.
    pub fn is_required(&self) -> bool {
        !self.is_build()
            && !self.has(DependencyTag::Test)
            && !self.is_optional()
            && !self.is_recommended()
    }

    /// Whether `depends_on maximum_macos:` made this one.
    pub fn is_maximum_macos(&self) -> bool {
        matches!(self.kind, RequirementKind::MacOs { maximum: true, .. })
    }

    /// `Requirement#display_s`.
    pub fn display(&self) -> String {
        match &self.kind {
            RequirementKind::Linux => "Linux".into(),
            RequirementKind::MacOs { major: None, .. } => "macOS".into(),
            RequirementKind::MacOs {
                major: Some(major),
                maximum,
            } => format!("macOS {} {major}", if *maximum { "<=" } else { ">=" }),
            RequirementKind::Arch(arch) => format!("{arch} architecture"),
            RequirementKind::Xcode(None) => "Xcode (on macOS)".into(),
            RequirementKind::Xcode(Some(version)) => format!("Xcode >= {version} (on macOS)"),
        }
    }

    /// `Requirement#message`.
    pub fn message(&self) -> String {
        match &self.kind {
            RequirementKind::Linux => "Linux is required for this software.".into(),
            RequirementKind::MacOs {
                major: Some(major),
                maximum,
            } if !Host::detect().linux => {
                let release = MacOsVersion {
                    major: *major,
                    minor: 0,
                    patch: 0,
                }
                .release_name()
                .unwrap_or("Dunno");
                if *maximum {
                    format!(
                        "This formula either does not compile or function as expected on macOS\n\
                         versions newer than {release} due to an upstream incompatibility.\n"
                    )
                } else {
                    format!("This formula does not run on macOS versions older than {release}.")
                }
            }
            RequirementKind::MacOs { .. } => "This formula requires macOS.".into(),
            RequirementKind::Arch(arch) => {
                format!("The {arch} architecture is required for this software.")
            }
            // DIFFERENCE: Homebrew names the newest Xcode the running macOS
            // can take when that one is older than what is needed.
            RequirementKind::Xcode(version) => format!(
                "A full installation of Xcode.app{} is required to compile\n\
                 this software. Installing just the Command Line Tools is not sufficient.\n\n\
                 Xcode can be installed from the App Store.\n",
                version
                    .as_deref()
                    .map(|v| format!(" {v}"))
                    .unwrap_or_default()
            ),
        }
    }

    /// `Requirement#satisfied?` on this machine.
    pub fn is_satisfied(&self) -> bool {
        let host = Host::detect();
        match &self.kind {
            RequirementKind::Xcode(wanted) => {
                !host.linux
                    && xcode_version().is_some_and(|have| {
                        wanted
                            .as_deref()
                            .is_none_or(|wanted| version_parts(&have) >= version_parts(wanted))
                    })
            }
            _ => self.allows(host.linux, host.arch, host.macos.map(|v| v.major)),
        }
    }

    fn allows(&self, linux: bool, host_arch: Arch, host_macos: Option<u32>) -> bool {
        match &self.kind {
            RequirementKind::Linux => linux,
            RequirementKind::MacOs { major, maximum } => {
                !linux
                    && match (major, host_macos) {
                        (Some(major), Some(host)) if *maximum => host <= *major,
                        (Some(major), Some(host)) => host >= *major,
                        _ => true,
                    }
            }
            RequirementKind::Arch(arch) => match arch.as_str() {
                "arm64" | "arm" => host_arch == Arch::Arm64,
                "x86_64" | "intel" => host_arch == Arch::X86_64,
                _ => false,
            },
            RequirementKind::Xcode(_) => !linux,
        }
    }
}

/// Numeric components with trailing zeros dropped, so `15.0` equals `15`.
fn version_parts(version: &str) -> Vec<u32> {
    let mut parts: Vec<u32> = version
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect();
    while parts.last() == Some(&0) {
        parts.pop();
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(v: Value) -> Requirement {
        parse_requirement(&v).unwrap()
    }

    #[test]
    fn index_shapes() {
        for (value, display) in [
            (json!(":linux"), "Linux"),
            (json!(":macos"), "macOS"),
            (json!({":macos": [":ventura"]}), "macOS >= 13"),
            (
                json!({":maximum_macos": [":sequoia", ":build"]}),
                "macOS <= 15",
            ),
            (json!({":arch": [":x86_64"]}), "x86_64 architecture"),
            (json!(":xcode"), "Xcode (on macOS)"),
            (json!({":xcode": [":build"]}), "Xcode (on macOS)"),
            (
                json!({":xcode": ["15.3", ":build"]}),
                "Xcode >= 15.3 (on macOS)",
            ),
        ] {
            assert_eq!(parse(value).display(), display);
        }
        assert_eq!(parse_requirement(&json!("jq")), None);
        assert_eq!(parse_requirement(&json!({"cmake": ":build"})), None);
        assert!(parse(json!({":xcode": ["15.3", ":build"]})).is_build());
        assert!(!parse(json!({":xcode": ["15.3", ":build"]})).is_required());
        assert!(parse(json!({":macos": [":ventura"]})).is_required());
    }

    #[test]
    fn platforms_allowed() {
        let mac = |v: &Value, major| parse(v.clone()).allows(false, Arch::Arm64, Some(major));
        let linux = |v: &Value| parse(v.clone()).allows(true, Arch::X86_64, None);
        assert!(!mac(&json!(":linux"), 26) && linux(&json!(":linux")));
        assert!(mac(&json!(":macos"), 14) && !linux(&json!(":macos")));
        let minimum = json!({":macos": [":sequoia"]});
        assert!(mac(&minimum, 15) && !mac(&minimum, 14));
        let maximum = json!({":maximum_macos": [":sequoia"]});
        assert!(mac(&maximum, 15) && !mac(&maximum, 26));
        assert!(mac(&json!({":arch": [":arm64"]}), 26));
        assert!(!mac(&json!({":arch": [":x86_64"]}), 26));
    }

    #[test]
    fn xcode_versions_compare_by_number() {
        assert!(version_parts("26.4") > version_parts("9.0"));
        assert!(version_parts("15") >= version_parts("15.0"));
        assert!(version_parts("6.0.1") > version_parts("6.0"));
    }
}

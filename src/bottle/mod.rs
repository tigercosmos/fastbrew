//! Bottles: registry access, downloads, extraction and relocation
//! (`docs/COMPAT.md` 2 and 4).

pub mod codesign;
pub mod extract;
pub mod fetch;
pub mod macho;
pub mod relocate;

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Run `f` with `path` temporarily user-writable, restoring its mode
/// afterwards (`Utils::Path.ensure_writable`). Bottled files are commonly
/// `r-xr-xr-x`, and relocation, signing and text replacement all rewrite them
/// in place.
pub fn with_writable<T>(
    path: &Path,
    f: impl FnOnce() -> crate::error::Result<T>,
) -> crate::error::Result<T> {
    use std::os::unix::fs::PermissionsExt;
    let original = std::fs::symlink_metadata(path)
        .ok()
        .map(|m| m.permissions());
    let restore = match &original {
        Some(p) if p.mode() & 0o200 == 0 => {
            let mut relaxed = p.clone();
            relaxed.set_mode(p.mode() | 0o200);
            std::fs::set_permissions(path, relaxed)
                .ok()
                .map(|()| p.clone())
        }
        _ => None,
    };
    let result = f();
    if let Some(mode) = restore {
        let _ = std::fs::set_permissions(path, mode);
    }
    result
}

/// The `sh.brew.tab` annotation of a bottle manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BottleTab {
    pub homebrew_version: Option<String>,
    /// `None` when the key is absent: relocation then scans the whole keg for
    /// text files instead of trusting a recorded list (`docs/COMPAT.md` 4).
    pub changed_files: Option<Vec<String>>,
    pub linkage_files: Option<Vec<String>>,
    pub binary_relocation_files: Option<Vec<String>>,
    pub padded_prefix: Option<bool>,
    pub built_prefix: Option<String>,
    pub source_modified_time: u64,
    pub compiler: Option<String>,
    pub stdlib: Option<String>,
    pub runtime_dependencies: Vec<crate::model::RuntimeDependency>,
    pub arch: Option<String>,
    pub built_on: Option<serde_json::Value>,
}

/// The SHA-256 the package metadata records for a bottle's OCI manifest. It
/// pins the relocation metadata the manifest carries, which a tag does not: a
/// tag can be moved to another manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestDigest {
    /// The bottle's own manifest (`bottle_manifest_checksum` in the API).
    Bottle(String),
    /// The index listing every bottle (`manifest_sha256` in a `bottle do` block).
    Index(String),
}

impl ManifestDigest {
    pub fn hex(&self) -> &str {
        match self {
            ManifestDigest::Bottle(hex) | ManifestDigest::Index(hex) => hex,
        }
    }
}

/// Resolved location of one bottle for the host platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BottleRef {
    pub name: String,
    pub pkg_version: String,
    pub rebuild: u32,
    /// Tag the bottle is served under (may differ from the host tag or be `all`).
    pub tag: crate::platform::BottleTag,
    /// Registry root, e.g. `https://ghcr.io/v2/homebrew/core`.
    pub root_url: String,
    pub sha256: String,
    /// `None` when the metadata pins no manifest: it is then fetched by tag.
    pub manifest_digest: Option<ManifestDigest>,
}

impl BottleRef {
    /// `python@3.14` -> `python/3.14`, `+` -> `x`.
    pub fn image_name(&self) -> String {
        self.name.replace('@', "/").replace('+', "x")
    }

    /// `<version>` or `<version>-<rebuild>`.
    pub fn manifest_tag(&self) -> String {
        if self.rebuild > 0 {
            format!("{}-{}", self.pkg_version, self.rebuild)
        } else {
            self.pkg_version.clone()
        }
    }

    /// By digest when the metadata pins one, by tag otherwise.
    pub fn manifest_url(&self) -> String {
        let reference = match &self.manifest_digest {
            Some(digest) => format!("sha256:{}", digest.hex().to_lowercase()),
            None => self.manifest_tag(),
        };
        format!(
            "{}/{}/manifests/{reference}",
            self.root_url,
            self.image_name(),
        )
    }

    /// Whether the bottle comes from a `HOMEBREW_BOTTLE_DOMAIN` that is a plain
    /// web server with one file per bottle, as any domain is that does not
    /// match `GitHubPackages::URL_REGEX`.
    pub fn on_flat_mirror(&self, cfg: &crate::config::Config) -> bool {
        self.default_domain_fallback(cfg).is_some()
            && !self.root_url.starts_with("https://ghcr.io/v2/")
    }

    /// The same bottle under Homebrew's own root, which stands in for a mirror
    /// set by `HOMEBREW_BOTTLE_DOMAIN`. `None` when no such mirror is in use.
    pub fn default_domain_fallback(&self, cfg: &crate::config::Config) -> Option<BottleRef> {
        let default = crate::config::DEFAULT_BOTTLE_DOMAIN;
        (cfg.bottle_domain != default && self.root_url == cfg.bottle_domain).then(|| BottleRef {
            root_url: default.to_string(),
            ..self.clone()
        })
    }

    /// The bottle's URL on a plain web server (`Bottle::Filename#url_encode`).
    pub fn flat_url(&self) -> String {
        format!("{}/{}", self.root_url, url_encode(&self.flat_filename()))
    }

    pub fn blob_url(&self) -> String {
        format!(
            "{}/{}/blobs/sha256:{}",
            self.root_url,
            self.image_name(),
            self.sha256
        )
    }

    /// `org.opencontainers.image.ref.name` of the platform manifest to select.
    pub fn ref_name(&self) -> String {
        if self.rebuild > 0 {
            format!("{}.{}.{}", self.pkg_version, self.tag, self.rebuild)
        } else {
            format!("{}.{}", self.pkg_version, self.tag)
        }
    }

    /// `<name>--<pkg_version>.<tag>.bottle[.<rebuild>].tar.gz`.
    pub fn filename(&self) -> String {
        format!("{}--{}{}", self.name, self.pkg_version, self.extname())
    }

    /// The name a plain web server has the bottle under: one dash, not two.
    pub fn flat_filename(&self) -> String {
        format!("{}-{}{}", self.name, self.pkg_version, self.extname())
    }

    /// `Bottle::Filename#extname`.
    pub fn extname(&self) -> String {
        let rebuild = if self.rebuild > 0 {
            format!(".{}", self.rebuild)
        } else {
            String::new()
        };
        format!(".{}.bottle{rebuild}.tar.gz", self.tag)
    }

    /// `<name>-<version[-rebuild]>.bottle_manifest.json`.
    pub fn manifest_filename(&self) -> String {
        format!("{}-{}.bottle_manifest.json", self.name, self.manifest_tag())
    }
}

/// `ERB::Util.url_encode`.
fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::BottleTag;

    fn b(name: &str, v: &str, rebuild: u32) -> BottleRef {
        BottleRef {
            name: name.into(),
            pkg_version: v.into(),
            rebuild,
            tag: BottleTag::parse("arm64_tahoe").unwrap(),
            root_url: "https://ghcr.io/v2/homebrew/core".into(),
            sha256: "ab".into(),
            manifest_digest: None,
        }
    }

    #[test]
    fn naming() {
        let h = b("hello", "2.12.3", 1);
        assert_eq!(
            h.manifest_url(),
            "https://ghcr.io/v2/homebrew/core/hello/manifests/2.12.3-1"
        );
        assert_eq!(h.ref_name(), "2.12.3.arm64_tahoe.1");
        assert_eq!(h.filename(), "hello--2.12.3.arm64_tahoe.bottle.1.tar.gz");
        assert_eq!(h.manifest_filename(), "hello-2.12.3-1.bottle_manifest.json");
        let p = b("python@3.14", "3.14.7", 0);
        assert_eq!(p.image_name(), "python/3.14");
        assert_eq!(p.ref_name(), "3.14.7.arm64_tahoe");
        assert_eq!(
            p.filename(),
            "python@3.14--3.14.7.arm64_tahoe.bottle.tar.gz"
        );
    }
}

//! Conditional download of API files into `$CACHE/api/` (`docs/COMPAT.md` 1.1).
//!
//! Port of `Homebrew::API.fetch_json_api_file` and `.download_json_api_file`
//! (`api/fetch.rb`, `api/download.rb`), which `cmd/update.sh` mirrors. The
//! validators of the cached copy are next to it: `<file>.etag` holds the `ETag`
//! header as `curl --etag-save` writes it, `<file>.etag.url` the URL it came
//! from. The mtime of the file is when it was last known to be current. Unlike
//! Homebrew, `.jws.json` files are verified before they replace the cached one.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::config::{Config, DEFAULT_API_DOMAIN};
use crate::error::{Error, Result};
use crate::keg::lock;
use crate::output;
use crate::platform::BottleTag;

/// Homebrew's `DEFAULT_API_STALE_SECONDS` (7 days).
pub const DEFAULT_API_STALE_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Homebrew's `UNSIGNED_API_STALE_SECONDS`, for the per-package JSON endpoints
/// used by `info --json`.
pub const JSON_ENDPOINT_STALE_SECONDS: u64 = 60 * 60;

/// Outcome of a fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchOutcome {
    /// Server returned 304 or the local copy was younger than `stale_secs`.
    Unchanged,
    /// A new verified file replaced the cached one.
    Updated,
    /// Network failed but a cached copy exists (a warning was printed).
    Offline,
}

/// Path of the cached internal packages file for `tag`.
pub fn packages_path(cfg: &Config, tag: &BottleTag) -> PathBuf {
    cfg.cache_api()
        .join(format!("internal/packages.{tag}.jws.json"))
}

/// Endpoint name of the internal packages file for `tag`.
pub fn packages_endpoint(tag: &BottleTag) -> String {
    format!("{}{tag}.jws.json", super::INTERNAL_PACKAGES_ENDPOINT_PREFIX)
}

/// The packages files of other systems with their sidecars, and orphaned
/// temporary files: everything but what this system uses.
pub fn other_systems_packages(cfg: &Config, tag: &BottleTag) -> Vec<PathBuf> {
    let current = format!("packages.{tag}.jws.json");
    let used = ["", ".payload", ".payload.index", ".etag", ".etag.url"];
    let Ok(entries) = std::fs::read_dir(cfg.cache_api().join("internal")) else {
        return vec![];
    };
    let mut other: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("packages.")
                && name.contains(".jws.json")
                && !name
                    .strip_prefix(&current)
                    .is_some_and(|suffix| used.contains(&suffix))
        })
        .map(|entry| entry.path())
        .collect();
    other.sort();
    other
}

/// What `cmd/update.sh` removes after its download: files Homebrew no longer
/// uses, those of other systems, and, with `updated`, the alias list `brew`
/// made from the previous packages file.
pub fn remove_superseded_files(cfg: &Config, tag: &BottleTag, updated: bool) {
    let api = cfg.cache_api();
    let mut stale = other_systems_packages(cfg, tag);
    for name in ["formula", "cask"] {
        for suffix in [".jws.json", ".json", "_tap_migrations.jws.json"] {
            stale.push(api.join(format!("{name}{suffix}")));
        }
        for entry in std::fs::read_dir(api.join("internal"))
            .into_iter()
            .flatten()
        {
            let Ok(entry) = entry else { continue };
            let file = entry.file_name().to_string_lossy().into_owned();
            if file.starts_with(&format!("{name}.")) && file.ends_with(".jws.json") {
                stale.push(entry.path());
            }
        }
    }
    if updated {
        stale.push(api.join("formula_aliases.txt"));
    }
    for path in stale {
        let _ = std::fs::remove_file(path);
    }
}

/// `Homebrew::API.skip_download?`: a non-empty cached file younger than
/// `stale_secs` needs no request. `None` always revalidates.
fn skip_download(target: &Path, stale_secs: Option<u64>) -> bool {
    let Ok(md) = std::fs::metadata(target) else {
        return false;
    };
    if md.len() == 0 {
        return false;
    }
    let Some(stale) = stale_secs else {
        return false;
    };
    let Ok(mtime) = md.modified() else {
        return false;
    };
    SystemTime::now()
        .checked_sub(Duration::from_secs(stale))
        .is_some_and(|threshold| threshold < mtime)
}

/// Download `internal/packages.<tag>.jws.json` if the cached copy is older
/// than `stale_secs` (None = always revalidate), using its `ETag`.
/// Verifies the JWS before atomically replacing the file and touches the
/// mtime after a successful revalidation. Fails with Homebrew's MITM message
/// on signature failure and deletes the bad file.
pub fn fetch_packages(
    cfg: &Config,
    tag: &BottleTag,
    stale_secs: Option<u64>,
    quiet: bool,
) -> Result<FetchOutcome> {
    let target = packages_path(cfg, tag);
    fetch_api_file(
        cfg,
        &packages_endpoint(tag),
        &target,
        stale_secs,
        quiet,
        true,
    )
}

/// Fetch a plain JSON endpoint such as `formula/<name>.json` (v2 schema),
/// cached at `$CACHE/api/<endpoint>`.
pub fn fetch_json_endpoint(
    cfg: &Config,
    endpoint: &str,
    stale_secs: Option<u64>,
) -> Result<serde_json::Value> {
    let target = cfg.cache_api().join(endpoint);
    let outcome = fetch_api_file(cfg, endpoint, &target, stale_secs, true, false);
    match outcome {
        Ok(_) => {}
        Err(e) => {
            // A cached copy is still usable when the network is unavailable.
            if !target.is_file() {
                return Err(e);
            }
        }
    }
    let text = std::fs::read(&target)
        .map_err(|e| Error::user(format!("Failed to read {}: {e}", target.display())))?;
    serde_json::from_slice(&text).map_err(|e| {
        Error::user(format!(
            "Cannot parse {}: {e}. Run `fastbrew update` and try again.",
            target.display()
        ))
    })
}

/// The shared conditional-fetch body. `verify_jws` enables the signature check
/// (and the MITM error) for `.jws.json` endpoints.
fn fetch_api_file(
    cfg: &Config,
    endpoint: &str,
    target: &Path,
    stale_secs: Option<u64>,
    quiet: bool,
    verify_jws: bool,
) -> Result<FetchOutcome> {
    if skip_download(target, stale_secs) {
        return Ok(FetchOutcome::Unchanged);
    }
    // `cmd/update.sh` and `api/fetch.rb` take the same lock. Whoever had it may
    // have fetched the file meanwhile.
    let _lock = match lock::lock_download_or_wait(cfg, target, quiet) {
        Ok(lock) => Some(lock),
        Err(error @ Error::User(_)) => return Err(error),
        // A prefix that cannot be written to is no reason to fail a read.
        Err(_) => None,
    };
    if skip_download(target, stale_secs) {
        return Ok(FetchOutcome::Unchanged);
    }

    let primary = format!("{}/{endpoint}", cfg.api_domain.trim_end_matches('/'));
    let default = format!("{DEFAULT_API_DOMAIN}/{endpoint}");
    let etag = Etag::beside(target);
    let mut url = &primary;
    let mut result = download(url, etag.usable(target, url), cfg.curl_retries, quiet);
    if result.is_err() && primary != default {
        // Another domain has validators of its own, so it gets none.
        url = &default;
        result = download(url, None, cfg.curl_retries, quiet);
    }

    match result {
        Ok(Response::NotModified) => {
            touch_now(target);
            Ok(FetchOutcome::Unchanged)
        }
        Ok(Response::Body {
            body,
            etag: new_etag,
        }) => {
            if verify_jws && let Err(reason) = crate::api::jws::verify(&body) {
                etag.remove();
                let _ = std::fs::remove_file(target);
                return Err(verification_error(&reason, url));
            }
            // A server that ignores the validator, or a retry that had to
            // drop it, sends the file we already have: nothing was updated.
            if std::fs::read(target).is_ok_and(|cached| cached == body) {
                if let Some(new_etag) = new_etag.filter(|_| *url == primary) {
                    etag.save(&new_etag, url);
                }
                touch_now(target);
                return Ok(FetchOutcome::Unchanged);
            }
            // In this order, an interruption never leaves a validator next to
            // a file it does not describe.
            etag.remove();
            atomic_replace(target, &body)?;
            if let Some(new_etag) = new_etag.filter(|_| *url == primary) {
                etag.save(&new_etag, url);
            }
            touch_now(target);
            Ok(FetchOutcome::Updated)
        }
        Err(e) => {
            if std::fs::metadata(target).is_ok_and(|m| m.len() > 0) {
                let name = target
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| endpoint.to_string());
                output::opoo(&format!(
                    "{name}: update failed, falling back to cached version."
                ));
                Ok(FetchOutcome::Offline)
            } else {
                Err(Error::user(format!("Failed to download {url}: {e}")))
            }
        }
    }
}

/// What `fetch_json_api_file` says about a bad signature.
pub(super) fn verification_error(reason: &impl std::fmt::Display, source: &str) -> Error {
    Error::user(format!(
        "Failed to verify the data ({reason}) from:\n  {source}\nThis may be a man-in-the-middle (MITM) attack. Run `brew update` and try again."
    ))
}

/// The validator files next to a cached API file.
struct Etag {
    value: PathBuf,
    url: PathBuf,
}

impl Etag {
    fn beside(target: &Path) -> Etag {
        let with = |suffix: &str| {
            let mut path = target.as_os_str().to_os_string();
            path.push(suffix);
            PathBuf::from(path)
        };
        Etag {
            value: with(".etag"),
            url: with(".etag.url"),
        }
    }

    /// The validator to send for `url`: only one that came from there, and
    /// only for a file that is still around.
    fn usable(&self, target: &Path, url: &str) -> Option<String> {
        if std::fs::metadata(target).ok()?.len() == 0 {
            return None;
        }
        if std::fs::read_to_string(&self.url).ok()? != url {
            return None;
        }
        let value = std::fs::read_to_string(&self.value).ok()?;
        let value = value.lines().next()?.trim();
        (!value.is_empty()).then(|| value.to_string())
    }

    /// Validators only save a download, so failing to write them is harmless.
    fn save(&self, value: &str, url: &str) {
        if atomic_replace(&self.value, format!("{value}\n").as_bytes()).is_ok() {
            let _ = atomic_replace(&self.url, url.as_bytes());
        }
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.value);
        let _ = std::fs::remove_file(&self.url);
    }
}

enum Response {
    NotModified,
    Body { body: Vec<u8>, etag: Option<String> },
}

enum Failure {
    Status(u16),
    /// Nothing usable came back.
    Transport(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Status(status) => write!(f, "HTTP status: {status}"),
            Failure::Transport(message) => f.write_str(message),
        }
    }
}

fn download(
    url: &str,
    etag: Option<String>,
    retries: u32,
    quiet: bool,
) -> std::result::Result<Response, Failure> {
    if !quiet && output::stdout_is_tty() {
        output::ohai(&format!("Downloading {url}"));
    }
    let client = reqwest::blocking::Client::builder()
        .user_agent(user_agent())
        .gzip(true)
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| Failure::Transport(e.to_string()))?;

    let mut attempt = 0;
    let mut etag = etag;
    loop {
        let error = match request(&client, url, etag.as_deref()) {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        // A conditional request can break off (curl's exit code 56) where a
        // plain one for the same URL succeeds.
        if matches!(error, Failure::Transport(_)) && etag.take().is_some() {
            continue;
        }
        if attempt == retries {
            return Err(error);
        }
        attempt += 1;
        std::thread::sleep(Duration::from_millis(250 * u64::from(attempt)));
    }
}

fn request(
    client: &reqwest::blocking::Client,
    url: &str,
    etag: Option<&str>,
) -> std::result::Result<Response, Failure> {
    let mut request = client.get(url);
    if let Some(etag) = etag {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let transport = |e: reqwest::Error| Failure::Transport(e.to_string());
    let response = request.send().map_err(transport)?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_MODIFIED && etag.is_some() {
        return Ok(Response::NotModified);
    }
    if !status.is_success() {
        return Err(Failure::Status(status.as_u16()));
    }
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let body = response.bytes().map_err(transport)?.to_vec();
    Ok(Response::Body { body, etag })
}

fn user_agent() -> String {
    format!(
        "Homebrew/{} (Macintosh) fastbrew/{}",
        crate::HOMEBREW_COMPAT_VERSION,
        crate::FASTBREW_VERSION
    )
}

fn touch_now(path: &Path) {
    let _ = crate::fsutil::set_mtime(path, SystemTime::now());
}

fn atomic_replace(target: &Path, data: &[u8]) -> Result<()> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.flush()?;
    tmp.persist(target).map_err(|e| e.error)?;
    Ok(())
}

/// Path of a cached internal packages file inside the test sandbox, if the
/// sandbox has one. Never looks at the host Homebrew cache.
#[cfg(test)]
pub fn sandbox_packages_file_for_tests() -> Option<PathBuf> {
    let cache = std::env::var_os("HOMEBREW_CACHE")?;
    let tag = crate::platform::Host::detect().bottle_tag();
    let path = PathBuf::from(cache).join(format!("api/internal/packages.{tag}.jws.json"));
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers one request per canned response, and hands back the requests.
    fn serve(responses: Vec<&'static str>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut heads = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                heads.push(String::from_utf8(head).unwrap().to_lowercase());
                stream.write_all(response.as_bytes()).unwrap();
            }
            heads
        });
        (root, handle)
    }

    const FIRST: &str = "HTTP/1.1 200 OK\r\nETag: W/\"one\"\r\nContent-Length: 7\r\nConnection: close\r\n\r\n{\"a\":1}";
    const NO_ETAG: &str =
        "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n{\"a\":2}";
    const NOT_MODIFIED: &str = "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n";

    fn fixture(root: &str) -> (tempfile::TempDir, Config, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::for_test(dir.path());
        cfg.api_domain = root.to_string();
        cfg.curl_retries = 0;
        let target = cfg.cache_api().join("formula/jq.json");
        (dir, cfg, target)
    }

    fn fetch(cfg: &Config, target: &Path, stale: Option<u64>) -> Result<FetchOutcome> {
        fetch_api_file(cfg, "formula/jq.json", target, stale, true, false)
    }

    #[test]
    fn revalidates_with_the_etag_homebrew_shares() {
        let (root, server) = serve(vec![FIRST, NOT_MODIFIED, NO_ETAG]);
        let (_dir, cfg, target) = fixture(&root);
        let etag = Etag::beside(&target);

        assert_eq!(fetch(&cfg, &target, None).unwrap(), FetchOutcome::Updated);
        assert_eq!(std::fs::read(&etag.value).unwrap(), b"W/\"one\"\n");
        assert_eq!(
            std::fs::read_to_string(&etag.url).unwrap(),
            format!("{root}/formula/jq.json")
        );
        assert!(
            cfg.locks_dir().join("jq.json.download.lock").is_file(),
            "the lock Homebrew takes"
        );

        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        crate::fsutil::set_mtime(&target, old).unwrap();
        assert_eq!(
            fetch(&cfg, &target, Some(60)).unwrap(),
            FetchOutcome::Unchanged
        );
        assert!(skip_download(&target, Some(60)), "a 304 marks it fresh");
        assert!(etag.value.is_file());

        // A server that stops sending validators leaves none behind.
        assert_eq!(fetch(&cfg, &target, None).unwrap(), FetchOutcome::Updated);
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"a\":2}");
        assert!(!etag.value.exists() && !etag.url.exists());

        let heads = server.join().unwrap();
        assert!(!heads[0].contains("if-none-match"));
        assert!(
            heads[1].contains("if-none-match: w/\"one\""),
            "{}",
            heads[1]
        );
        assert!(!heads[1].contains("if-modified-since"));
    }

    #[test]
    fn an_update_removes_what_nothing_reads_any_more() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::for_test(dir.path());
        let tag = BottleTag::parse("arm64_tahoe").unwrap();
        let api = cfg.cache_api();
        std::fs::create_dir_all(api.join("internal")).unwrap();
        let kept = [
            "internal/packages.arm64_tahoe.jws.json",
            "internal/packages.arm64_tahoe.jws.json.etag",
            "internal/packages.arm64_tahoe.jws.json.etag.url",
            "internal/packages.arm64_tahoe.jws.json.payload",
            "internal/executables.txt",
            "formula_names.txt",
        ];
        let gone = [
            "internal/packages.arm64_sequoia.jws.json",
            "internal/packages.arm64_sequoia.jws.json.etag",
            "internal/formula.arm64_tahoe.jws.json",
            "formula.jws.json",
            "cask_tap_migrations.jws.json",
        ];
        for name in kept.iter().chain(&gone).chain(&["formula_aliases.txt"]) {
            std::fs::write(api.join(name), "x").unwrap();
        }
        remove_superseded_files(&cfg, &tag, false);
        for name in kept.iter().chain(&["formula_aliases.txt"]) {
            assert!(api.join(name).is_file(), "{name}");
        }
        for name in gone {
            assert!(!api.join(name).exists(), "{name}");
        }
        remove_superseded_files(&cfg, &tag, true);
        assert!(!api.join("formula_aliases.txt").exists());
    }

    #[test]
    fn an_etag_only_counts_for_the_url_and_file_it_came_from() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.json");
        let etag = Etag::beside(&target);
        etag.save("\"one\"", "https://one.test/x.json");
        assert_eq!(etag.usable(&target, "https://one.test/x.json"), None);
        std::fs::write(&target, "").unwrap();
        assert_eq!(etag.usable(&target, "https://one.test/x.json"), None);
        std::fs::write(&target, "{}").unwrap();
        assert_eq!(etag.usable(&target, "https://two.test/x.json"), None);
        assert_eq!(
            etag.usable(&target, "https://one.test/x.json").as_deref(),
            Some("\"one\"")
        );
    }

    #[test]
    fn a_broken_conditional_request_is_sent_again_without_the_etag() {
        let (root, server) = serve(vec!["", FIRST]);
        let (_dir, cfg, target) = fixture(&root);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "{}").unwrap();
        Etag::beside(&target).save("\"old\"", &format!("{root}/formula/jq.json"));
        let url = format!("{root}/formula/jq.json");
        assert!(matches!(
            download(&url, Etag::beside(&target).usable(&target, &url), 0, true),
            Ok(Response::Body { .. })
        ));
        drop(cfg);
        let heads = server.join().unwrap();
        assert!(heads[0].contains("if-none-match: \"old\""));
        assert!(!heads[1].contains("if-none-match"));
    }

    #[test]
    fn skip_download_rules() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x");
        assert!(!skip_download(&f, Some(60)));
        std::fs::write(&f, b"hi").unwrap();
        assert!(skip_download(&f, Some(600)));
        assert!(!skip_download(&f, None));
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        crate::fsutil::set_mtime(&f, old).unwrap();
        assert!(!skip_download(&f, Some(600)));
    }

    #[test]
    fn packages_path_matches_homebrew() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::Config::from_env().unwrap();
        cfg.cache = dir.path().to_path_buf();
        let tag = BottleTag::parse("arm64_tahoe").unwrap();
        assert!(packages_path(&cfg, &tag).ends_with("api/internal/packages.arm64_tahoe.jws.json"));
        assert_eq!(
            packages_endpoint(&tag),
            "internal/packages.arm64_tahoe.jws.json"
        );
    }
}
